use crate::config::ServiceConfig;
use crate::dbus::DbusWaiter;
use crate::notify::NotifyManager;
use crate::process::{
    run_exec_reload, start_service, start_timeout_secs_or_infinite, stop_service, ManagerScope,
};
use crate::state::{ServiceRegistry, ServiceState};
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use sysa::controller::{decode_unit_config, UnitController, UnitStatus};
use sysa::proto::UnitConfig;
use sysa::worker_ipc::EventPublisher;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::cgroup::Querier;

#[derive(Clone)]
pub struct ServiceController {
    registry: ServiceRegistry,
    event_pub: EventPublisher,
    cgroup: Querier,
    fdpass: Arc<Mutex<Option<tokio::net::UnixStream>>>,
    /// Serializes `socket.request_fd` exchanges on the fdpass stream.
    ///
    /// The stream carries no request ID: System A forwards each
    /// `socket.request_fd` to the socket worker (FIFO per requester worker)
    /// and the fds come back in that order.  Two services starting at the
    /// same time would each `recv_fd` on a dup of the same stream and could
    /// swap fds, leaving e.g. `dbus-daemon` listening on the journald socket
    /// while `/run/dbus/system_bus_socket` has no acceptor.  Holding this
    /// lock for a whole request/response round keeps the pairing exact.
    fd_request_lock: Arc<Mutex<()>>,
    notify: Option<NotifyManager>,
    dbus: DbusWaiter,
    manager_scope: ManagerScope,
}

impl ServiceController {
    pub fn new(
        registry: ServiceRegistry,
        event_pub: EventPublisher,
        cgroup: Querier,
        fdpass: Arc<Mutex<Option<tokio::net::UnixStream>>>,
        fd_request_lock: Arc<Mutex<()>>,
        notify: Option<NotifyManager>,
        dbus: DbusWaiter,
        manager_scope: ManagerScope,
    ) -> Self {
        ServiceController {
            registry,
            event_pub,
            cgroup,
            fdpass,
            fd_request_lock,
            notify,
            dbus,
            manager_scope,
        }
    }

    /// Whether the unit is `Type=notify` / `Type=notify-reload` and thus
    /// must report `READY=1` (sd_notify) before its start job completes.
    fn is_notify_type(cfg: &UnitConfig) -> bool {
        ServiceConfig::from_unit_config(cfg)
            .is_some_and(|s| matches!(s.service_type.as_str(), "notify" | "notify-reload"))
    }

    /// Wait for the service's readiness notification (Type=notify(-reload)).
    /// On failure the service is stopped and the unit is marked failed.
    async fn await_notify_start(&self, unit_name: &str, pid: u32, cfg: &UnitConfig) -> Result<()> {
        if !Self::is_notify_type(cfg) {
            return Ok(());
        }
        let Some(notify) = self.notify.as_ref() else {
            // No sd_notify listener on this platform: there is nothing to
            // wait for, so the unit becomes active as soon as it was spawned.
            self.mark_ready(unit_name);
            return Ok(());
        };
        let timeout = start_timeout_secs_or_infinite(cfg);
        notify.register_start(unit_name, pid);
        match notify.wait_ready(unit_name, pid, timeout).await {
            Ok(()) => {
                info!("{} (PID {}): reported READY=1", unit_name, pid);
                self.mark_ready(unit_name);
                Ok(())
            }
            Err(e) => {
                warn!("{} (PID {}): notify start failed: {}", unit_name, pid, e);
                let _ =
                    stop_service(self.registry.clone(), unit_name, 10, Some(&self.cgroup)).await;
                self.mark_failed(unit_name);
                self.publish_state(unit_name);
                Err(anyhow!("{}", e))
            }
        }
    }

    /// Move a service that was waiting for its readiness signal
    /// (`Type=notify` / `Type=dbus`) from `activating` to `active`.
    fn mark_ready(&self, unit_name: &str) {
        let changed = {
            let mut reg = self.registry.lock();
            match reg.get_mut(unit_name) {
                Some(inst) if inst.state == ServiceState::Starting => {
                    inst.state = ServiceState::Running;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.publish_state(unit_name);
        }
    }

    /// Mark a service `failed` after its start aborted before readiness.
    ///
    /// `stop_service` leaves the entry `Dead`, but systemd reports a unit
    /// whose start job failed as `failed` (`UNIT_FAILED`) — the boot console
    /// and `systemctl is-active` must not claim it came up.
    fn mark_failed(&self, unit_name: &str) {
        let mut reg = self.registry.lock();
        if let Some(inst) = reg.get_mut(unit_name) {
            inst.state = ServiceState::Failed;
            inst.main_pid = None;
            inst.invocation_id = None;
        }
    }

    /// Whether the unit has nothing to run: an ExecStart-less "action"
    /// service (no `[Service]` section or an empty `ExecStart=`).  In
    /// systemd such units are valid only when they carry a `SuccessAction=`/
    /// `FailureAction=` (e.g. `systemd-poweroff.service`, which exists purely
    /// to trigger `poweroff-force` on success); starting them completes
    /// immediately with no process being spawned.
    fn is_noop_service(cfg: &UnitConfig) -> bool {
        ServiceConfig::from_unit_config(cfg).is_none_or(|s| s.exec_start.is_empty())
    }

    /// Mark an ExecStart-less "action" service as started (no-process
    /// equivalent of a oneshot that exits 0): the unit becomes active and
    /// stays so, like `RemainAfterExit=yes`.
    fn mark_noop_started(
        &self,
        unit_name: &str,
        invocation_id: Option<String>,
        service: Option<&ServiceConfig>,
    ) {
        let mut reg = self.registry.lock();
        let inst = reg.entry(unit_name.to_string()).or_default();
        inst.state = ServiceState::Running;
        inst.main_pid = None;
        inst.invocation_id = invocation_id;
        inst.service_config = service.cloned();
        inst.timeout_stop_secs = service.map(|s| s.timeout_stop_secs);
        inst.remain_after_exit = service.is_some_and(|s| s.remain_after_exit);
        drop(reg);
        self.publish_state(unit_name);
    }

    /// Whether the unit is `Type=oneshot` and thus the start job must wait
    /// for the ExecStart process to exit (like systemd).
    fn is_oneshot_type(cfg: &UnitConfig) -> bool {
        ServiceConfig::from_unit_config(cfg).is_some_and(|s| s.service_type.as_str() == "oneshot")
    }

    /// Wait for the oneshot service's ExecStart process to exit.
    /// For `Type=oneshot` the start job completes only once the process
    /// exits successfully, mirroring systemd's
    /// `service_enter_start()` → `service_connect_watch_pid()` flow.
    /// On failure or timeout the unit is marked failed.
    async fn await_oneshot_exit(
        &self,
        unit_name: &str,
        pid: u32,
        mut child: tokio::process::Child,
        cfg: &UnitConfig,
    ) -> Result<()> {
        if !Self::is_oneshot_type(cfg) {
            return Ok(());
        }
        // `Type=oneshot` without an explicit `TimeoutStartSec=` has no start
        // timeout in systemd, so a long-running oneshot must not be killed
        // after the 90 s manager default.
        let timeout = start_timeout_secs_or_infinite(cfg);
        let waited = match timeout {
            Some(secs) => {
                tokio::time::timeout(std::time::Duration::from_secs(secs), child.wait()).await
            }
            None => Ok(child.wait().await),
        };
        match waited {
            Ok(Ok(status)) => {
                info!(
                    "Service {} (PID {}) exited: code={:?}, success={}",
                    unit_name,
                    pid,
                    status.code(),
                    status.success()
                );
                // `ExecStart=-`: the exit code is still recorded below, but
                // a non-zero status counts as success for the unit.
                let succeeded = {
                    let reg = self.registry.lock();
                    reg.get(unit_name)
                        .map(|inst| inst.exit_succeeded(status.success()))
                        .unwrap_or_else(|| status.success())
                };
                if !status.success() && succeeded {
                    info!(
                        "Service {}: ignoring non-zero exit code (ExecStart=- prefix)",
                        unit_name
                    );
                }
                let stay_active = ServiceConfig::from_unit_config(cfg)
                    .is_some_and(|s| succeeded && s.remain_after_exit);
                if stay_active {
                    info!(
                        "Service {}: RemainAfterExit=yes, keeping unit active after successful exit",
                        unit_name
                    );
                    {
                        let mut reg = self.registry.lock();
                        if let Some(inst) = reg.get_mut(unit_name) {
                            inst.state = ServiceState::Running;
                            inst.main_pid = None;
                            inst.last_exit_code = status.code();
                        }
                    }
                } else {
                    let state = if succeeded {
                        ServiceState::Dead
                    } else {
                        ServiceState::Failed
                    };
                    {
                        let mut reg = self.registry.lock();
                        if let Some(inst) = reg.get_mut(unit_name) {
                            inst.state = state;
                            inst.main_pid = None;
                            inst.last_exit_code = status.code();
                            inst.invocation_id = None;
                        }
                    }
                }
                self.publish_state(unit_name);
                if !succeeded {
                    let message = sysa::l10n::fmt(
                        sysa::l10n::t_("oneshot service {unit_name} exited with code {code}"),
                        &[
                            ("unit_name", &unit_name.to_string()),
                            ("code", &format!("{:?}", status.code())),
                        ],
                    );
                    // A normal exit with a non-zero status is a unit outcome,
                    // not a task malfunction: System A must still fail the
                    // start job, but it should not log a task-level warning
                    // (the pushed unit state already tells the story).  A
                    // signal death (`code() == None`) stays a task failure.
                    return Err(if status.code().is_some() {
                        anyhow::Error::new(sysa::worker_ipc::UnitFailure).context(message)
                    } else {
                        anyhow::anyhow!(message)
                    });
                }
                Ok(())
            }
            Ok(Err(e)) => {
                warn!("Error waiting for oneshot {}: {}", unit_name, e);
                {
                    let mut reg = self.registry.lock();
                    if let Some(inst) = reg.get_mut(unit_name) {
                        inst.state = ServiceState::Failed;
                        inst.main_pid = None;
                        inst.invocation_id = None;
                    }
                }
                self.publish_state(unit_name);
                Err(anyhow!(sysa::l10n::fmt(
                    sysa::l10n::t_("oneshot service {unit_name} error: {e}"),
                    &[("unit_name", &unit_name.to_string()), ("e", &e.to_string())]
                )))
            }
            Err(_) => {
                let timeout = timeout.unwrap_or_default();
                warn!(
                    "Timeout waiting for oneshot {} ({}s), stopping",
                    unit_name, timeout
                );
                let _ =
                    stop_service(self.registry.clone(), unit_name, 10, Some(&self.cgroup)).await;
                self.publish_state(unit_name);
                Err(anyhow!(sysa::l10n::fmt(
                    sysa::l10n::t_("oneshot service {unit_name} timed out after {timeout}s"),
                    &[
                        ("unit_name", &unit_name.to_string()),
                        ("timeout", &timeout.to_string())
                    ]
                )))
            }
        }
    }

    /// Whether the unit is `Type=forking` and thus the start job must wait
    /// for the ExecStart parent to exit and the daemon to be adopted.
    fn is_forking_type(cfg: &UnitConfig) -> bool {
        ServiceConfig::from_unit_config(cfg).is_some_and(|s| s.service_type == "forking")
    }

    /// Mark an activation as failed: failed state, no main process, no
    /// invocation.
    fn fail_start(&self, unit_name: &str) {
        {
            let mut reg = self.registry.lock();
            if let Some(inst) = reg.get_mut(unit_name) {
                inst.state = ServiceState::Failed;
                inst.main_pid = None;
                inst.invocation_id = None;
            }
        }
        self.publish_state(unit_name);
    }

    /// Wait for a `Type=forking` service's ExecStart parent to exit and adopt
    /// the daemonized child as the main process (systemd's
    /// `service_enter_start()` for `SERVICE_FORKING`).
    ///
    /// The start job completes only here.  Without this wait a forking service
    /// was reported active as soon as its parent forked — before the daemon
    /// was ready (plymouthd had not written `/run/plymouth/pid` yet, so
    /// lightdm's `plymouth --ping` failed and plymouthd stayed around).
    ///
    /// Returns the adopted main PID, or `None` when no daemon process can be
    /// identified and there is nothing to monitor.
    async fn await_forking_start(
        &self,
        unit_name: &str,
        pid: u32,
        mut child: tokio::process::Child,
        cfg: &UnitConfig,
        svc: &ServiceConfig,
    ) -> Result<Option<u32>> {
        let timeout = start_timeout_secs_or_infinite(cfg);
        let started = std::time::Instant::now();
        let waited = match timeout {
            Some(secs) => {
                tokio::time::timeout(std::time::Duration::from_secs(secs), child.wait()).await
            }
            None => Ok(child.wait().await),
        };
        match waited {
            Ok(Ok(status)) => {
                info!(
                    "Forking service {} (PID {}) parent exited: code={:?}, success={}",
                    unit_name,
                    pid,
                    status.code(),
                    status.success()
                );
                let (state, succeeded) = {
                    let reg = self.registry.lock();
                    match reg.get(unit_name) {
                        Some(inst) => (inst.state, inst.exit_succeeded(status.success())),
                        None => (ServiceState::Failed, status.success()),
                    }
                };
                if state != ServiceState::Starting {
                    // A concurrent stop/restart owns the unit now.
                    return Ok(None);
                }
                if !succeeded {
                    self.fail_start(unit_name);
                    let message = sysa::l10n::fmt(
                        sysa::l10n::t_("forking service {unit_name} exited with code {code}"),
                        &[
                            ("unit_name", &unit_name.to_string()),
                            ("code", &format!("{:?}", status.code())),
                        ],
                    );
                    // Like the oneshot waiter: a normal non-zero exit is a
                    // unit outcome, not a task malfunction.
                    return Err(if status.code().is_some() {
                        anyhow::Error::new(sysa::worker_ipc::UnitFailure).context(message)
                    } else {
                        anyhow::anyhow!(message)
                    });
                }

                // The daemon writes its PID file around the fork; give it the
                // rest of the start budget instead of failing on the first
                // miss.  No budget means no deadline.
                let remaining = timeout.map(|secs| {
                    std::time::Duration::from_secs(secs).saturating_sub(started.elapsed())
                });
                let main_pid = if !svc.pid_file.is_empty() {
                    match Self::wait_for_pid_file(&svc.pid_file, remaining).await {
                        Ok(daemon) => Some(daemon),
                        Err(e) => {
                            self.fail_start(unit_name);
                            return Err(e);
                        }
                    }
                } else if svc.guess_main_pid.unwrap_or(true) {
                    Self::guess_main_pid(unit_name, cfg, pid)
                } else {
                    // `GuessMainPID=no`: the service is not expected to leave
                    // a daemon behind (systemd-sysv-generator emits this for
                    // every SysV wrapper unit), so an empty cgroup is the
                    // normal case, not a warning.  `RemainAfterExit=yes` keeps
                    // the unit active without a main process.
                    None
                };
                {
                    let mut reg = self.registry.lock();
                    if let Some(inst) = reg.get_mut(unit_name) {
                        inst.state = ServiceState::Running;
                        inst.main_pid = main_pid;
                    }
                }
                self.publish_state(unit_name);
                Ok(main_pid)
            }
            Ok(Err(e)) => {
                warn!("Error waiting for forking {}: {}", unit_name, e);
                self.fail_start(unit_name);
                Err(anyhow!(sysa::l10n::fmt(
                    sysa::l10n::t_("forking service {unit_name} error: {e}"),
                    &[("unit_name", &unit_name.to_string()), ("e", &e.to_string())]
                )))
            }
            Err(_) => {
                let timeout = timeout.unwrap_or_default();
                warn!(
                    "Timeout waiting for the parent of forking service {} ({}s), stopping",
                    unit_name, timeout
                );
                let _ =
                    stop_service(self.registry.clone(), unit_name, 10, Some(&self.cgroup)).await;
                self.publish_state(unit_name);
                Err(anyhow!(sysa::l10n::fmt(
                    sysa::l10n::t_("forking service {unit_name} timed out after {timeout}s"),
                    &[
                        ("unit_name", &unit_name.to_string()),
                        ("timeout", &timeout.to_string())
                    ]
                )))
            }
        }
    }

    /// `service_load_pid_file()`: read the daemon PID from `PIDFile=`,
    /// polling until the daemon has written it (bounded by the start budget;
    /// `None` means no deadline).
    async fn wait_for_pid_file(path: &str, budget: Option<std::time::Duration>) -> Result<u32> {
        let deadline = budget.map(|budget| std::time::Instant::now() + budget);
        loop {
            match std::fs::read_to_string(path) {
                Ok(contents) => {
                    let pid = contents.trim().parse::<u32>().ok().filter(|p| *p > 0);
                    let Some(pid) = pid else {
                        return Err(anyhow!(sysa::l10n::fmt(
                            sysa::l10n::t_("PID file {path} does not contain a valid PID."),
                            &[("path", path)]
                        )));
                    };
                    if !crate::process::is_alive(pid) {
                        return Err(anyhow!(sysa::l10n::fmt(
                            sysa::l10n::t_(
                                "PID file {path} points to a process that is not running."
                            ),
                            &[("path", path)]
                        )));
                    }
                    return Ok(pid);
                }
                Err(_)
                    if deadline.map_or(true, |deadline| std::time::Instant::now() < deadline) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => {
                    return Err(anyhow!(sysa::l10n::fmt(
                        sysa::l10n::t_("Failed to read PID file {path}: {e}"),
                        &[("path", path), ("e", &e.to_string())]
                    )))
                }
            }
        }
    }

    /// `unit_search_main_pid()` fallback for forking services without
    /// `PIDFile=`.
    ///
    /// The daemonized child of the ExecStart parent was reparented to this
    /// worker (we are a child subreaper), so it is one of our direct children
    /// and belongs to the unit's cgroup.  Without a cgroup path there is no
    /// way to tell which service a child belongs to, so the caller gets
    /// `None` and simply has nothing to monitor.
    fn guess_main_pid(unit_name: &str, cfg: &UnitConfig, parent_pid: u32) -> Option<u32> {
        if cfg.cgroup_path.is_empty() {
            warn!(
                "{}: no cgroup path; cannot identify the daemonized main process of the forking service",
                unit_name
            );
            return None;
        }
        let members: std::collections::HashSet<u32> = crate::cgroup::read_pids(&cfg.cgroup_path)
            .into_iter()
            .collect();
        let mut candidates = crate::reaper::scan_children()
            .into_iter()
            .map(|(child, _)| child)
            .filter(|child| *child != parent_pid && members.contains(child));
        match (candidates.next(), candidates.next()) {
            (Some(pid), None) => Some(pid),
            (None, _) => {
                warn!(
                    "{}: no daemonized process in the unit cgroup; the forking service has no main PID",
                    unit_name
                );
                None
            }
            (Some(_), Some(_)) => {
                warn!(
                    "{}: more than one daemonized process in the unit cgroup; cannot determine the main PID",
                    unit_name
                );
                None
            }
        }
    }

    /// Whether the unit is `Type=dbus` and thus must own its `BusName=`
    /// before the start job completes.
    fn is_dbus_type(cfg: &UnitConfig) -> bool {
        ServiceConfig::from_unit_config(cfg).is_some_and(|s| s.service_type.as_str() == "dbus")
    }

    fn validate_dbus_config(cfg: &UnitConfig) -> Result<()> {
        let Some(service) = ServiceConfig::from_unit_config(cfg) else {
            return Ok(());
        };
        if service.service_type == "dbus" && service.bus_name.is_empty() {
            anyhow::bail!(sysa::l10n::t_(
                "Service is of type D-Bus but no D-Bus service name has been specified. Refusing."
            ));
        }
        Ok(())
    }

    /// Wait for the service to acquire its `BusName=` on the system bus
    /// (Type=dbus).  On failure the service is stopped and the unit is
    /// marked failed, like systemd's TimeoutStartSec kill.
    async fn await_dbus_start(&self, unit_name: &str, pid: u32, cfg: &UnitConfig) -> Result<()> {
        if !Self::is_dbus_type(cfg) {
            return Ok(());
        }
        Self::validate_dbus_config(cfg)?;
        let svc = ServiceConfig::from_unit_config(cfg).expect("dbus type implies service");
        let bus_name = svc.bus_name.as_str();
        let timeout = start_timeout_secs_or_infinite(cfg);
        match self.dbus.wait_name_owned(bus_name, pid, timeout).await {
            Ok(()) => {
                info!(
                    "{} (PID {}): acquired D-Bus name {}",
                    unit_name, pid, bus_name
                );
                self.mark_ready(unit_name);
                Ok(())
            }
            Err(e) => {
                warn!("{} (PID {}): dbus start failed: {}", unit_name, pid, e);
                if let Err(stop_err) =
                    stop_service(self.registry.clone(), unit_name, 10, Some(&self.cgroup)).await
                {
                    warn!(
                        "{} (PID {}): failed to stop service after D-Bus start failure: {}",
                        unit_name, pid, stop_err
                    );
                }
                self.mark_failed(unit_name);
                self.publish_state(unit_name);
                Err(anyhow!("{}", e))
            }
        }
    }

    /// Ask the socket worker (via the allocator) for the listener fds of the
    /// given socket units, in order.  Each request is a `socket.request_fd`
    /// envelope; the matching fd arrives back on our fdpass channel.
    ///
    /// Returns the fds together with their `LISTEN_FDNAMES` names, in the
    /// same order.  A service that declares `Sockets=`/`Requires=*.socket`
    /// expects to be spawned with those fds as `LISTEN_FDS`; starting it
    /// without them is almost never recoverable (e.g. `dbus-daemon
    /// --address=systemd:` exits silently with status 1), and consumers such
    /// as `systemd-udevd` look their sockets up by name, so every missing fd
    /// is logged with the service it belongs to.
    #[cfg(unix)]
    async fn request_listener_fds(
        &self,
        unit_name: &str,
        socket_units: &[String],
        socket_fd_names: &[String],
    ) -> (Vec<std::os::unix::io::RawFd>, Vec<String>) {
        use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
        let requested: Vec<&String> = socket_units.iter().filter(|u| !u.is_empty()).collect();
        if requested.is_empty() {
            return (Vec::new(), Vec::new());
        }
        // One request/response round at a time: the fdpass stream has no
        // correlation IDs, so concurrent rounds could swap fds between
        // services (see `fd_request_lock`).
        let _guard = self.fd_request_lock.lock().await;
        let stream = {
            let guard = self.fdpass.lock().await;
            match guard.as_ref() {
                Some(s) => {
                    let dup = nix::unistd::dup(s.as_raw_fd()).ok();
                    dup.and_then(|fd| {
                        let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
                        tokio::net::UnixStream::from_std(std_stream).ok()
                    })
                }
                None => None,
            }
        };
        let Some(stream) = stream else {
            warn!(
                "{}: no fd-pass channel; starting without listener fds for {:?}",
                unit_name, requested
            );
            return (Vec::new(), Vec::new());
        };
        let mut fds: Vec<RawFd> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for (idx, unit) in socket_units.iter().enumerate() {
            if unit.is_empty() {
                continue;
            }
            self.event_pub
                .send_envelope_bytes("socket.request_fd", unit.as_bytes().to_vec());
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                sysa::ipc::recv_fd(&stream),
            )
            .await
            {
                Ok(Ok(fd)) => {
                    fds.push(fd);
                    // `socket_fd_names` is parallel to `socket_units`: the
                    // fd just received belongs to `unit`, so it takes that
                    // entry's name (System A already defaulted it to the
                    // unit name).
                    names.push(
                        socket_fd_names
                            .get(idx)
                            .filter(|n| !n.is_empty())
                            .cloned()
                            .unwrap_or_else(|| unit.clone()),
                    );
                }
                Ok(Err(e)) => {
                    warn!("recv_fd for '{}' failed: {}", unit, e);
                    break;
                }
                Err(_) => {
                    warn!("Timed out waiting for listener fd of '{}'", unit);
                    break;
                }
            }
        }
        if fds.len() < requested.len() {
            warn!(
                "{}: obtained {} of {} listener fd(s) ({:?}); starting anyway",
                unit_name,
                fds.len(),
                requested.len(),
                requested
            );
        }
        (fds, names)
    }

    fn status_of(&self, unit_name: &str) -> UnitStatus {
        let reg = self.registry.lock();
        match reg.get(unit_name) {
            Some(inst) => {
                let mut extensions = HashMap::new();
                if let Some(code) = inst.last_exit_code {
                    extensions.insert("last_exit_code".to_string(), code.to_string());
                }
                UnitStatus {
                    unit_name: unit_name.to_string(),
                    active_state: match inst.state {
                        ServiceState::Dead => "inactive",
                        ServiceState::Failed => "failed",
                        ServiceState::Running => "active",
                        ServiceState::Starting => "activating",
                        ServiceState::Stopping => "deactivating",
                    }
                    .to_string(),
                    sub_state: inst.state.as_str().to_string(),
                    main_pid: inst.main_pid.unwrap_or(0),
                    invocation_id: inst.invocation_id.clone().unwrap_or_default(),
                    extensions,
                }
            }
            None => UnitStatus {
                unit_name: unit_name.to_string(),
                active_state: "inactive".to_string(),
                sub_state: "dead".to_string(),
                main_pid: 0,
                invocation_id: String::new(),
                extensions: HashMap::new(),
            },
        }
    }

    fn publish_state(&self, unit_name: &str) {
        let status = self.status_of(unit_name);
        self.event_pub
            .publish_unit_state_update(vec![status], false);
    }

    /// Run `ExecStartPost=` commands once the start phase completed (the main
    /// process was spawned, or a oneshot's ExecStart exited successfully).
    /// A failing command fails the start job and the unit, like systemd's
    /// `service_enter_start_post()`.
    async fn run_start_post(&self, unit_name: &str, cfg: &UnitConfig) -> Result<()> {
        let has_commands =
            ServiceConfig::from_unit_config(cfg).is_some_and(|s| !s.exec_start_post.is_empty());
        if !has_commands {
            return Ok(());
        }
        if let Err(e) =
            crate::process::run_exec_start_post(self.registry.clone(), unit_name, cfg).await
        {
            warn!("{}: ExecStartPost failed: {}", unit_name, e);
            let timeout = ServiceConfig::from_unit_config(cfg)
                .map(|s| s.timeout_stop_secs)
                .unwrap_or(30);
            let _ = stop_service(
                self.registry.clone(),
                unit_name,
                timeout,
                Some(&self.cgroup),
            )
            .await;
            {
                let mut reg = self.registry.lock();
                if let Some(inst) = reg.get_mut(unit_name) {
                    inst.state = ServiceState::Failed;
                    inst.main_pid = None;
                    inst.invocation_id = None;
                }
            }
            self.publish_state(unit_name);
            return Err(e);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl UnitController for ServiceController {
    async fn status(&self, unit_name: &str) -> Result<UnitStatus> {
        Ok(self.status_of(unit_name))
    }

    async fn sync_state(&self) -> Vec<UnitStatus> {
        let names: Vec<String> = {
            let guard = self.registry.lock();
            guard.keys().cloned().collect()
        };
        names.iter().map(|n| self.status_of(n)).collect()
    }

    async fn start(&self, unit_name: &str, config: &[u8], invocation_id: &str) -> Result<()> {
        let cfg = decode_unit_config(config)?;
        Self::validate_dbus_config(&cfg)?;
        let inv_id = if invocation_id.is_empty() {
            None
        } else {
            Some(invocation_id.to_string())
        };
        if Self::is_noop_service(&cfg) {
            // ExecStart-less "action" service (e.g. systemd-poweroff.service,
            // which only carries SuccessAction=poweroff-force).  There is
            // nothing to spawn: the start job completes immediately, exactly
            // like systemd, so the unit's SuccessAction can fire.
            info!(
                "{}: no ExecStart, start completes without spawning a process",
                unit_name
            );
            let service = ServiceConfig::from_unit_config(&cfg);
            self.mark_noop_started(unit_name, inv_id, service.as_ref());
            return Ok(());
        }
        #[cfg(unix)]
        let (listen_fds, listen_fd_names) = self
            .request_listener_fds(unit_name, &cfg.socket_units, &cfg.socket_fd_names)
            .await;
        #[cfg(not(unix))]
        let (listen_fds, listen_fd_names) = (Vec::new(), Vec::new());
        let svc = ServiceConfig::from_unit_config(&cfg).expect("non-noop service has a section");
        let (_pid, child) = start_service(
            self.registry.clone(),
            &cfg,
            inv_id,
            listen_fds,
            listen_fd_names,
            self.manager_scope,
        )
        .await?;
        {
            let mut reg = self.registry.lock();
            if let Some(inst) = reg.get_mut(unit_name) {
                inst.timeout_stop_secs = Some(svc.timeout_stop_secs);
                inst.remain_after_exit = svc.remain_after_exit;
                inst.service_config = Some(svc.clone());
            }
        }
        self.publish_state(unit_name);
        // The start job completion semantics depend on the service type:
        // - Type=oneshot: the start job completes only when ExecStart
        //   exits successfully (like systemd's service_enter_start()).
        // - Type=notify(-reload): the start job completes when READY=1
        //   is received (like systemd's service_enter_start_post()).
        // - Type=dbus: the start job completes when BusName= is owned.
        // - Type=forking: the start job completes when the ExecStart parent
        //   exited and the daemon was adopted (see `await_forking_start`).
        // - Others (simple/etc.): the start job completes as soon as the
        //   process is spawned.
        if Self::is_oneshot_type(&cfg) {
            self.await_oneshot_exit(unit_name, _pid, child, &cfg)
                .await?;
        } else if Self::is_forking_type(&cfg) {
            // Type=forking: the start job completes once the ExecStart parent
            // exited and the daemon was adopted.
            if let Some(main_pid) = self
                .await_forking_start(unit_name, _pid, child, &cfg, &svc)
                .await?
            {
                tokio::spawn(crate::ipc::monitor_service(
                    self.registry.clone(),
                    unit_name.to_string(),
                    self.event_pub.clone(),
                    crate::process::ServiceWait::Pid(main_pid),
                    main_pid,
                ));
            }
        } else {
            tokio::spawn(crate::ipc::monitor_service(
                self.registry.clone(),
                unit_name.to_string(),
                self.event_pub.clone(),
                crate::process::ServiceWait::Child(child),
                _pid,
            ));
            self.await_notify_start(unit_name, _pid, &cfg).await?;
            self.await_dbus_start(unit_name, _pid, &cfg).await?;
        }
        self.run_start_post(unit_name, &cfg).await?;
        Ok(())
    }

    async fn stop(&self, unit_name: &str) -> Result<()> {
        let timeout = {
            let reg = self.registry.lock();
            reg.get(unit_name)
                .and_then(|inst| inst.timeout_stop_secs)
                .unwrap_or(30)
        };
        stop_service(
            self.registry.clone(),
            unit_name,
            timeout,
            Some(&self.cgroup),
        )
        .await?;
        self.publish_state(unit_name);
        Ok(())
    }

    async fn restart(&self, unit_name: &str, config: &[u8], invocation_id: &str) -> Result<()> {
        let cfg = decode_unit_config(config)?;
        Self::validate_dbus_config(&cfg)?;
        if Self::is_noop_service(&cfg) {
            // ExecStart-less "action" service: restart is a no-op success
            // (there was never a process to stop or start).
            info!(
                "{}: no ExecStart, restart completes without spawning a process",
                unit_name
            );
            let inv_id = if invocation_id.is_empty() {
                None
            } else {
                Some(invocation_id.to_string())
            };
            let service = ServiceConfig::from_unit_config(&cfg);
            self.mark_noop_started(unit_name, inv_id, service.as_ref());
            return Ok(());
        }
        let timeout = ServiceConfig::from_unit_config(&cfg)
            .map(|s| s.timeout_stop_secs)
            .unwrap_or(30);
        stop_service(
            self.registry.clone(),
            unit_name,
            timeout,
            Some(&self.cgroup),
        )
        .await?;
        let inv_id = if invocation_id.is_empty() {
            None
        } else {
            Some(invocation_id.to_string())
        };
        #[cfg(unix)]
        let (listen_fds, listen_fd_names) = self
            .request_listener_fds(unit_name, &cfg.socket_units, &cfg.socket_fd_names)
            .await;
        #[cfg(not(unix))]
        let (listen_fds, listen_fd_names) = (Vec::new(), Vec::new());
        let svc = ServiceConfig::from_unit_config(&cfg).expect("non-noop service has a section");
        let (_pid, child) = start_service(
            self.registry.clone(),
            &cfg,
            inv_id,
            listen_fds,
            listen_fd_names,
            self.manager_scope,
        )
        .await?;
        {
            let mut reg = self.registry.lock();
            if let Some(inst) = reg.get_mut(unit_name) {
                inst.timeout_stop_secs = Some(svc.timeout_stop_secs);
                inst.remain_after_exit = svc.remain_after_exit;
                inst.service_config = Some(svc.clone());
            }
        }
        self.publish_state(unit_name);
        if Self::is_oneshot_type(&cfg) {
            self.await_oneshot_exit(unit_name, _pid, child, &cfg)
                .await?;
        } else if Self::is_forking_type(&cfg) {
            if let Some(main_pid) = self
                .await_forking_start(unit_name, _pid, child, &cfg, &svc)
                .await?
            {
                tokio::spawn(crate::ipc::monitor_service(
                    self.registry.clone(),
                    unit_name.to_string(),
                    self.event_pub.clone(),
                    crate::process::ServiceWait::Pid(main_pid),
                    main_pid,
                ));
            }
        } else {
            tokio::spawn(crate::ipc::monitor_service(
                self.registry.clone(),
                unit_name.to_string(),
                self.event_pub.clone(),
                crate::process::ServiceWait::Child(child),
                _pid,
            ));
            self.await_notify_start(unit_name, _pid, &cfg).await?;
            self.await_dbus_start(unit_name, _pid, &cfg).await?;
        }
        self.run_start_post(unit_name, &cfg).await?;
        Ok(())
    }

    async fn reload(&self, unit_name: &str, config: &[u8]) -> Result<()> {
        let cfg = decode_unit_config(config)?;
        let pid = {
            let reg = self.registry.lock();
            reg.get(unit_name).and_then(|i| i.main_pid)
        };
        let Some(pid) = pid else {
            anyhow::bail!(sysa::l10n::fmt(
                sysa::l10n::t_("Reload of {unit_name} failed: service is not running."),
                &[("unit_name", unit_name)],
            ))
        };
        let service = ServiceConfig::from_unit_config(&cfg).unwrap_or_default();
        let notify_reload = service.service_type == "notify-reload";
        let has_exec_reload = !service.exec_reload.is_empty();
        // Type=notify-reload: the reload job waits for RELOADING=1
        // (validated against MONOTONIC_USEC) followed by READY=1, like
        // systemd's service_notify_message_process_state().  The cycle must
        // be registered before the signal goes out so no notification can
        // slip in between.
        let wait_reload = {
            notify_reload
                && self
                    .notify
                    .as_ref()
                    .map(|n| n.register_reload(unit_name, pid))
                    .unwrap_or(false)
        };
        // ExecReload= replaces the reload signal for ordinary services.  For
        // Type=notify-reload systemd still sends the signal afterwards, so
        // the notification cycle can be observed.
        if has_exec_reload {
            run_exec_reload(self.registry.clone(), unit_name, &cfg, Some(pid)).await?;
        }
        if !has_exec_reload || notify_reload {
            #[cfg(unix)]
            {
                use nix::sys::signal;
                use nix::unistd::Pid;
                signal::kill(Pid::from_raw(pid as i32), signal::Signal::SIGHUP)
                    .context(sysa::l10n::t_("Failed to send SIGHUP"))?;
            }
        }
        if wait_reload {
            let timeout = start_timeout_secs_or_infinite(&cfg);
            let notify = self.notify.as_ref().unwrap();
            notify
                .wait_reload(unit_name, pid, timeout)
                .await
                .map_err(|e| {
                    warn!("{} (PID {}): notify reload failed: {}", unit_name, pid, e);
                    anyhow!("{}", e)
                })?;
            info!("{} (PID {}): reload completed (READY=1)", unit_name, pid);
        }
        Ok(())
    }

    /// Send a UNIX signal to this unit's processes (systemd `KillUnit`).
    ///
    /// Targets come from the unit's live cgroup, not from a cached pid: a
    /// recycled pid would otherwise receive a signal meant for a process
    /// that already exited.
    async fn signal(&self, unit_name: &str, whom: &str, signal: i32, subgroup: &str) -> Result<()> {
        let whom = KillWhom::parse(whom, KillWhom::All)?;
        if !crate::cgroup::signal_is_valid(signal) {
            return Err(anyhow!(
                sysa::l10n::t_("Signal number out of range.").to_string()
            ));
        }
        if !subgroup.is_empty() && !matches!(whom, KillWhom::Cgroup) {
            return Err(anyhow!(sysa::l10n::t_(
                "A cgroup sub-path can only be used with whom 'cgroup' or 'cgroup-fail'."
            )
            .to_string()));
        }

        let (main_pid, cached) = {
            let registry = self.registry.lock();
            registry
                .get(unit_name)
                .map(|instance| (instance.main_pid, instance.cgroup_path.clone()))
                .unwrap_or((None, None))
        };

        let mut pids: Vec<u32> = Vec::new();
        if matches!(whom, KillWhom::Main | KillWhom::All) {
            if let Some(pid) = main_pid {
                pids.push(pid);
            }
        }
        // `control` targets systemd's `ControlPID`, which this worker never
        // has (its helper processes are already part of the cgroup), so the
        // set stays empty and the call is a successful no-op.
        if matches!(whom, KillWhom::All | KillWhom::Cgroup) {
            let path = self.cgroup.resolve(unit_name, cached).await;
            match path {
                Some(path) => pids.extend(crate::cgroup::read_pids_under(&path, subgroup)),
                None if whom == KillWhom::Cgroup => {
                    return Err(anyhow!(sysa::l10n::fmt(
                        sysa::l10n::t_("Unit '{unit}' has no cgroup to signal."),
                        &[("unit", &unit_name.to_string())],
                    )));
                }
                None => {}
            }
        }

        pids.sort_unstable();
        pids.dedup();
        let signalled = pids.len();
        for pid in pids {
            if let Err(e) = crate::cgroup::send_signal(pid, signal) {
                return Err(anyhow!(sysa::l10n::fmt(
                    sysa::l10n::t_("Cannot send signal {signal} to PID {pid}: {e}"),
                    &[
                        ("signal", &signal.to_string()),
                        ("pid", &pid.to_string()),
                        ("e", &e),
                    ],
                )));
            }
        }
        info!(
            "{}: sent signal {} to {} process(es) (whom={:?}, subgroup='{}')",
            unit_name, signal, signalled, whom, subgroup
        );
        Ok(())
    }
}

/// The process set a kill request targets (systemd `KillWhom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillWhom {
    Main,
    Control,
    All,
    Cgroup,
}

impl KillWhom {
    /// Parse systemd's `whom` argument; `default` applies to the empty string
    /// (`all` for `Kill`/`KillUnit`, `cgroup` for the `*Subgroup` variants).
    fn parse(value: &str, default: KillWhom) -> Result<Self> {
        match value {
            "" => Ok(default),
            "main" | "main-fail" => Ok(KillWhom::Main),
            "control" | "control-fail" => Ok(KillWhom::Control),
            "all" | "all-fail" => Ok(KillWhom::All),
            "cgroup" | "cgroup-fail" => Ok(KillWhom::Cgroup),
            other => Err(anyhow!(sysa::l10n::fmt(
                sysa::l10n::t_("Invalid whom argument: {whom}"),
                &[("whom", &other.to_string())],
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServiceConfig;

    fn unit_config(name: &str, svc: &ServiceConfig) -> UnitConfig {
        UnitConfig {
            unit_name: name.to_string(),
            config_json: svc.to_config_json(),
            ..Default::default()
        }
    }

    fn mutate_service(mut cfg: UnitConfig, f: impl FnOnce(&mut ServiceConfig)) -> UnitConfig {
        let mut svc = ServiceConfig::from_unit_config(&cfg).unwrap_or_default();
        f(&mut svc);
        cfg.config_json = svc.to_config_json();
        cfg
    }

    fn controller() -> ServiceController {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (qtx, _qrx) = tokio::sync::mpsc::unbounded_channel();
        ServiceController::new(
            crate::state::new_registry(),
            EventPublisher::new(tx, "test-worker", Arc::default(), Arc::default()),
            Querier::new(
                EventPublisher::new(qtx, "test-worker", Arc::default(), Arc::default()),
                Arc::default(),
            ),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(())),
            None,
            DbusWaiter::default(),
            ManagerScope::System,
        )
    }

    fn dbus_cfg(bus_name: &str) -> UnitConfig {
        unit_config(
            "dbus-test.service",
            &ServiceConfig {
                service_type: "dbus".to_string(),
                bus_name: bus_name.to_string(),
                timeout_start_secs: 30,
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn dbus_type_is_detected() {
        assert!(ServiceController::is_dbus_type(&dbus_cfg(
            "org.example.Daemon"
        )));
        let cfg = mutate_service(dbus_cfg("org.example.Daemon"), |svc| {
            svc.service_type = "simple".to_string();
        });
        assert!(!ServiceController::is_dbus_type(&cfg));
    }

    #[tokio::test]
    async fn non_dbus_start_is_not_waited_on() {
        let cfg = mutate_service(dbus_cfg("org.example.Daemon"), |svc| {
            svc.service_type = "simple".to_string();
        });
        let result = controller()
            .await_dbus_start("dbus-test.service", 9999, &cfg)
            .await;
        assert!(result.is_ok(), "simple services are not gated");
    }

    #[tokio::test]
    async fn empty_bus_name_is_refused() {
        // The sysa parser refuses such units at load; the worker defends in
        // depth with the same message.
        let err = controller()
            .await_dbus_start("dbus-test.service", 9999, &dbus_cfg(""))
            .await
            .expect_err("Type=dbus without BusName= must be refused");
        assert!(
            err.to_string().contains("no D-Bus service name"),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn start_rejects_empty_bus_name_before_spawning() {
        use prost::Message;

        let ctrl = controller();
        let cfg = mutate_service(dbus_cfg(""), |svc| {
            svc.exec_start = "/usr/bin/true".to_string();
        });

        let err = ctrl
            .start("dbus-test.service", &cfg.encode_to_vec(), "")
            .await
            .expect_err("Type=dbus without BusName= must be rejected");

        assert!(
            err.to_string().contains("no D-Bus service name"),
            "unexpected: {err}"
        );
        assert!(
            !ctrl.registry.lock().contains_key("dbus-test.service"),
            "invalid D-Bus config must be rejected before the process is registered"
        );
    }

    fn oneshot_cfg() -> UnitConfig {
        unit_config(
            "oneshot-test.service",
            &ServiceConfig {
                service_type: "oneshot".to_string(),
                timeout_start_secs: 30,
                ..Default::default()
            },
        )
    }

    /// Register a unit in the controller's registry so state updates land.
    fn register_unit(ctrl: &ServiceController, name: &str) {
        use crate::state::ServiceInstance;
        let mut reg = ctrl.registry.lock();
        reg.insert(
            name.to_string(),
            ServiceInstance {
                state: ServiceState::Starting,
                main_pid: Some(9999),
                ..ServiceInstance::new()
            },
        );
    }

    #[tokio::test]
    async fn oneshot_type_is_detected() {
        assert!(ServiceController::is_oneshot_type(&oneshot_cfg()));
        let cfg = mutate_service(oneshot_cfg(), |svc| {
            svc.service_type = "simple".to_string();
        });
        assert!(!ServiceController::is_oneshot_type(&cfg));
    }

    #[tokio::test]
    async fn non_oneshot_start_is_not_waited_on() {
        let cfg = mutate_service(oneshot_cfg(), |svc| {
            svc.service_type = "simple".to_string();
        });
        assert!(
            !ServiceController::is_oneshot_type(&cfg),
            "simple should not be detected as oneshot"
        );
    }

    #[tokio::test]
    async fn start_post_failure_fails_the_unit() {
        let cfg = mutate_service(oneshot_cfg(), |svc| {
            svc.exec_start_post = vec!["/bin/false".to_string()];
        });
        let ctrl = controller();
        register_unit(&ctrl, "oneshot-test.service");
        // No live process: the stop path returns early, the unit is marked
        // failed by the post-command failure itself.
        {
            let mut reg = ctrl.registry.lock();
            let inst = reg.get_mut("oneshot-test.service").unwrap();
            inst.state = ServiceState::Dead;
            inst.main_pid = None;
        }
        let err = ctrl
            .run_start_post("oneshot-test.service", &cfg)
            .await
            .expect_err("a failing ExecStartPost must fail the start");
        assert!(
            err.to_string().contains("ExecStartPost"),
            "unexpected: {err}"
        );
        let reg = ctrl.registry.lock();
        let inst = reg.get("oneshot-test.service").expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Failed);
    }

    #[tokio::test]
    async fn await_oneshot_exit_success() {
        let child = tokio::process::Command::new("true")
            .spawn()
            .expect("failed to spawn true");
        let ctrl = controller();
        register_unit(&ctrl, "oneshot-test.service");
        let cfg = oneshot_cfg();
        let result = ctrl
            .await_oneshot_exit("oneshot-test.service", child.id().unwrap_or(0), child, &cfg)
            .await;
        assert!(result.is_ok(), "oneshot exit 0 should succeed: {result:?}");
        let reg = ctrl.registry.lock();
        let inst = reg.get("oneshot-test.service").expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Dead);
        assert_eq!(inst.last_exit_code, Some(0));
    }

    #[tokio::test]
    async fn await_oneshot_exit_failure() {
        let child = tokio::process::Command::new("false")
            .spawn()
            .expect("failed to spawn false");
        let ctrl = controller();
        register_unit(&ctrl, "oneshot-test.service");
        let cfg = oneshot_cfg();
        let result = ctrl
            .await_oneshot_exit("oneshot-test.service", child.id().unwrap_or(0), child, &cfg)
            .await;
        assert!(result.is_err(), "oneshot exit 1 should fail");
        let err = result.unwrap_err();
        // A normal exit with a non-zero status must carry the unit-failure
        // marker: System A keeps the failed job but logs no task warning.
        assert!(
            err.downcast_ref::<sysa::worker_ipc::UnitFailure>()
                .is_some(),
            "a non-zero normal exit must be marked as a unit failure: {err:#}"
        );
        let reg = ctrl.registry.lock();
        let inst = reg.get("oneshot-test.service").expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Failed);
        assert_eq!(inst.last_exit_code, Some(1));
    }

    #[tokio::test]
    async fn await_oneshot_exit_ignores_failure() {
        // `ExecStart=-...`: a non-zero exit is recorded but does not fail the
        // unit, so the start job completes successfully.
        let child = tokio::process::Command::new("false")
            .spawn()
            .expect("failed to spawn false");
        let ctrl = controller();
        register_unit(&ctrl, "oneshot-test.service");
        ctrl.registry
            .lock()
            .get_mut("oneshot-test.service")
            .expect("unit should exist")
            .ignore_failure = true;
        let cfg = oneshot_cfg();
        let result = ctrl
            .await_oneshot_exit("oneshot-test.service", child.id().unwrap_or(0), child, &cfg)
            .await;
        assert!(
            result.is_ok(),
            "an ignored non-zero exit must not fail the job: {result:?}"
        );
        let reg = ctrl.registry.lock();
        let inst = reg.get("oneshot-test.service").expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Dead);
        assert_eq!(inst.last_exit_code, Some(1));
    }

    #[tokio::test]
    async fn await_oneshot_exit_ignored_failure_remain_after_exit() {
        // plymouth-read-write.service shape: Type=oneshot, RemainAfterExit=yes
        // and `ExecStart=-...`; an ignored failure must still keep the unit
        // active.
        let cfg = mutate_service(oneshot_cfg(), |svc| {
            svc.remain_after_exit = true;
        });
        let child = tokio::process::Command::new("false")
            .spawn()
            .expect("failed to spawn false");
        let ctrl = controller();
        register_unit(&ctrl, "oneshot-test.service");
        ctrl.registry
            .lock()
            .get_mut("oneshot-test.service")
            .expect("unit should exist")
            .ignore_failure = true;
        let result = ctrl
            .await_oneshot_exit("oneshot-test.service", child.id().unwrap_or(0), child, &cfg)
            .await;
        assert!(result.is_ok(), "ignored failure must succeed: {result:?}");
        let reg = ctrl.registry.lock();
        let inst = reg.get("oneshot-test.service").expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Running);
        assert_eq!(inst.last_exit_code, Some(1));
    }

    #[tokio::test]
    async fn await_oneshot_exit_remain_after_exit() {
        let cfg = mutate_service(oneshot_cfg(), |svc| {
            svc.remain_after_exit = true;
        });
        let child = tokio::process::Command::new("true")
            .spawn()
            .expect("failed to spawn true");
        let ctrl = controller();
        register_unit(&ctrl, "oneshot-test.service");
        let result = ctrl
            .await_oneshot_exit("oneshot-test.service", child.id().unwrap_or(0), child, &cfg)
            .await;
        assert!(result.is_ok(), "oneshot exit 0 should succeed: {result:?}");
        let reg = ctrl.registry.lock();
        let inst = reg.get("oneshot-test.service").expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Running);
    }

    #[tokio::test]
    async fn noop_service_is_detected() {
        // systemd-poweroff.service carries practically no [Service] section.
        let cfg = mutate_service(oneshot_cfg(), |svc| {
            svc.exec_start = "/usr/bin/true".to_string();
        });
        assert!(
            !ServiceController::is_noop_service(&cfg),
            "oneshot with an ExecStart is not a no-op"
        );
        let mut empty = oneshot_cfg();
        empty.config_json.clear();
        assert!(
            ServiceController::is_noop_service(&empty),
            "a unit with no configured service is a no-op"
        );
        let simple = unit_config(
            "oneshot-test.service",
            &ServiceConfig {
                service_type: "simple".to_string(),
                exec_start: "/usr/bin/true".to_string(),
                ..Default::default()
            },
        );
        assert!(
            !ServiceController::is_noop_service(&simple),
            "ExecStart= set means there is something to run"
        );
        let cleared = mutate_service(simple, |svc| svc.exec_start.clear());
        assert!(
            ServiceController::is_noop_service(&cleared),
            "empty ExecStart= is a no-op"
        );
    }

    #[tokio::test]
    async fn noop_start_marks_running_without_spawning() {
        use prost::Message;
        let ctrl = controller();
        let config = UnitConfig {
            unit_name: "systemd-poweroff.service".to_string(),
            ..Default::default()
        };
        let result = ctrl
            .start("systemd-poweroff.service", &config.encode_to_vec(), "inv-1")
            .await;
        assert!(result.is_ok(), "no-op start must succeed: {result:?}");
        let reg = ctrl.registry.lock();
        let inst = reg
            .get("systemd-poweroff.service")
            .expect("unit should exist");
        assert_eq!(inst.state, ServiceState::Running);
        assert_eq!(inst.main_pid, None);
    }
}
