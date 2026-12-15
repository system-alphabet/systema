//! Control-port client — how bridge flavors talk to System A.
//!
//! A single [`ControlClient`] per bridge process:
//! - performs the `manager.hello` handshake,
//! - issues `manager.*` request/reply envelopes (RPC),
//! - receives server-pushed lifecycle events on a separate stream.
//!
//! Reconnection is the caller's job: [`ControlClient::connect`] returns an
//! error when the session cannot be established, and the event stream /
//! pending RPCs fail closed once the peer disconnects so the flavor can
//! reconnect and rebuild its mirror from `list_views`.
//!
//! The socket path is a parameter instead of being discovered here: the
//! path registry lives in `sysa`, which depends on this crate, so the crate
//! must stay free of that dependency.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use bytes::BytesMut;
use futures::{SinkExt, StreamExt};
use prost::Message as ProstMessage;
use tokio::net::UnixStream;
use tokio::select;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tracing::{debug, warn};

use crate::ipc::{connect_control, exchange_version, frame_stream, make_envelope};
use crate::proto::{
    CancelJobRequest, CancelJobResult, ClearJobsRequest, EnqueueJobRequest, EnqueueJobResult,
    EnqueueMarkedJobsRequest, EnqueueMarkedJobsResult, Envelope, GetJobRequest, GetJobResult,
    JobInfo, JobOrderRequest, JobOrderResult, ManagerHelloRequest, ManagerHelloResult,
    SetUnitMarkersRequest, SetUnitMarkersResult, SimpleManagerResult,
};

/// The well-known event methods System A pushes to control sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlEventKind {
    /// Full `UnitView`; the unit's configuration or active state changed.
    UnitChanged,
    /// Full `UnitView`; a unit was loaded into memory.
    UnitNew,
    /// `UnitRemovedEvent`; a unit was unloaded / removed from memory.
    UnitRemoved,
    /// Raw `UnitCgroupMetrics`.
    UnitMetrics,
    /// `JobEvent`; a job was newly enqueued.
    JobNew,
    /// `JobEvent`; a job reached a terminal state (`result` is set).
    JobCompleted,
}

impl ControlEventKind {
    /// The envelope method string for this event kind.
    pub fn method(&self) -> &'static str {
        match self {
            ControlEventKind::UnitChanged => "unit.changed",
            ControlEventKind::UnitNew => "unit.new",
            ControlEventKind::UnitRemoved => "unit.removed",
            ControlEventKind::UnitMetrics => "unit.metrics",
            ControlEventKind::JobNew => "job.new",
            ControlEventKind::JobCompleted => "job.completed",
        }
    }

    /// Classify an envelope method string, or `None` if it is not a control
    /// event (e.g. a reply to one of our own requests).
    pub fn from_method(method: &str) -> Option<ControlEventKind> {
        match method {
            "unit.changed" => Some(ControlEventKind::UnitChanged),
            "unit.new" => Some(ControlEventKind::UnitNew),
            "unit.removed" => Some(ControlEventKind::UnitRemoved),
            "unit.metrics" => Some(ControlEventKind::UnitMetrics),
            "job.new" => Some(ControlEventKind::JobNew),
            "job.completed" => Some(ControlEventKind::JobCompleted),
            _ => None,
        }
    }

    /// Convenience predicate for the job terminal state.
    pub fn is_job_completed(&self) -> bool {
        matches!(self, ControlEventKind::JobCompleted)
    }
}

/// One control-port event: the classified kind plus the raw envelope.
#[derive(Debug)]
pub struct ControlEvent {
    pub kind: ControlEventKind,
    pub envelope: Envelope,
}

type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Envelope>>>>;

/// An established control-port session.
pub struct ControlClient {
    writer: mpsc::UnboundedSender<Envelope>,
    event_rx: Arc<Mutex<ControlEventStream>>,
    pending: PendingRequests,
    closed_rx: watch::Receiver<bool>,
    next_request_id: Arc<AtomicU64>,
    flavor: String,
}

/// Received as `UnboundedReceiver` from [`ControlClient::events`].
pub type ControlEventStream = mpsc::UnboundedReceiver<ControlEvent>;

impl ControlClient {
    /// Build a client that is not attached to a control session.
    ///
    /// Offline commands use this to construct the interface objects they need
    /// for introspection; every RPC fails immediately because the writer side
    /// has no receiver.
    #[doc(hidden)]
    pub fn detached(flavor: &str) -> Self {
        let (writer, _) = mpsc::unbounded_channel();
        let (_, event_rx) = mpsc::unbounded_channel();
        let (_, closed_rx) = watch::channel(false);
        Self {
            writer,
            event_rx: Arc::new(Mutex::new(event_rx)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed_rx,
            next_request_id: Arc::new(AtomicU64::new(1)),
            flavor: flavor.to_string(),
        }
    }

    #[cfg(test)]
    pub fn mock(flavor: &str) -> Self {
        Self::detached(flavor)
    }

    /// Connect to `socket_path` and perform the `manager.hello` handshake.
    ///
    /// `flavor` is the bridge identity reported to System A (e.g. `"systemd"`).
    /// `worker_id` is an optional supervised-worker identity (e.g.
    /// `"system-w-1"`) that lets the control session handler broadcast
    /// `WORKER_READY` on the notify channel for SysAInit.
    pub async fn connect(
        socket_path: &str,
        flavor: &str,
        worker_id: Option<&str>,
    ) -> Result<ControlClient> {
        let stream = connect_control(socket_path)
            .await
            .with_context(|| format!("connecting to control socket {socket_path}"))?;
        debug!("Connected to control socket {socket_path}");
        // IPC version exchange precedes the hello: the allocator pins one
        // wire version; a mismatch gets an "incompatible" verdict and an
        // immediate close, surfaced here as an ordinary connect error.
        let mut framed = frame_stream(stream);
        let ipc_version = exchange_version(&mut framed, flavor)
            .await
            .context("IPC version exchange with System A failed")?;
        debug!("[{flavor}] IPC version {ipc_version} negotiated");
        let stream = framed.into_inner();
        Self::connect_on(stream, flavor, worker_id).await
    }

    /// Establish a control session over an already-connected stream.
    ///
    /// Performs the `manager.hello` handshake and starts the writer/reader
    /// tasks, exactly like [`ControlClient::connect`] but without owning the
    /// transport.  Used by embedders that provide their own socket (and by
    /// the socketpair tests).
    pub async fn connect_on(
        stream: UnixStream,
        flavor: &str,
        worker_id: Option<&str>,
    ) -> Result<ControlClient> {
        let version = env!("CARGO_PKG_VERSION").to_string();

        let framed = frame_stream(stream);
        let (mut writer_sink, mut reader_stream) = framed.split();

        let pending: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Envelope>();
        let (event_tx, event_rx) = mpsc::unbounded_channel::<ControlEvent>();
        let (closed_tx, closed_rx) = watch::channel(false);

        // Writer task: drain outgoing RPC envelopes toward System A.
        let writer_flavor = flavor.to_string();
        let writer_task_flavor = writer_flavor.clone();
        tokio::spawn(async move {
            while let Some(env) = writer_rx.recv().await {
                let mut buf = BytesMut::with_capacity(env.encoded_len());
                if env.encode(&mut buf).is_err() {
                    warn!("[{}] failed to encode control envelope", writer_task_flavor);
                    break;
                }
                if writer_sink.send(buf.freeze()).await.is_err() {
                    debug!("[{}] write side closed", writer_task_flavor);
                    break;
                }
            }
            drop(writer_sink);
        });

        // Reader task: route replies to pending RPCs; forward event envelopes.
        let reader_pending = pending.clone();
        let reader_flavor = flavor.to_string();
        let reader_closed = closed_tx.clone();
        tokio::spawn(async move {
            let closed = async {
                loop {
                    let frame = match reader_stream.next().await {
                        None => break,
                        Some(Err(e)) => {
                            warn!("[{}] control read error: {e:#}", reader_flavor);
                            break;
                        }
                        Some(Ok(bytes)) => match Envelope::decode(bytes.freeze()) {
                            Ok(env) => env,
                            Err(e) => {
                                warn!("[{}] control envelope decode error: {e}", reader_flavor);
                                continue;
                            }
                        },
                    };
                    if frame.request_id != 0 {
                        let tx = { reader_pending.lock().await.remove(&frame.request_id) };
                        if let Some(tx) = tx {
                            let _ = tx.send(frame);
                            continue;
                        }
                    }
                    let Some(kind) = ControlEventKind::from_method(&frame.method) else {
                        continue;
                    };
                    if event_tx
                        .send(ControlEvent {
                            kind,
                            envelope: frame,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            };
            closed.await;
            reader_pending.lock().await.clear();
            let _ = reader_closed.send(true);
            debug!("[{}] control session read side closed", reader_flavor);
        });

        let client = ControlClient {
            writer: writer_tx,
            event_rx: Arc::new(Mutex::new(event_rx)),
            pending,
            closed_rx,
            next_request_id: Arc::new(AtomicU64::new(1)),
            flavor: flavor.to_string(),
        };

        let hello = ManagerHelloRequest {
            flavor: flavor.to_string(),
            version,
            worker_id: worker_id.unwrap_or_default().to_string(),
        };
        let reply: ManagerHelloResult = client
            .call("manager.hello", &hello)
            .await
            .context("manager.hello handshake")?;
        if !reply.success {
            bail!("control bus rejected us: {}", reply.message);
        }
        debug!("Control handshake OK: {}", reply.message);

        Ok(client)
    }

    /// Issue one `manager.*` request and await its reply.
    ///
    /// Replies with method `manager.error` are surfaced as [`anyhow::Error`];
    /// a disconnected session fails all in-flight requests.
    pub async fn call<Q, R>(&self, method: &str, request: &Q) -> Result<R>
    where
        Q: ProstMessage + Clone,
        R: ProstMessage + Default,
    {
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let env = make_envelope(id, self.flavor.clone(), "system-a", method, request.clone())
            .with_context(|| format!("encoding {method} request"))?;
        let received = self.exchange(method, env).await?;
        R::decode(received.payload.as_slice()).with_context(|| format!("decoding {method} reply"))
    }

    /// Issue one `manager.*` request with an already-encoded payload and
    /// return the reply payload bytes.
    ///
    /// This is the raw form of [`ControlClient::call`] for embedders whose
    /// protobuf types live outside this crate (for example the C API).  A
    /// `manager.error` reply is still turned into an [`anyhow::Error`].
    pub async fn call_raw(&self, method: &str, request: &[u8]) -> Result<Vec<u8>> {
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let env = Envelope {
            request_id: id,
            source: self.flavor.clone(),
            target: "system-a".to_string(),
            method: method.to_string(),
            payload: request.to_vec(),
        };
        let received = self.exchange(method, env).await?;
        Ok(received.payload)
    }

    /// Send `envelope` and await the matching reply.
    ///
    /// Shared by [`ControlClient::call`] and [`ControlClient::call_raw`]; a
    /// `manager.error` reply becomes an error, and a dead session fails every
    /// in-flight request.
    async fn exchange(&self, method: &str, envelope: Envelope) -> Result<Envelope> {
        let id = envelope.request_id;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        if self.writer.send(envelope).is_err() {
            self.pending.lock().await.remove(&id);
            bail!("control session closed (writer task gone)");
        }

        let mut closed = self.closed_rx.clone();
        let received = select! {
            r = rx => r.map_err(|_| anyhow::anyhow!("control session closed"))?,
            _ = closed.changed() => bail!("control session closed (disconnected)"),
        };

        match received.method.as_str() {
            "manager.error" => {
                let err = SimpleManagerResult::decode(received.payload.as_slice())
                    .context("decoding manager.error payload")?;
                bail!("{}: {}", method, err.message);
            }
            expected => {
                if expected != &format!("{method}.result") {
                    warn!(
                        "[{}] unexpected reply for {method}: {}",
                        self.flavor, expected
                    );
                }
                Ok(received)
            }
        }
    }

    /// The stream of server-pushed lifecycle events.
    ///
    /// The receiver closes (`recv()` returns `None`) when the session dies so
    /// the flavor's mirror loop can exit and trigger a reconnect.  Shared via
    /// an `Arc<Mutex>` because the client is itself shared, and only the
    /// bridge event loop consumes it.
    pub fn events(&self) -> Arc<Mutex<ControlEventStream>> {
        Arc::clone(&self.event_rx)
    }

    /// The bridge identity reported during the handshake.
    pub fn flavor(&self) -> &str {
        &self.flavor
    }

    /// Enqueue `job_type` for every name in `names` under `mode`.
    ///
    /// This is the shared body of the [`start`](Self::start) /
    /// [`stop`](Self::stop) / [`restart`](Self::restart) / [`reload`](Self::reload)
    /// convenience methods; it issues the same `manager.enqueue` RPC a caller
    /// would send directly.  The reply keeps the per-unit outcomes in
    /// [`EnqueueJobResult::results`], so a partially failed transaction is
    /// still observable.
    pub async fn enqueue<S: AsRef<str>>(
        &self,
        names: &[S],
        job_type: &str,
        mode: &str,
        reload_if_possible: bool,
    ) -> Result<EnqueueJobResult> {
        let request = EnqueueJobRequest {
            names: names.iter().map(|name| name.as_ref().to_string()).collect(),
            job_type: job_type.to_string(),
            mode: mode.to_string(),
            reload_if_possible,
        };
        self.call("manager.enqueue", &request).await
    }

    /// Enqueue a `start` job for every name in `names` (job mode `replace`).
    pub async fn start<S: AsRef<str>>(&self, names: &[S]) -> Result<EnqueueJobResult> {
        self.enqueue(names, "start", "replace", false).await
    }

    /// Enqueue a `stop` job for every name in `names` (job mode `replace`).
    pub async fn stop<S: AsRef<str>>(&self, names: &[S]) -> Result<EnqueueJobResult> {
        self.enqueue(names, "stop", "replace", false).await
    }

    /// Enqueue a `restart` job for every name in `names` (job mode `replace`).
    pub async fn restart<S: AsRef<str>>(&self, names: &[S]) -> Result<EnqueueJobResult> {
        self.enqueue(names, "restart", "replace", false).await
    }

    /// Enqueue a `reload` job for every name in `names` (job mode `replace`).
    pub async fn reload<S: AsRef<str>>(&self, names: &[S]) -> Result<EnqueueJobResult> {
        self.enqueue(names, "reload", "replace", false).await
    }

    /// Enqueue a `try-restart` job for every name in `names` (job mode
    /// `replace`): units that are not running collapse to a no-op.
    pub async fn try_restart<S: AsRef<str>>(&self, names: &[S]) -> Result<EnqueueJobResult> {
        self.enqueue(names, "try-restart", "replace", false).await
    }

    /// Enqueue a `reload-or-restart` job for every name in `names` (job mode
    /// `replace`): prefer a reload and fall back to a restart.
    pub async fn reload_or_restart<S: AsRef<str>>(&self, names: &[S]) -> Result<EnqueueJobResult> {
        self.enqueue(names, "reload-or-restart", "replace", true)
            .await
    }

    /// Cancel one running job by id.
    pub async fn cancel_job(&self, job_id: u64) -> Result<()> {
        let reply: CancelJobResult = self
            .call("manager.cancel_job", &CancelJobRequest { job_id })
            .await?;
        if !reply.success {
            bail!("cancel_job {job_id}: {}", reply.message);
        }
        Ok(())
    }

    /// Fetch one running job by id.
    pub async fn get_job(&self, job_id: u64) -> Result<JobInfo> {
        let reply: GetJobResult = self
            .call("manager.get_job", &GetJobRequest { job_id })
            .await?;
        if !reply.success {
            bail!("get_job {job_id}: {}", reply.message);
        }
        reply
            .job
            .ok_or_else(|| anyhow::anyhow!("get_job {job_id}: no job in reply"))
    }

    /// Jobs that must finish before `job_id` may start.
    pub async fn get_job_before(&self, job_id: u64) -> Result<Vec<JobInfo>> {
        self.job_order("manager.get_job_before", job_id).await
    }

    /// Jobs waiting for `job_id` to finish.
    pub async fn get_job_after(&self, job_id: u64) -> Result<Vec<JobInfo>> {
        self.job_order("manager.get_job_after", job_id).await
    }

    async fn job_order(&self, method: &str, job_id: u64) -> Result<Vec<JobInfo>> {
        let reply: JobOrderResult = self.call(method, &JobOrderRequest { job_id }).await?;
        if !reply.success {
            bail!("{method} {job_id}: {}", reply.message);
        }
        Ok(reply.jobs)
    }

    /// Cancel every running job.
    pub async fn clear_jobs(&self) -> Result<()> {
        let reply: SimpleManagerResult = self
            .call("manager.clear_jobs", &ClearJobsRequest {})
            .await?;
        if !reply.success {
            bail!("clear_jobs: {}", reply.message);
        }
        Ok(())
    }

    /// Replace one unit's runtime markers with `markers`.
    ///
    /// Valid values are `needs-start`, `needs-reload`, `needs-restart` and
    /// `needs-stop`; an empty slice clears them.  Returns the normalized set.
    pub async fn set_unit_markers<S: AsRef<str>>(
        &self,
        name: &str,
        markers: &[S],
    ) -> Result<Vec<String>> {
        let request = SetUnitMarkersRequest {
            name: name.to_string(),
            markers: markers.iter().map(|m| m.as_ref().to_string()).collect(),
        };
        let reply: SetUnitMarkersResult = self.call("manager.set_unit_markers", &request).await?;
        if !reply.success {
            bail!("set_unit_markers {name}: {}", reply.message);
        }
        Ok(reply.markers)
    }

    /// Enqueue the jobs requested by current unit markers.
    ///
    /// Unlike the other convenience methods this returns a partially failed
    /// reply instead of converting it into an error, so callers can inspect
    /// each unit's result.
    pub async fn enqueue_marked_jobs(&self) -> Result<EnqueueMarkedJobsResult> {
        self.call("manager.enqueue_marked_jobs", &EnqueueMarkedJobsRequest {})
            .await
    }
}

/// Convenience accessors for the RPC payload types used by bridge flavors.
pub mod calls {
    use anyhow::Result;

    use crate::proto::{
        GetUnitByInvocationRequest, GetUnitByPidRequest, GetUnitByPidResult, JobInfo,
        ListJobsRequest, ListJobsResult, ListViewsRequest, ListViewsResult, LoadUnitRequest,
        LoadUnitResult, QueryUnitsRequest, QueryUnitsResult, UnitView, UnitViewRequest,
        UnitViewResult,
    };

    use super::ControlClient;

    /// Fetch the full current unit set (initial mirror population).
    pub async fn list_views(client: &ControlClient) -> Result<Vec<UnitView>> {
        let reply: ListViewsResult = client
            .call("manager.list_views", &ListViewsRequest::default())
            .await?;
        if !reply.success {
            anyhow::bail!("list_views: {}", reply.message);
        }
        Ok(reply.units)
    }

    /// Query loaded units with `query` and return the matching views in
    /// canonical-name order.
    ///
    /// Every populated field is ANDed and the values inside one repeated
    /// field are ORed.  With `is_regex` every value is a Rust regex,
    /// otherwise it is plain text; an invalid regex surfaces as an error
    /// (the server answers with `manager.error`).
    pub async fn query_units(
        client: &ControlClient,
        query: &crate::proto::UnitQuery,
    ) -> Result<Vec<UnitView>> {
        let reply: QueryUnitsResult = client
            .call(
                "manager.query_units",
                &QueryUnitsRequest {
                    query: Some(query.clone()),
                },
            )
            .await?;
        if !reply.success {
            anyhow::bail!("query_units: {}", reply.message);
        }
        Ok(reply.units)
    }

    /// Fetch one unit's view without loading it.  This also resolves alias
    /// names server-side (the returned IR carries the canonical id).
    pub async fn unit_view(client: &ControlClient, name: &str) -> Result<UnitView> {
        let reply: UnitViewResult = client
            .call(
                "manager.unit_view",
                &UnitViewRequest {
                    name: name.to_string(),
                },
            )
            .await?;
        if !reply.success {
            anyhow::bail!("unit_view {name}: {}", reply.message);
        }
        reply
            .unit
            .ok_or_else(|| anyhow::anyhow!("unit_view {name}: no unit in reply"))
    }

    /// Current running jobs, for mirror seeding and `ListJobs`.
    pub async fn list_jobs(client: &ControlClient) -> Result<Vec<JobInfo>> {
        let reply: ListJobsResult = client
            .call("manager.list_jobs", &ListJobsRequest::default())
            .await?;
        if !reply.success {
            anyhow::bail!("list_jobs: {}", reply.message);
        }
        Ok(reply.jobs)
    }

    /// Confirm a unit is registered and fetch its view.
    pub async fn load_unit_view(
        client: &ControlClient,
        name: &str,
    ) -> Result<(LoadUnitResult, UnitView)> {
        let load: LoadUnitResult = client
            .call(
                "manager.load_unit",
                &LoadUnitRequest {
                    name: name.to_string(),
                },
            )
            .await?;
        if !load.success {
            anyhow::bail!("load_unit {name}: {}", load.message);
        }
        let reply: UnitViewResult = client
            .call(
                "manager.unit_view",
                &UnitViewRequest {
                    name: name.to_string(),
                },
            )
            .await?;
        let unit = reply
            .unit
            .ok_or_else(|| anyhow::anyhow!("unit_view {name}: no unit"))?;
        Ok((load, unit))
    }

    /// Resolve a unit by its invocation ID; returns the canonical unit name.
    pub async fn get_unit_by_invocation(
        client: &ControlClient,
        invocation_id: &str,
    ) -> Result<String> {
        let reply: GetUnitByPidResult = client
            .call(
                "manager.get_unit_by_invocation",
                &GetUnitByInvocationRequest {
                    invocation_id: invocation_id.to_string(),
                },
            )
            .await?;
        if !reply.success {
            anyhow::bail!("get_unit_by_invocation: {}", reply.message);
        }
        Ok(reply.name)
    }

    /// Resolve a unit by PID; returns the canonical unit name.
    pub async fn get_unit_by_pid(client: &ControlClient, pid: u32) -> Result<String> {
        let reply: GetUnitByPidResult = client
            .call("manager.get_unit_by_pid", &GetUnitByPidRequest { pid })
            .await?;
        if !reply.success {
            anyhow::bail!("get_unit_by_pid: {}", reply.message);
        }
        Ok(reply.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{make_envelope, recv_envelope, send_envelope};
    use crate::proto::{
        EnqueueJobRequest, EnqueueJobResult, JobEvent, ListViewsResult, ManagerHelloResult,
        SimpleManagerResult, UnitStatus, UnitView,
    };

    fn test_view(name: &str, active_state: &str) -> UnitView {
        let ir = crate::ir::UnitIR {
            id: name.to_string(),
            unit_type: Some(crate::ir::UnitType::Service),
            ..Default::default()
        };
        UnitView {
            ir_json: serde_json::to_vec(&ir).unwrap(),
            status: Some(UnitStatus {
                unit_name: name.to_string(),
                load_state: "loaded".to_string(),
                active_state: active_state.to_string(),
                ..Default::default()
            }),
        }
    }

    /// Minimal in-test control-bus server: performs the hello handshake,
    /// answers `manager.*` RPCs, and emits pre-scripted event envelopes.
    ///
    /// The script is consumed in order; the final entry is *pushed* with a
    /// nonzero request_id (a guarded reply) — every other entry is pushed as
    /// a one-way event (request_id 0).  This mirrors how System A's control
    /// bus serves bridge flavors.
    struct MockControlServer {
        framed: crate::ipc::EnvelopeFramed,
        script: Vec<Envelope>,
    }

    impl MockControlServer {
        async fn spawn(stream: UnixStream, script: Vec<Envelope>) {
            tokio::spawn(async move {
                let mut server = Self {
                    framed: crate::ipc::frame_stream(stream),
                    script,
                };
                if let Err(e) = server.run().await {
                    panic!("mock control server error: {e:#}");
                }
            });
        }

        async fn run(&mut self) -> anyhow::Result<()> {
            while let Some(env) = recv_envelope(&mut self.framed).await? {
                match env.method.as_str() {
                    "manager.hello" => {
                        let reply = ManagerHelloResult {
                            success: true,
                            message: "hello from mock".to_string(),
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.hello.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.enqueue" => {
                        let req = EnqueueJobRequest::decode(env.payload.as_slice())?;
                        let reply = EnqueueJobResult {
                            success: true,
                            message: String::new(),
                            job_id: 42,
                            unit_name: req.names[0].clone(),
                            results: vec![crate::proto::EnqueueJobUnitResult {
                                success: true,
                                message: String::new(),
                                job_id: 42,
                                unit_name: req.names[0].clone(),
                            }],
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.enqueue.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                        // Drain the pre-scripted event pushes to the session.
                        while let Some(event) = self.script.pop() {
                            send_envelope(&mut self.framed, &event).await?;
                        }
                    }
                    "manager.list_views" => {
                        let reply = ListViewsResult {
                            success: true,
                            message: String::new(),
                            units: vec![test_view("sshd.service", "active")],
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.list_views.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.list_jobs" => {
                        let reply = crate::proto::ListJobsResult {
                            success: true,
                            message: String::new(),
                            jobs: vec![],
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.list_jobs.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.cancel_job" => {
                        let reply = CancelJobResult {
                            success: true,
                            message: String::new(),
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.cancel_job.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.get_job" => {
                        let req = GetJobRequest::decode(env.payload.as_slice())?;
                        let reply = GetJobResult {
                            success: true,
                            message: String::new(),
                            job: Some(JobInfo {
                                job_id: req.job_id,
                                unit_name: "demo.service".to_string(),
                                job_type: "start".to_string(),
                                status: "running".to_string(),
                            }),
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.get_job.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.get_job_after" | "manager.get_job_before" => {
                        let req = JobOrderRequest::decode(env.payload.as_slice())?;
                        let method = env.method.clone();
                        let reply = JobOrderResult {
                            success: true,
                            message: String::new(),
                            jobs: vec![JobInfo {
                                job_id: req.job_id + 1,
                                unit_name: "next.service".to_string(),
                                job_type: "start".to_string(),
                                status: "running".to_string(),
                            }],
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            &format!("{method}.result"),
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.clear_jobs" => {
                        let reply = SimpleManagerResult {
                            success: true,
                            message: String::new(),
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.clear_jobs.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.set_unit_markers" => {
                        let req = SetUnitMarkersRequest::decode(env.payload.as_slice())?;
                        let reply = SetUnitMarkersResult {
                            success: true,
                            message: String::new(),
                            markers: req.markers,
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.set_unit_markers.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    "manager.enqueue_marked_jobs" => {
                        let reply = EnqueueMarkedJobsResult {
                            success: true,
                            message: String::new(),
                            results: vec![crate::proto::EnqueueJobUnitResult {
                                success: true,
                                message: String::new(),
                                job_id: 9,
                                unit_name: "demo.service".to_string(),
                            }],
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.enqueue_marked_jobs.result",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                    other => {
                        // Unknown RPC → manager.error so the client's `call`
                        // surfaces a clean failure instead of hanging.
                        let reply = SimpleManagerResult {
                            success: false,
                            message: format!("mock server: no handler for {other}"),
                        };
                        let reply = make_envelope(
                            env.request_id,
                            "system-a",
                            "mock-server",
                            "manager.error",
                            reply,
                        )?;
                        send_envelope(&mut self.framed, &reply).await?;
                    }
                }
            }
            Ok(())
        }
    }

    fn hello_script() -> Vec<Envelope> {
        Vec::new()
    }

    #[tokio::test]
    async fn control_socketpair_rpc_roundtrip() {
        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        MockControlServer::spawn(server_stream, hello_script()).await;

        let client = ControlClient::connect_on(client_stream, "test", None)
            .await
            .unwrap();

        // manager.hello handshake succeeded during connect; now exercise an
        // RPC through the same framed pair.
        let views = calls::list_views(&client).await.unwrap();
        assert_eq!(views.len(), 1);
        let ir: crate::ir::UnitIR = serde_json::from_slice(&views[0].ir_json).unwrap();
        assert_eq!(ir.id, "sshd.service");
        assert_eq!(views[0].status.as_ref().unwrap().active_state, "active");

        // The fixed-action convenience method funnels into `manager.enqueue`.
        let started = client.start(&["sshd.service"]).await.unwrap();
        assert!(started.success);

        // A second round-trip on the same session keeps working.
        let enqueued = calls::list_jobs(&client).await;
        assert!(enqueued.is_ok());

        client.cancel_job(7).await.unwrap();
        assert_eq!(client.get_job(7).await.unwrap().unit_name, "demo.service");
        assert_eq!(client.get_job_before(7).await.unwrap()[0].job_id, 8);
        assert_eq!(client.get_job_after(7).await.unwrap()[0].job_id, 8);
        client.clear_jobs().await.unwrap();
        assert_eq!(
            client
                .set_unit_markers("demo.service", &["needs-restart"])
                .await
                .unwrap(),
            vec!["needs-restart".to_string()]
        );
        let marked = client.enqueue_marked_jobs().await.unwrap();
        assert!(marked.success);
        assert_eq!(marked.results[0].job_id, 9);
    }

    #[tokio::test]
    async fn broadcast_reaches_every_subscriber() {
        // Two bridge flavors sharing one server.  A pushed `job.new` /
        // `job.completed` pair must reach BOTH clients, exactly like System A
        // broadcasts lifecycle events to every connected bridge.
        let (server_a, client_a) = UnixStream::pair().unwrap();
        let (server_b, client_b) = UnixStream::pair().unwrap();

        let job_new = make_envelope(
            0,
            "system-a",
            "test",
            "job.new",
            JobEvent {
                job_id: 7,
                unit_name: "sshd.service".to_string(),
                result: String::new(),
                job_type: "start".to_string(),
            },
        )
        .unwrap();
        // Reverse scripts so each session gets its own job.id.
        let mut script_a = vec![make_envelope(
            0,
            "system-a",
            "test",
            "job.completed",
            JobEvent {
                job_id: 7,
                unit_name: "sshd.service".to_string(),
                result: "done".to_string(),
                job_type: String::new(),
            },
        )
        .unwrap()];
        script_a.push(job_new.clone());
        let script_b = vec![job_new.clone()];

        MockControlServer::spawn(server_a, script_a).await;
        MockControlServer::spawn(server_b, script_b).await;

        let client_a = ControlClient::connect_on(client_a, "test-a", None)
            .await
            .unwrap();
        let client_b = ControlClient::connect_on(client_b, "test-b", None)
            .await
            .unwrap();

        // Trigger the scripted event pushes on both sessions with an RPC each.
        let events_a = client_a.events();
        let events_b = client_b.events();
        let mut rx_a = events_a.lock().await;
        let mut rx_b = events_b.lock().await;

        let _: EnqueueJobResult = client_a
            .call(
                "manager.enqueue",
                &EnqueueJobRequest {
                    names: vec!["sshd.service".to_string()],
                    job_type: "stop".to_string(),
                    mode: "replace".to_string(),
                    reload_if_possible: false,
                },
            )
            .await
            .unwrap();
        let _: EnqueueJobResult = client_b
            .call(
                "manager.enqueue",
                &EnqueueJobRequest {
                    names: vec!["sshd.service".to_string()],
                    job_type: "start".to_string(),
                    mode: "replace".to_string(),
                    reload_if_possible: false,
                },
            )
            .await
            .unwrap();

        // client_a: job.new then job.completed.
        assert_eq!(rx_a.recv().await.unwrap().kind, ControlEventKind::JobNew);
        let completed_a = rx_a.recv().await.unwrap();
        assert_eq!(completed_a.kind, ControlEventKind::JobCompleted);

        // client_b: at least the job.new push arrived.
        assert_eq!(rx_b.recv().await.unwrap().kind, ControlEventKind::JobNew);
    }
}
