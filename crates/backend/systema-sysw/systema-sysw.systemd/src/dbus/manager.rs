//! Bridge implementation of `org.freedesktop.systemd1.Manager`.
//!
//! Reads come from the control-port [`UnitMirror`]; every mutation is
//! translated to a `manager.*` control RPC.  Job methods reply as soon as the
//! job is queued — the returned job path is a reference value and completion
//! arrives as the `JobRemoved` signal, exactly as systemd does.  Holding the
//! reply until the job finished would pin a caller's connection for the whole
//! job: logind sits inside `CreateSession` waiting for its `StartUnit`, so
//! every other request made against logind queues up behind that one reply.

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{debug, info};
use zbus::interface;
use zbus::{OwnedObjectPath, OwnedVariant as OwnedValue};

use super::BridgeContext;
use crate::service_install::{self, Verb};

use sysa::proto::{
    CancelJobRequest, CancelJobResult, ClearJobsRequest, EnqueueJobRequest, EnqueueJobResult,
    EnqueueMarkedJobsRequest, EnqueueMarkedJobsResult, GetJobRequest, GetJobResult, JobInfo,
    JobOrderRequest, JobOrderResult, LoadUnitRequest, LoadUnitResult, RefUnitRequest,
    RefUnitResult, ResetFailedRequest, ResetFailedUnitRequest, SimpleManagerResult,
    TransientProperty, TransientUnitRequest,
};
use sysa::unit::projection::UnitData;

// --------------------------------------------------------------------------
// Helper: D-Bus path encoding
// --------------------------------------------------------------------------

/// Encode a unit name as a D-Bus object path segment.
/// e.g. "nginx.service" → "nginx_2eservice"
pub fn encode_unit_path(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        // systemd's `sd_bus_path_encode` keeps only ASCII alphanumerics and
        // escapes every other UTF-8 byte (underscore included) as `_XX`.
        // Escaping only a subset makes `status` (which computes the path
        // client-side) look up a different object than the one registered
        // here.
        if (byte as char).is_ascii_alphanumeric() {
            out.push(byte as char);
        } else {
            out.push_str(&format!("_{byte:02x}"));
        }
    }
    out
}

/// Inverse of [`encode_unit_path`]: decode a unit object path segment.
///
/// Returns `None` when the segment is not valid UTF-8 after unescaping.
pub fn decode_unit_path(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            let hi = hex_digit(*bytes.get(i + 1)?)?;
            let lo = hex_digit(*bytes.get(i + 2)?)?;
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn unit_object_path(name: &str) -> OwnedObjectPath {
    let encoded = encode_unit_path(name);
    OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/unit/{}", encoded))
        .expect("valid unit path")
}

pub fn job_object_path(job_id: u64) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/job/{}", job_id))
        .expect("valid job path")
}

/// systemd's public `UnitFileFlags` bits.
const UNIT_FILE_RUNTIME: u64 = 1 << 0;
const UNIT_FILE_FORCE: u64 = 1 << 1;
const UNIT_FILE_PORTABLE: u64 = 1 << 2;
const UNIT_FILE_FLAGS_MASK_PUBLIC: u64 = UNIT_FILE_RUNTIME | UNIT_FILE_FORCE | UNIT_FILE_PORTABLE;

/// Decode the `WithFlags` variants' bitmask into `(runtime, force)`.
fn parse_install_flags(flags: u64, allow_force: bool) -> zbus::fdo::Result<(bool, bool)> {
    if flags & !UNIT_FILE_FLAGS_MASK_PUBLIC != 0 {
        return Err(zbus::fdo::Error::InvalidArgs(sysa::l10n::t_(
            "Invalid unit file flags.",
        )));
    }
    if flags & UNIT_FILE_PORTABLE != 0 {
        return Err(zbus::fdo::Error::NotSupported(sysa::l10n::t_(
            "Portable unit files are not supported.",
        )));
    }
    let force = flags & UNIT_FILE_FORCE != 0;
    if force && !allow_force {
        return Err(zbus::fdo::Error::InvalidArgs(sysa::l10n::t_(
            "The force flag is not accepted here.",
        )));
    }
    Ok((flags & UNIT_FILE_RUNTIME != 0, force))
}

/// Validate a job-mode string locally (the allocator enforces it too, but
/// rejecting here keeps the D-Bus error type faithful).
fn parse_job_mode(mode: &str) -> zbus::fdo::Result<()> {
    let valid = [
        "fail",
        "replace",
        "replace-irreversibly",
        "isolate",
        "flush",
        "ignore-dependencies",
        "ignore-requirements",
        "triggering",
        "restart-dependencies",
        "lenient",
        "queue",
    ];
    if valid.contains(&mode) {
        Ok(())
    } else {
        Err(zbus::fdo::Error::InvalidArgs(sysa::l10n::fmt(
            sysa::l10n::t_("Job mode {mode} invalid"),
            &[("mode", &mode.to_string())],
        )))
    }
}

/// Validate a job-type string (`bus_unit_parse_job_type()`).
fn parse_job_type(s: &str) -> zbus::fdo::Result<(&'static str, bool)> {
    match s {
        "start" => Ok(("start", false)),
        "verify-active" => Ok(("verify-active", false)),
        "stop" => Ok(("stop", false)),
        "reload" => Ok(("reload", false)),
        "restart" => Ok(("restart", false)),
        "try-restart" => Ok(("try-restart", false)),
        "try-reload" => Ok(("try-reload", false)),
        "reload-or-start" => Ok(("reload-or-start", false)),
        "nop" => Ok(("nop", false)),
        "reload-or-restart" => Ok(("restart", true)),
        "reload-or-try-restart" => Ok(("try-restart", true)),
        other => Err(zbus::fdo::Error::InvalidArgs(sysa::l10n::fmt(
            sysa::l10n::t_("Job type {other} invalid"),
            &[("other", &other.to_string())],
        ))),
    }
}

// --------------------------------------------------------------------------
// Unit info tuples (systemd D-Bus types)
// --------------------------------------------------------------------------

/// (name, description, load_state, active_state, sub_state, following,
///  object_path, job_id, job_type, job_object_path)
type UnitInfo = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

/// (job_id, unit_name, job_type, job_state, job_object_path, unit_object_path)
pub type JobInfoTuple = (
    u32,
    String,
    String,
    String,
    OwnedObjectPath,
    OwnedObjectPath,
);

/// Project a control-plane `JobInfo` into systemd's `a(usssoo)` tuple.
pub(crate) fn job_info_tuple(job: &JobInfo) -> JobInfoTuple {
    (
        job.job_id as u32,
        job.unit_name.clone(),
        job.job_type.clone(),
        job.status.clone(),
        job_object_path(job.job_id),
        unit_object_path(&job.unit_name),
    )
}

/// Errors systemd uses for job lookups.  `NoSuchJob` must keep its
/// `org.freedesktop.systemd1.NoSuchJob` name: callers such as `fsck` branch on
/// it instead of parsing the message.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.systemd1")]
pub(crate) enum JobError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NoSuchJob(String),
}

impl JobError {
    fn transport(error: impl std::fmt::Display) -> Self {
        Self::ZBus(zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed(
            error.to_string(),
        ))))
    }

    fn no_such_job(job_id: u64) -> Self {
        Self::NoSuchJob(sysa::l10n::fmt(
            sysa::l10n::t_("Job {id} does not exist."),
            &[("id", &job_id.to_string())],
        ))
    }
}

/// The `whom` selectors systemd accepts for `KillUnit` and friends.
const KILL_WHOMS: [&str; 8] = [
    "main",
    "control",
    "all",
    "main-fail",
    "control-fail",
    "all-fail",
    "cgroup",
    "cgroup-fail",
];

/// Relay a `KillUnit`-style request to System A, which forwards it to the
/// unit's worker.
///
/// Argument validation mirrors `unit_kill_common()`: an unknown `whom`, a
/// signal outside `1..=SIGRTMAX`, a non-normalized sub-path, or a sub-path
/// combined with a non-cgroup `whom` are `InvalidArgs`, and an unknown unit
/// is `NoSuchUnit`.
pub(crate) async fn signal_unit(
    ctx: &Arc<BridgeContext>,
    name: &str,
    whom: &str,
    signal: i32,
    subgroup: &str,
    default_whom: &str,
) -> Result<(), UnitLookupError> {
    let whom = if whom.is_empty() { default_whom } else { whom };
    if !KILL_WHOMS.contains(&whom) {
        return Err(UnitLookupError::invalid_args(sysa::l10n::fmt(
            sysa::l10n::t_("Invalid whom argument: {whom}"),
            &[("whom", whom)],
        )));
    }
    if !(1..=64).contains(&signal) {
        return Err(UnitLookupError::invalid_args(
            sysa::l10n::t_("Signal number out of range.").to_string(),
        ));
    }
    if !subgroup.is_empty() {
        let normalized = !subgroup.starts_with('/')
            && !subgroup
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..");
        if !normalized {
            return Err(UnitLookupError::invalid_args(
                sysa::l10n::t_("Specified cgroup sub-path is not valid.").to_string(),
            ));
        }
        if !matches!(whom, "cgroup" | "cgroup-fail") {
            return Err(UnitLookupError::invalid_args(
                sysa::l10n::t_(
                    "A cgroup sub-path can only be used with whom 'cgroup' or 'cgroup-fail'.",
                )
                .to_string(),
            ));
        }
    }

    let name = super::resolve_canonical(ctx, name).await;
    if ctx.mirror.read().get(&name).is_none() {
        return Err(UnitLookupError::NoSuchUnit(sysa::l10n::fmt(
            sysa::l10n::t_("Unit {name} is not loaded."),
            &[("name", &name.to_string())],
        )));
    }

    let request = sysa::proto::KillUnitRequest {
        name,
        whom: whom.to_string(),
        signal,
        subgroup: subgroup.to_string(),
    };
    let reply: SimpleManagerResult = ctx
        .client
        .call("manager.kill_unit", &request)
        .await
        .map_err(|e| UnitLookupError::failed(e.to_string()))?;
    if reply.success {
        Ok(())
    } else {
        Err(UnitLookupError::failed(reply.message))
    }
}

/// Errors systemd returns when resolving a unit by PID or invocation ID.
///
/// The variant names *are* the D-Bus error names: clients branch on them
/// instead of parsing the message, so they must keep systemd's spelling
/// (`NoUnitForPID`, not `NoUnitForPid`).
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.systemd1")]
pub(crate) enum UnitLookupError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NoUnitForPID(String),
    NoUnitForInvocationID(String),
    NoSuchUnit(String),
    NoSuchProcess(String),
}

impl UnitLookupError {
    fn failed(message: String) -> Self {
        Self::ZBus(zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed(
            message,
        ))))
    }

    fn invalid_args(message: String) -> Self {
        Self::ZBus(zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(
            message,
        ))))
    }
}

/// Render a 16-byte `ay` invocation ID as the 32 lowercase hex digits System A
/// reports; `None` when the caller's array is not an `sd_id128`.
fn invocation_id_hex(id: &[u8]) -> Option<String> {
    if id.len() != 16 {
        return None;
    }
    Some(id.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Convert a snapshot's invocation ID back to the 16 raw bytes systemd puts on
/// the wire.  Units that never started have no ID, which systemd reports as
/// sixteen zero bytes.
fn invocation_id_bytes(hex: &str) -> Vec<u8> {
    if hex.len() != 32 || !hex.is_ascii() {
        return vec![0; 16];
    }
    (0..16)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0))
        .collect()
}

/// Cancel one running job, keeping systemd's missing-job error name.
pub(crate) async fn cancel_job(ctx: &Arc<BridgeContext>, job_id: u64) -> Result<(), JobError> {
    let request = CancelJobRequest { job_id };
    let reply: CancelJobResult = ctx
        .client
        .call("manager.cancel_job", &request)
        .await
        .map_err(JobError::transport)?;
    if reply.success {
        Ok(())
    } else {
        Err(JobError::no_such_job(job_id))
    }
}

/// Jobs that must run after/before one job, in systemd's `a(usssoo)` shape.
pub(crate) async fn waiting_jobs(
    ctx: &Arc<BridgeContext>,
    job_id: u64,
    after: bool,
) -> Result<Vec<JobInfoTuple>, JobError> {
    let method = if after {
        "manager.get_job_after"
    } else {
        "manager.get_job_before"
    };
    let request = JobOrderRequest { job_id };
    let reply: JobOrderResult = ctx
        .client
        .call(method, &request)
        .await
        .map_err(JobError::transport)?;
    if !reply.success {
        return Err(JobError::no_such_job(job_id));
    }
    Ok(reply.jobs.iter().map(job_info_tuple).collect())
}

/// (path, state) with state "enabled"/"disabled"/"static" etc.
type UnitFileInfo = (String, String);

fn unit_info_entry(unit: &UnitData) -> UnitInfo {
    let running_job = unit.running_job_id();
    let job = (running_job != 0).then_some(running_job);
    let (job_id, job_type) = job
        .filter(|id| *id <= u32::MAX as u64)
        .map(|id| (id as u32, String::new()))
        .unwrap_or((0, String::new()));
    let job_path = if job_id > 0 {
        job_object_path(job_id as u64)
    } else {
        OwnedObjectPath::try_from("/").unwrap()
    };
    (
        unit.name().to_string(),
        unit.description().to_string(),
        unit.load_state().to_string(),
        unit.active_state().to_string(),
        if unit.sub_state().is_empty() {
            "dead".to_string()
        } else {
            unit.sub_state().to_string()
        },
        String::new(),
        unit_object_path(unit.name()),
        job_id,
        job_type,
        job_path,
    )
}

// --------------------------------------------------------------------------
// Value translation for property bags (a(sv) → proto PropertyBag)
// --------------------------------------------------------------------------

/// Read the PID a pidfd refers to.
///
/// The kernel writes a `Pid:` line into a pidfd's `fdinfo` and nothing of the
/// sort for any other kind of descriptor, which is how the two are told apart;
/// `Ok(None)` therefore means "this is not a pidfd".
fn pid_from_pidfd(raw: std::os::fd::RawFd) -> std::io::Result<Option<u32>> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{raw}"))?;
    Ok(info
        .lines()
        .find_map(|line| line.strip_prefix("Pid:").map(str::trim))
        .and_then(|pid| pid.parse().ok()))
}

/// Push one proto property entry for `key`, expanding string/u32/u64/bool
/// arrays into multiple same-key `Value::S` / `Value::U` / `Value::B` entries
/// so the server's `prop_strings` / `prop_u32s` bag readers reconstruct the
/// list (systemd `a(sv)` list semantics).
fn push_prop_value(out: &mut Vec<TransientProperty>, key: &str, value: &OwnedValue) {
    let value: zbus::Variant = match value.try_clone() {
        Ok(v) => v.into(),
        Err(_) => return,
    };
    match value {
        zbus::Variant::Array(array) => {
            let sig = array.element_signature().to_string();
            for item in array.inner() {
                match sig.as_str() {
                    "s" => {
                        if let zbus::Variant::Str(s) = item {
                            push_prop_entry(
                                out,
                                key,
                                sysa::proto::manager_value::Value::S(s.to_string()),
                            );
                        }
                    }
                    "u" => {
                        if let zbus::Variant::U32(u) = item {
                            push_prop_entry(
                                out,
                                key,
                                sysa::proto::manager_value::Value::U(*u as u64),
                            );
                        }
                    }
                    "t" => {
                        if let zbus::Variant::U64(u) = item {
                            push_prop_entry(out, key, sysa::proto::manager_value::Value::U(*u));
                        }
                    }
                    "b" => {
                        if let zbus::Variant::Bool(b) = item {
                            push_prop_entry(out, key, sysa::proto::manager_value::Value::B(*b));
                        }
                    }
                    "h" => {
                        // `PIDFDs=` (ah) — logind names a session scope's
                        // processes by pidfd.  The control protocol has no
                        // file-descriptor type, so resolve each descriptor to
                        // the PID it refers to while it is still open here.
                        if let zbus::Variant::Fd(fd) = item {
                            match pid_from_pidfd(fd.as_raw_fd()) {
                                Ok(Some(pid)) => push_prop_entry(
                                    out,
                                    key,
                                    sysa::proto::manager_value::Value::U(pid as u64),
                                ),
                                Ok(None) => debug!(
                                    "dropping {key} entry: fd {} is not a pidfd",
                                    fd.as_raw_fd()
                                ),
                                Err(e) => debug!(
                                    "dropping {key} entry: cannot read fdinfo for fd {}: {e}",
                                    fd.as_raw_fd()
                                ),
                            }
                        }
                    }
                    "(ss)" => {
                        // Container-valued trigger properties: systemd's
                        // transient `Paths` is `a(ss)` (path type + path) and
                        // `TimersCalendar` is `a(ss)` ("OnCalendar" + spec).
                        // One property holds every directive there, while the
                        // control plane models each directive as its own key,
                        // so each pair is flattened into `key = value`.
                        // Dropping them (the previous behavior) left a
                        // transient timer/path with an empty configuration,
                        // which its worker reports as a failure with no log.
                        if let zbus::Variant::Structure(st) = item {
                            if let Some((k, v)) = struct_string_pair(st) {
                                push_prop_entry(out, &k, sysa::proto::manager_value::Value::S(v));
                            }
                        }
                    }
                    "(st)" => {
                        // `TimersMonotonic` (`a(st)`: timer base + usec) — the
                        // modern spelling of the `OnBootSec=`-style triggers.
                        if let zbus::Variant::Structure(st) = item {
                            if let Some((k, usec)) = struct_usec_pair(st) {
                                push_prop_entry(
                                    out,
                                    &k,
                                    sysa::proto::manager_value::Value::U(usec),
                                );
                            }
                        }
                    }
                    "(sasb)" => {
                        // `ExecStart=` (and friends) — one command element per
                        // struct: (argv[0], argv, ignore_failure).
                        if let zbus::Variant::Structure(st) = item {
                            match exec_of_struct(st) {
                                Some(ex) => push_prop_entry(
                                    out,
                                    key,
                                    sysa::proto::manager_value::Value::Exec(ex),
                                ),
                                None => debug!("dropping {key} entry: malformed exec struct"),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => push_scalar_entry(out, key, value),
    }
}

/// Decode one `(ss)` struct element into `(key, value)` — the element shape of
/// `Paths` (path type + path) and `TimersCalendar` ("OnCalendar" + spec).
fn struct_string_pair(st: &zbus::Structure) -> Option<(String, String)> {
    let fields = st.fields();
    if fields.len() != 2 {
        return None;
    }
    match (&fields[0], &fields[1]) {
        (zbus::Variant::Str(k), zbus::Variant::Str(v)) => Some((k.to_string(), v.to_string())),
        _ => None,
    }
}

/// Decode one `(st)` struct element into `(key, usec)` — the element shape of
/// `TimersMonotonic` (timer base + microsecond count).
fn struct_usec_pair(st: &zbus::Structure) -> Option<(String, u64)> {
    let fields = st.fields();
    if fields.len() != 2 {
        return None;
    }
    match (&fields[0], &fields[1]) {
        (zbus::Variant::Str(k), zbus::Variant::U64(usec)) => Some((k.to_string(), *usec)),
        _ => None,
    }
}

fn push_prop_entry(
    out: &mut Vec<TransientProperty>,
    key: &str,
    value: sysa::proto::manager_value::Value,
) {
    out.push(TransientProperty {
        key: key.to_string(),
        value: Some(sysa::proto::ManagerValue { value: Some(value) }),
    });
}

/// Decode one `(s a(s) b)` exec struct (the element type of `ExecStart=`).
fn exec_of_struct(st: &zbus::Structure) -> Option<sysa::proto::Exec> {
    let fields = st.fields();
    if fields.len() != 3 {
        return None;
    }
    let path = fields.first().and_then(|f| match f {
        zbus::Variant::Str(s) => Some(s.to_string()),
        _ => None,
    })?;
    let args = match fields.get(1) {
        Some(zbus::Variant::Array(arr)) => {
            let mut args = Vec::with_capacity(arr.inner().len());
            for a in arr.inner() {
                match a {
                    zbus::Variant::Str(s) => args.push(s.to_string()),
                    _ => return None,
                }
            }
            args
        }
        _ => return None,
    };
    let ignore_failure = match fields.get(2) {
        Some(zbus::Variant::Bool(b)) => *b,
        _ => return None,
    };
    Some(sysa::proto::Exec {
        path,
        args,
        ignore_failure,
    })
}

/// Convert the aux unit list of a `StartTransientUnit` call into proto
/// payloads.  systemd-run ships the companion `NAME.service` of a transient
/// timer/path here with its own property bag (`ExecStart=` et al).
fn aux_units_to_proto(
    aux: Vec<(String, Vec<(String, OwnedValue)>)>,
) -> Vec<sysa::proto::TransientUnit> {
    aux.iter()
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, props)| sysa::proto::TransientUnit {
            name: name.clone(),
            properties: properties_to_bag(props),
        })
        .collect()
}

fn push_scalar_entry(out: &mut Vec<TransientProperty>, key: &str, value: zbus::Variant) {
    let v = match value {
        zbus::Variant::Str(s) => sysa::proto::manager_value::Value::S(s.to_string()),
        zbus::Variant::Bool(b) => sysa::proto::manager_value::Value::B(b),
        zbus::Variant::U64(u) => sysa::proto::manager_value::Value::U(u),
        zbus::Variant::U32(u) => sysa::proto::manager_value::Value::U(u as u64),
        zbus::Variant::I64(i) => sysa::proto::manager_value::Value::I(i),
        zbus::Variant::I32(i) => sysa::proto::manager_value::Value::I(i as i64),
        _ => return,
    };
    push_prop_entry(out, key, v);
}

/// Convert an `a(sv)` property array into proto `TransientProperty` entries.
/// Unknown value types are dropped (systemd ignores unrecognised properties).
fn properties_to_bag(properties: &[(String, OwnedValue)]) -> Option<sysa::proto::PropertyBag> {
    let mut out = Vec::new();
    for (key, value) in properties {
        push_prop_value(&mut out, key, value);
    }
    Some(sysa::proto::PropertyBag { properties: out })
}

// --------------------------------------------------------------------------
// Manager interface
// --------------------------------------------------------------------------

pub struct ManagerInterface {
    pub ctx: Arc<BridgeContext>,
}

impl ManagerInterface {
    pub fn new(ctx: Arc<BridgeContext>) -> Self {
        ManagerInterface { ctx }
    }

    /// Enqueue a job by type string and return its job path immediately.
    ///
    /// systemd's `bus_unit_queue_job()` sends the reply before the job has run
    /// (`sd_bus_message_send(reply)` sits ahead of the job's own state
    /// machine), so callers learn the outcome from `JobRemoved` rather than
    /// from this method's reply.  Waiting here would pin a caller's connection
    /// for the whole job, which is what froze logind: it blocks inside
    /// `CreateSession` on this reply, and `systemd-user-runtime-dir`'s property
    /// reads against logind then queue up until the reply finally lands.
    async fn enqueue_job(
        &self,
        name: &str,
        job_type: &str,
        mode: &str,
        reload_if_possible: bool,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let req = EnqueueJobRequest {
            names: vec![name.to_string()],
            job_type: job_type.to_string(),
            mode: mode.to_string(),
            reload_if_possible,
        };
        let reply: EnqueueJobResult = self
            .ctx
            .client
            .call("manager.enqueue", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if !reply.success {
            return Err(zbus::fdo::Error::Failed(reply.message));
        }
        super::ensure_unit_object(&self.ctx, &reply.unit_name).await;
        Ok(job_object_path(reply.job_id))
    }

    async fn emit_reloading(&self, active: bool) {
        let Some(conn) = super::connection(&self.ctx) else {
            return;
        };
        if let Ok(signal_ctx) =
            zbus::object_server::SignalEmitter::new(conn, "/org/freedesktop/systemd1")
        {
            let _ = ManagerInterface::reloading(&signal_ctx, active).await;
        }
    }

    /// Resolve the PID of the process owning the given unique bus name.
    async fn sender_pid(&self, header: zbus::message::Header<'_>) -> Option<u32> {
        let conn = match super::connection(&self.ctx) {
            Some(c) => c.clone(),
            None => return None,
        };
        let sender = header.sender()?.as_str();
        let proxy = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
        let bus_name = zbus::names::BusName::try_from(sender).ok()?;
        proxy.get_connection_unix_process_id(bus_name).await.ok()
    }

    /// Execute an install verb and emit `UnitFilesChanged` afterwards.
    async fn install_op(
        &self,
        verb: Verb,
        names: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<service_install::Outcome> {
        let outcome = service_install::run(self.ctx.install_fallback, verb, names, runtime, force)
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        // `get-default` is the only read-only verb, and it alone fills
        // `default_target`.
        if outcome.default_target.is_none() {
            self.emit_unit_files_changed().await;
        }
        Ok(outcome)
    }

    async fn emit_unit_files_changed(&self) {
        let Some(conn) = super::connection(&self.ctx) else {
            return;
        };
        if let Ok(signal_ctx) =
            zbus::object_server::SignalEmitter::new(conn, "/org/freedesktop/systemd1")
        {
            let _ = ManagerInterface::unit_files_changed(&signal_ctx).await;
        }
    }
}

// --------------------------------------------------------------------------
// Writable manager state
// --------------------------------------------------------------------------

// The shim arms no hardware or kernel watchdog, so the timeout overrides are
// recorded — and reported back verbatim — without arming anything.
static RUNTIME_WATCHDOG_USEC: AtomicU64 = AtomicU64::new(0);
static REBOOT_WATCHDOG_USEC: AtomicU64 = AtomicU64::new(0);
static KEXEC_WATCHDOG_USEC: AtomicU64 = AtomicU64::new(0);

// Nothing pings a service watchdog yet, but the flag is writable like
// systemd's so `systemctl` can toggle it without an error.
static SERVICE_WATCHDOGS: AtomicBool = AtomicBool::new(true);

#[interface(name = "org.freedesktop.systemd1.Manager")]
impl ManagerInterface {
    // ------------------------------------------------------------------
    // D-Bus signals
    // ------------------------------------------------------------------

    #[zbus(signal)]
    pub async fn job_new(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn job_removed(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn unit_removed(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        id: String,
        unit: OwnedObjectPath,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn reloading(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        active: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn unit_files_changed(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::Result<()>;

    // ------------------------------------------------------------------
    // Unit lookup methods
    // ------------------------------------------------------------------

    #[zbus(out_args("unit"))]
    async fn get_unit(&self, name: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        debug!("D-Bus GetUnit: {}", name);
        let name = super::resolve_canonical(&self.ctx, name).await;
        // A mirrored unit that is really loaded already has its D-Bus object;
        // re-assert it because the registration may still be in flight.
        let loaded = self
            .ctx
            .mirror
            .read()
            .get(&name)
            .map(|unit| unit.load_state() == "loaded")
            .unwrap_or(false);
        if loaded {
            super::ensure_unit_object(&self.ctx, &name).await;
            return Ok(unit_object_path(&name));
        }
        // Unknown or only `not-found` in the mirror: load the definition on
        // demand, exactly like `LoadUnit`.  System A materializes a template
        // instance (`modprobe@ntfs.service` from `modprobe@.service`) without
        // starting it, so `status` behaves like it does under systemd.  The
        // fresh snapshot replaces the `not-found` one before the object is
        // registered, otherwise its properties would lie.
        match systema_sysw_common::calls::load_unit_view(&self.ctx.client, &name).await {
            Ok((load, view)) => {
                self.ctx.mirror.write().upsert(view);
                super::ensure_unit_object(&self.ctx, &load.name).await;
                Ok(unit_object_path(&load.name))
            }
            Err(_) => Err(zbus::fdo::Error::UnknownObject(sysa::l10n::fmt(
                sysa::l10n::t_("Unit {name} is not loaded."),
                &[("name", &name.to_string())],
            ))),
        }
    }

    /// systemd treats PID 0 as "the caller" and rejects values that cannot be
    /// a `pid_t` (`u` is unsigned on the wire, `pid_t` is signed).
    async fn caller_pid_if_zero(
        &self,
        pid: u32,
        header: zbus::message::Header<'_>,
    ) -> Result<u32, UnitLookupError> {
        if pid > i32::MAX as u32 {
            return Err(UnitLookupError::invalid_args(sysa::l10n::fmt(
                sysa::l10n::t_("Invalid PID {pid}"),
                &[("pid", &pid.to_string())],
            )));
        }
        if pid != 0 {
            return Ok(pid);
        }
        self.sender_pid(header).await.ok_or_else(|| {
            UnitLookupError::failed(
                sysa::l10n::t_("Failed to determine the caller PID.").to_string(),
            )
        })
    }

    fn unit_name_for_pid(&self, pid: u32) -> Result<String, UnitLookupError> {
        self.ctx.mirror.read().find_by_pid(pid).ok_or_else(|| {
            UnitLookupError::NoUnitForPID(sysa::l10n::fmt(
                sysa::l10n::t_("PID {pid} does not belong to any loaded unit."),
                &[("pid", &pid.to_string())],
            ))
        })
    }

    #[zbus(name = "GetUnitByPID")]
    #[zbus(out_args("unit"))]
    async fn get_unit_by_pid(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        pid: u32,
    ) -> Result<OwnedObjectPath, UnitLookupError> {
        debug!("D-Bus GetUnitByPID: pid={pid}");
        let pid = self.caller_pid_if_zero(pid, header).await?;
        Ok(unit_object_path(&self.unit_name_for_pid(pid)?))
    }

    #[zbus(name = "GetUnitByPIDFD")]
    #[zbus(out_args("unit", "unit_id", "invocation_id"))]
    async fn get_unit_by_pidfd(
        &self,
        pidfd: zbus::OwnedFd,
    ) -> Result<(OwnedObjectPath, String, Vec<u8>), UnitLookupError> {
        debug!("D-Bus GetUnitByPIDFD");
        let raw = pidfd.as_raw_fd();
        let pid = match pid_from_pidfd(raw) {
            Ok(Some(pid)) => pid,
            Ok(None) => {
                return Err(UnitLookupError::invalid_args(sysa::l10n::fmt(
                    sysa::l10n::t_("fd {raw} is not a pidfd (no Pid: entry in fdinfo)"),
                    &[("raw", &raw.to_string())],
                )));
            }
            Err(e) => {
                return Err(UnitLookupError::invalid_args(sysa::l10n::fmt(
                    sysa::l10n::t_("cannot read fdinfo for fd {raw}: {e}"),
                    &[("raw", &raw.to_string()), ("e", &e.to_string())],
                )));
            }
        };
        let name = self.unit_name_for_pid(pid)?;
        let invocation_id = self
            .ctx
            .mirror
            .read()
            .get(&name)
            .map(|unit| invocation_id_bytes(unit.invocation_id()))
            .unwrap_or_else(|| vec![0; 16]);
        // systemd re-checks the PIDFD after the lookup and reports a vanished
        // process instead of answering with a stale unit.
        match pid_from_pidfd(raw) {
            Ok(Some(current)) if current == pid => {}
            _ => {
                return Err(UnitLookupError::NoSuchProcess(sysa::l10n::fmt(
                    sysa::l10n::t_("The PIDFD's PID {pid} changed during the lookup operation."),
                    &[("pid", &pid.to_string())],
                )));
            }
        }
        Ok((unit_object_path(&name), name, invocation_id))
    }

    #[zbus(out_args("unit"))]
    async fn load_unit(&self, name: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        debug!("D-Bus LoadUnit: {}", name);
        let req = LoadUnitRequest {
            name: name.to_string(),
        };
        let reply: LoadUnitResult = self
            .ctx
            .client
            .call("manager.load_unit", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if !reply.success {
            return Err(zbus::fdo::Error::Failed(reply.message));
        }
        super::ensure_unit_object(&self.ctx, &reply.name).await;
        Ok(unit_object_path(&reply.name))
    }

    // ------------------------------------------------------------------
    // Job enqueueing methods
    // ------------------------------------------------------------------

    #[zbus(out_args("job"))]
    pub(crate) async fn start_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus StartUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "start", mode, false).await
    }

    /// Queue a start job on behalf of an
    /// `org.freedesktop.systemd1.Activator.ActivationRequest`.
    ///
    /// systemd's `signal_activation_request()` only enqueues: a signal has no
    /// reply, so dbus-daemon learns the activation succeeded by watching the
    /// unit claim its bus name, not from us.
    pub(crate) async fn enqueue_for_activation(&self, unit: &str) -> zbus::fdo::Result<()> {
        self.enqueue_job(unit, "start", "replace", false).await?;
        Ok(())
    }

    #[zbus(out_args("job"))]
    pub(crate) async fn stop_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus StopUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "stop", mode, false).await
    }

    #[zbus(out_args("job"))]
    pub(crate) async fn restart_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus RestartUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "restart", mode, false).await
    }

    #[zbus(out_args("job"))]
    pub(crate) async fn reload_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus ReloadUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "reload", mode, false).await
    }

    /// Send a UNIX signal to a unit's processes (`Manager.KillUnit`).
    async fn kill_unit(&self, name: &str, whom: &str, signal: i32) -> Result<(), UnitLookupError> {
        info!(
            "D-Bus KillUnit: {} (whom='{}', signal={})",
            name, whom, signal
        );
        signal_unit(&self.ctx, name, whom, signal, "", "all").await
    }

    /// Send a UNIX signal to one cgroup sub-path of a unit
    /// (`Manager.KillUnitSubgroup`).
    #[zbus(name = "KillUnitSubgroup")]
    async fn kill_unit_subgroup(
        &self,
        name: &str,
        whom: &str,
        subgroup: &str,
        signal: i32,
    ) -> Result<(), UnitLookupError> {
        info!(
            "D-Bus KillUnitSubgroup: {} (whom='{}', subgroup='{}', signal={})",
            name, whom, subgroup, signal
        );
        signal_unit(&self.ctx, name, whom, signal, subgroup, "cgroup").await
    }

    #[zbus(out_args("job"))]
    pub(crate) async fn try_restart_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus TryRestartUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "try-restart", mode, false).await
    }

    async fn try_reload_unit(&self, name: &str, mode: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus TryReloadUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "try-reload", mode, false).await
    }

    #[zbus(out_args("job"))]
    pub(crate) async fn reload_or_restart_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus ReloadOrRestartUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "reload-or-restart", mode, true)
            .await
    }

    #[zbus(out_args("job"))]
    pub(crate) async fn reload_or_try_restart_unit(
        &self,
        name: &str,
        mode: &str,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus ReloadOrTryRestartUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        self.enqueue_job(name, "reload-or-try-restart", mode, true)
            .await
    }

    #[zbus(out_args(
        "job_id",
        "job_path",
        "unit_id",
        "unit_path",
        "job_type",
        "affected_jobs"
    ))]
    pub(crate) async fn enqueue_unit_job(
        &self,
        name: &str,
        job_type: &str,
        job_mode: &str,
    ) -> zbus::fdo::Result<(
        u32,
        OwnedObjectPath,
        String,
        OwnedObjectPath,
        String,
        Vec<(u32, OwnedObjectPath, String, OwnedObjectPath, String)>,
    )> {
        info!(
            "D-Bus EnqueueUnitJob: unit={} job_type={} job_mode={}",
            name, job_type, job_mode
        );
        let (kind, reload_if_possible) = parse_job_type(job_type)?;
        parse_job_mode(job_mode)?;
        let req = EnqueueJobRequest {
            names: vec![name.to_string()],
            job_type: kind.to_string(),
            mode: job_mode.to_string(),
            reload_if_possible,
        };
        let reply: EnqueueJobResult = self
            .ctx
            .client
            .call("manager.enqueue", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if !reply.success {
            return Err(zbus::fdo::Error::Failed(reply.message));
        }
        super::ensure_unit_object(&self.ctx, &reply.unit_name).await;
        Ok((
            reply.job_id as u32,
            job_object_path(reply.job_id),
            reply.unit_name.clone(),
            unit_object_path(&reply.unit_name),
            kind.to_string(),
            Vec::new(),
        ))
    }

    #[zbus(out_args("jobs"))]
    async fn enqueue_unit_job_many(
        &self,
        units: Vec<String>,
        job_type: &str,
        job_mode: &str,
        flags: u64,
    ) -> zbus::fdo::Result<Vec<(u32, OwnedObjectPath, String, OwnedObjectPath, String)>> {
        info!(
            "D-Bus EnqueueUnitJobMany: {} unit(s), job_type={}, job_mode={}",
            units.len(),
            job_type,
            job_mode
        );
        if units.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                sysa::l10n::t_("At least one unit name is required.").to_string(),
            ));
        }
        if flags != 0 {
            return Err(zbus::fdo::Error::InvalidArgs(
                sysa::l10n::t_("Flags are not supported yet and must be 0.").to_string(),
            ));
        }
        let (kind, reload_if_possible) = parse_job_type(job_type)?;
        parse_job_mode(job_mode)?;
        let req = EnqueueJobRequest {
            names: units,
            job_type: kind.to_string(),
            mode: job_mode.to_string(),
            reload_if_possible,
        };
        let reply: EnqueueJobResult = self
            .ctx
            .client
            .call("manager.enqueue", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if !reply.success {
            return Err(zbus::fdo::Error::Failed(reply.message));
        }
        let mut jobs = Vec::with_capacity(reply.results.len());
        for result in reply.results {
            if !result.success {
                return Err(zbus::fdo::Error::Failed(result.message));
            }
            super::ensure_unit_object(&self.ctx, &result.unit_name).await;
            jobs.push((
                result.job_id as u32,
                job_object_path(result.job_id),
                result.unit_name.clone(),
                unit_object_path(&result.unit_name),
                kind.to_string(),
            ));
        }
        Ok(jobs)
    }

    #[zbus(out_args("job"))]
    async fn start_transient_unit(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        name: &str,
        mode: &str,
        properties: Vec<(String, OwnedValue)>,
        aux: Vec<(String, Vec<(String, OwnedValue)>)>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        info!("D-Bus StartTransientUnit: {} (mode={})", name, mode);
        parse_job_mode(mode)?;
        let sender_pid = self.sender_pid(header).await;
        let req = TransientUnitRequest {
            name: name.to_string(),
            kind: String::new(),
            properties: properties_to_bag(&properties),
            sender_pid: sender_pid.unwrap_or(0),
            mode: mode.to_string(),
            aux_units: aux_units_to_proto(aux),
        };
        let reply: EnqueueJobResult = self
            .ctx
            .client
            .call("manager.start_transient", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if !reply.success {
            return Err(zbus::fdo::Error::Failed(reply.message));
        }
        super::ensure_unit_object(&self.ctx, &reply.unit_name).await;
        Ok(job_object_path(reply.job_id))
    }

    async fn start_transient_unit_many(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        units: Vec<(String, Vec<(String, OwnedValue)>)>,
        mode: &str,
        _aux_units: Vec<(String, Vec<(String, OwnedValue)>)>,
    ) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        info!(
            "D-Bus StartTransientUnitMany: {} unit(s), mode={}",
            units.len(),
            mode
        );
        parse_job_mode(mode)?;
        let sender_pid = self.sender_pid(header).await;
        let mut jobs = Vec::with_capacity(units.len());
        let aux_units = aux_units_to_proto(_aux_units);
        for (name, properties) in units {
            let req = TransientUnitRequest {
                name: name.clone(),
                kind: String::new(),
                properties: properties_to_bag(&properties),
                sender_pid: sender_pid.unwrap_or(0),
                mode: mode.to_string(),
                aux_units: aux_units.clone(),
            };
            let reply: EnqueueJobResult = self
                .ctx
                .client
                .call("manager.start_transient", &req)
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            if !reply.success {
                return Err(zbus::fdo::Error::Failed(reply.message));
            }
            super::ensure_unit_object(&self.ctx, &reply.unit_name).await;
            jobs.push(job_object_path(reply.job_id));
        }
        Ok(jobs)
    }

    pub(crate) async fn set_unit_properties(
        &self,
        name: &str,
        runtime: bool,
        properties: Vec<(String, OwnedValue)>,
    ) -> zbus::fdo::Result<()> {
        info!("D-Bus SetUnitProperties: {} (runtime={})", name, runtime);
        // The shim has no persistent drop-in store, so a request for
        // persistent properties degrades to the live resource-control
        // section instead of failing.
        if !runtime {
            debug!("D-Bus SetUnitProperties: persistent update applied at runtime");
        }
        let req = sysa::proto::SetUnitPropertiesRequest {
            name: name.to_string(),
            mode: "replace".to_string(),
            properties: properties_to_bag(&properties),
        };
        let reply: SimpleManagerResult = self
            .ctx
            .client
            .call("manager.set_unit_properties", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    // ------------------------------------------------------------------
    // Listing methods
    // ------------------------------------------------------------------

    #[zbus(out_args("units"))]
    async fn list_units(&self) -> zbus::fdo::Result<Vec<UnitInfo>> {
        debug!("D-Bus ListUnits");
        let mirror = self.ctx.mirror.read();
        let result: Vec<UnitInfo> = mirror
            .names()
            .iter()
            .filter_map(|n| mirror.get(n).map(unit_info_entry))
            .collect();
        Ok(result)
    }

    #[zbus(out_args("units"))]
    async fn list_units_filtered(&self, states: Vec<String>) -> zbus::fdo::Result<Vec<UnitInfo>> {
        debug!("D-Bus ListUnitsFiltered: states={:?}", states);
        let mirror = self.ctx.mirror.read();
        let result: Vec<UnitInfo> = mirror
            .names()
            .into_iter()
            .filter_map(|n| mirror.get(&n).map(unit_info_entry))
            .filter(|info| states.is_empty() || states.iter().any(|s| s == &info.2))
            .collect();
        Ok(result)
    }

    #[zbus(out_args("units"))]
    async fn list_units_by_patterns(
        &self,
        states: Vec<String>,
        patterns: Vec<String>,
    ) -> zbus::fdo::Result<Vec<UnitInfo>> {
        debug!(
            "D-Bus ListUnitsByPatterns: states={:?} patterns={:?}",
            states, patterns
        );
        let mirror = self.ctx.mirror.read();
        let result: Vec<UnitInfo> = mirror
            .names()
            .into_iter()
            .filter_map(|n| mirror.get(&n).map(unit_info_entry))
            .filter(|info| {
                if !patterns.is_empty() && !patterns.iter().any(|p| matches_glob(p, &info.0)) {
                    return false;
                }
                if !states.is_empty() && !states.iter().any(|s| s == &info.2) {
                    return false;
                }
                true
            })
            .collect();
        Ok(result)
    }

    #[zbus(out_args("units"))]
    async fn list_units_by_names(&self, names: Vec<String>) -> zbus::fdo::Result<Vec<UnitInfo>> {
        debug!("D-Bus ListUnitsByNames: names={:?}", names);
        let mut result = Vec::new();
        for name in names {
            let canonical = super::resolve_canonical(&self.ctx, &name).await;
            if let Some(unit) = super::unit_of(&self.ctx, &canonical) {
                result.push(unit_info_entry(&unit));
            }
        }
        Ok(result)
    }

    #[zbus(out_args("jobs"))]
    async fn list_jobs(&self) -> zbus::fdo::Result<Vec<JobInfoTuple>> {
        debug!("D-Bus ListJobs");
        let mirror = self.ctx.mirror.read();
        let result = mirror.running_jobs().iter().map(job_info_tuple).collect();
        Ok(result)
    }

    #[zbus(out_args("job"))]
    async fn get_job(&self, id: u32) -> Result<OwnedObjectPath, JobError> {
        debug!("D-Bus GetJob: id={id}");
        let request = GetJobRequest { job_id: id as u64 };
        let reply: GetJobResult = self
            .ctx
            .client
            .call("manager.get_job", &request)
            .await
            .map_err(JobError::transport)?;
        let job = reply.job.ok_or_else(|| JobError::no_such_job(id as u64))?;
        super::ensure_unit_object(&self.ctx, &job.unit_name).await;
        Ok(job_object_path(job.job_id))
    }

    #[zbus(out_args("jobs"))]
    async fn get_job_after(&self, id: u32) -> Result<Vec<JobInfoTuple>, JobError> {
        debug!("D-Bus GetJobAfter: id={id}");
        waiting_jobs(&self.ctx, id as u64, true).await
    }

    #[zbus(out_args("jobs"))]
    async fn get_job_before(&self, id: u32) -> Result<Vec<JobInfoTuple>, JobError> {
        debug!("D-Bus GetJobBefore: id={id}");
        waiting_jobs(&self.ctx, id as u64, false).await
    }

    async fn cancel_job(&self, id: u32) -> Result<(), JobError> {
        debug!("D-Bus CancelJob: id={id}");
        cancel_job(&self.ctx, id as u64).await
    }

    async fn clear_jobs(&self) -> zbus::fdo::Result<()> {
        debug!("D-Bus ClearJobs");
        let reply: SimpleManagerResult = self
            .ctx
            .client
            .call("manager.clear_jobs", &ClearJobsRequest {})
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    #[zbus(out_args("jobs"))]
    async fn enqueue_marked_jobs(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        debug!("D-Bus EnqueueMarkedJobs");
        let reply: EnqueueMarkedJobsResult = self
            .ctx
            .client
            .call("manager.enqueue_marked_jobs", &EnqueueMarkedJobsRequest {})
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if !reply.success {
            return Err(zbus::fdo::Error::Failed(reply.message));
        }
        let mut jobs = Vec::with_capacity(reply.results.len());
        for result in reply.results {
            if !result.success {
                return Err(zbus::fdo::Error::Failed(result.message));
            }
            super::ensure_unit_object(&self.ctx, &result.unit_name).await;
            jobs.push(job_object_path(result.job_id));
        }
        Ok(jobs)
    }

    #[zbus(out_args("unit_files"))]
    async fn list_unit_files(&self) -> zbus::fdo::Result<Vec<UnitFileInfo>> {
        debug!("D-Bus ListUnitFiles");
        let mirror = self.ctx.mirror.read();
        let result: Vec<UnitFileInfo> = mirror
            .names()
            .iter()
            .filter_map(|n| mirror.get(n))
            .map(|unit| {
                (
                    format!(
                        "{}/{}",
                        sysa::paths::instance().systemd_lib_unit_dir,
                        unit.name()
                    ),
                    unit.unit_file_state().to_string(),
                )
            })
            .collect();
        Ok(result)
    }

    #[zbus(out_args("unit_files"))]
    async fn list_unit_files_by_patterns(
        &self,
        states: Vec<String>,
        patterns: Vec<String>,
    ) -> zbus::fdo::Result<Vec<UnitFileInfo>> {
        debug!(
            "D-Bus ListUnitFilesByPatterns: states={:?} patterns={:?}",
            states, patterns
        );
        let mirror = self.ctx.mirror.read();
        let result: Vec<UnitFileInfo> = mirror
            .names()
            .iter()
            .filter_map(|n| mirror.get(n))
            .filter(|unit| {
                if !states.is_empty() && !states.iter().any(|s| s == unit.unit_file_state()) {
                    return false;
                }
                if !patterns.is_empty() && !patterns.iter().any(|p| matches_glob(p, unit.name())) {
                    return false;
                }
                true
            })
            .map(|unit| {
                (
                    format!(
                        "{}/{}",
                        sysa::paths::instance().systemd_lib_unit_dir,
                        unit.name()
                    ),
                    unit.unit_file_state().to_string(),
                )
            })
            .collect();
        Ok(result)
    }

    #[zbus(out_args("state"))]
    async fn get_unit_file_state(&self, file: &str) -> zbus::fdo::Result<String> {
        debug!("D-Bus GetUnitFileState: file={}", file);
        let base = std::path::Path::new(file)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(file);
        let mirror = self.ctx.mirror.read();
        if let Some(unit) = mirror.get(base) {
            return Ok(unit.unit_file_state().to_string());
        }
        // Not in the mirror — decide the state from the filesystem layout
        // alone.  This is where masked units (skipped by the Finder), aliases
        // (no unit object of their own) and generator output are answered.
        if let Some(state) =
            crate::file_state::detect(base, &sysa::paths::instance().unit_search_paths)
        {
            return Ok(state.to_string());
        }
        Err(zbus::fdo::Error::Failed(sysa::l10n::fmt(
            sysa::l10n::t_("Unit file {base} not found."),
            &[("base", &base.to_string())],
        )))
    }

    #[zbus(out_args("processes"))]
    async fn get_unit_processes(
        &self,
        name: &str,
    ) -> zbus::fdo::Result<Vec<(String, u32, String)>> {
        debug!("D-Bus GetUnitProcesses: unit={}", name);
        let mirror = self.ctx.mirror.read();
        let Some(unit) = mirror.get(name) else {
            return Ok(Vec::new());
        };
        let Some(metrics) = unit.metrics() else {
            return Ok(Vec::new());
        };
        let cgroup_path = metrics.control_group.trim_end_matches('/');
        Ok(metrics
            .processes
            .iter()
            .map(|p| {
                let full = if p.subpath.is_empty() {
                    cgroup_path.to_string()
                } else {
                    format!("{}/{}", cgroup_path, p.subpath)
                };
                (full, p.pid, p.name.clone())
            })
            .collect())
    }

    // ------------------------------------------------------------------
    // Subscription management
    // ------------------------------------------------------------------

    async fn subscribe(&self) -> zbus::fdo::Result<()> {
        debug!("D-Bus Subscribe (no-op)");
        Ok(())
    }

    async fn unsubscribe(&self) -> zbus::fdo::Result<()> {
        debug!("D-Bus Unsubscribe (no-op)");
        Ok(())
    }

    // ------------------------------------------------------------------
    // Unit-file installation (enable/disable/mask/...)
    // ------------------------------------------------------------------

    #[zbus(out_args("carries_install_info", "changes"))]
    async fn enable_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<(bool, Vec<(String, String, String)>)> {
        debug!(
            "D-Bus EnableUnitFiles: files={:?} runtime={} force={}",
            files, runtime, force
        );
        let outcome = self.install_op(Verb::Enable, files, runtime, force).await?;
        Ok((
            outcome.carries_install_info.unwrap_or(true),
            outcome.changes,
        ))
    }

    #[zbus(out_args("carries_install_info", "changes"))]
    async fn enable_unit_files_with_flags(
        &self,
        files: Vec<String>,
        flags: u64,
    ) -> zbus::fdo::Result<(bool, Vec<(String, String, String)>)> {
        let (runtime, force) = parse_install_flags(flags, true)?;
        debug!(
            "D-Bus EnableUnitFilesWithFlags: files={:?} flags={}",
            files, flags
        );
        let outcome = self.install_op(Verb::Enable, files, runtime, force).await?;
        Ok((
            outcome.carries_install_info.unwrap_or(true),
            outcome.changes,
        ))
    }

    #[zbus(out_args("changes"))]
    async fn disable_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!(
            "D-Bus DisableUnitFiles: files={:?} runtime={}",
            files, runtime
        );
        let outcome = self
            .install_op(
                Verb::Disable {
                    install_info: false,
                },
                files,
                runtime,
                false,
            )
            .await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("changes"))]
    async fn disable_unit_files_with_flags(
        &self,
        files: Vec<String>,
        flags: u64,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        let (runtime, _) = parse_install_flags(flags, false)?;
        debug!(
            "D-Bus DisableUnitFilesWithFlags: files={:?} flags={}",
            files, flags
        );
        let outcome = self
            .install_op(
                Verb::Disable {
                    install_info: false,
                },
                files,
                runtime,
                false,
            )
            .await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("carries_install_info", "changes"))]
    async fn disable_unit_files_with_flags_and_install_info(
        &self,
        files: Vec<String>,
        flags: u64,
    ) -> zbus::fdo::Result<(bool, Vec<(String, String, String)>)> {
        let (runtime, _) = parse_install_flags(flags, false)?;
        debug!(
            "D-Bus DisableUnitFilesWithFlagsAndInstallInfo: files={:?} flags={}",
            files, flags
        );
        let outcome = self
            .install_op(Verb::Disable { install_info: true }, files, runtime, false)
            .await?;
        Ok((
            outcome.carries_install_info.unwrap_or(true),
            outcome.changes,
        ))
    }

    #[zbus(out_args("carries_install_info", "changes"))]
    async fn reenable_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<(bool, Vec<(String, String, String)>)> {
        debug!(
            "D-Bus ReenableUnitFiles: files={:?} runtime={} force={}",
            files, runtime, force
        );
        let outcome = self
            .install_op(Verb::Reenable, files, runtime, force)
            .await?;
        Ok((
            outcome.carries_install_info.unwrap_or(true),
            outcome.changes,
        ))
    }

    #[zbus(out_args("changes"))]
    async fn link_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!(
            "D-Bus LinkUnitFiles: files={:?} runtime={} force={}",
            files, runtime, force
        );
        let outcome = self.install_op(Verb::Link, files, runtime, force).await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("changes"))]
    async fn mask_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!(
            "D-Bus MaskUnitFiles: files={:?} runtime={} force={}",
            files, runtime, force
        );
        let outcome = self.install_op(Verb::Mask, files, runtime, force).await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("changes"))]
    async fn unmask_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!(
            "D-Bus UnmaskUnitFiles: files={:?} runtime={}",
            files, runtime
        );
        let outcome = self.install_op(Verb::Unmask, files, runtime, false).await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("changes"))]
    async fn revert_unit_files(
        &self,
        files: Vec<String>,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!("D-Bus RevertUnitFiles: files={:?}", files);
        let outcome = self.install_op(Verb::Revert, files, false, false).await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("carries_install_info", "changes"))]
    async fn preset_unit_files(
        &self,
        files: Vec<String>,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<(bool, Vec<(String, String, String)>)> {
        debug!(
            "D-Bus PresetUnitFiles: files={:?} runtime={} force={}",
            files, runtime, force
        );
        let outcome = self
            .install_op(Verb::Preset(None), files, runtime, force)
            .await?;
        Ok((
            outcome.carries_install_info.unwrap_or(true),
            outcome.changes,
        ))
    }

    #[zbus(out_args("carries_install_info", "changes"))]
    async fn preset_unit_files_with_mode(
        &self,
        files: Vec<String>,
        mode: String,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<(bool, Vec<(String, String, String)>)> {
        debug!(
            "D-Bus PresetUnitFilesWithMode: files={:?} mode={} runtime={} force={}",
            files, mode, runtime, force
        );
        let outcome = self
            .install_op(Verb::Preset(Some(mode)), files, runtime, force)
            .await?;
        Ok((
            outcome.carries_install_info.unwrap_or(true),
            outcome.changes,
        ))
    }

    #[zbus(out_args("changes"))]
    async fn preset_all_unit_files(
        &self,
        mode: String,
        runtime: bool,
        force: bool,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!(
            "D-Bus PresetAllUnitFiles: mode={} runtime={} force={}",
            mode, runtime, force
        );
        let outcome = self
            .install_op(Verb::PresetAll(mode), Vec::new(), runtime, force)
            .await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("changes"))]
    async fn set_default_target(
        &self,
        name: String,
        force: bool,
    ) -> zbus::fdo::Result<Vec<(String, String, String)>> {
        debug!("D-Bus SetDefaultTarget: name={} force={}", name, force);
        let outcome = self
            .install_op(Verb::SetDefault, vec![name], false, force)
            .await?;
        Ok(outcome.changes)
    }

    #[zbus(out_args("name"))]
    async fn get_default_target(&self) -> zbus::fdo::Result<String> {
        debug!("D-Bus GetDefaultTarget");
        let outcome = self
            .install_op(Verb::GetDefault, Vec::new(), false, false)
            .await?;
        Ok(outcome
            .default_target
            .unwrap_or_else(|| "default.target".to_string()))
    }

    // ------------------------------------------------------------------
    // Reload / daemon management
    // ------------------------------------------------------------------

    async fn reload(&self) -> zbus::fdo::Result<()> {
        info!("D-Bus Reload: rescan via System A's control plane");
        self.emit_reloading(true).await;
        let reply: SimpleManagerResult = self
            .ctx
            .client
            .call("manager.reload", &sysa::proto::ManagerReloadRequest {})
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        self.emit_reloading(false).await;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    async fn reset_failed_unit(&self, name: &str) -> zbus::fdo::Result<()> {
        debug!("D-Bus ResetFailedUnit: name={}", name);
        let req = ResetFailedUnitRequest {
            name: name.to_string(),
        };
        let reply: SimpleManagerResult = self
            .ctx
            .client
            .call("manager.reset_failed_unit", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    async fn reset_failed(&self) -> zbus::fdo::Result<()> {
        debug!("D-Bus ResetFailed");
        let reply: SimpleManagerResult = self
            .ctx
            .client
            .call("manager.reset_failed", &ResetFailedRequest::default())
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    // ------------------------------------------------------------------
    // Scope / reference methods
    // ------------------------------------------------------------------

    async fn abandon_scope(&self, name: &str) -> zbus::fdo::Result<()> {
        debug!("D-Bus AbandonScope: name={}", name);
        let req = sysa::proto::AbandonScopeRequest {
            name: name.to_string(),
        };
        let reply: SimpleManagerResult = self
            .ctx
            .client
            .call("manager.abandon_scope", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    pub(crate) async fn ref_unit(&self, name: &str) -> zbus::fdo::Result<()> {
        debug!("D-Bus RefUnit: name={}", name);
        let req = RefUnitRequest {
            name: name.to_string(),
        };
        let reply: RefUnitResult = self
            .ctx
            .client
            .call("manager.ref_unit", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    pub(crate) async fn unref_unit(&self, name: &str) -> zbus::fdo::Result<()> {
        debug!("D-Bus UnrefUnit: name={}", name);
        let req = RefUnitRequest {
            name: name.to_string(),
        };
        let reply: RefUnitResult = self
            .ctx
            .client
            .call("manager.unref_unit", &req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if reply.success {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(reply.message))
        }
    }

    #[zbus(name = "GetUnitByInvocationID")]
    #[zbus(out_args("unit"))]
    async fn get_unit_by_invocation_id(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        invocation_id: Vec<u8>,
    ) -> Result<OwnedObjectPath, UnitLookupError> {
        debug!(
            "D-Bus GetUnitByInvocationID: {} byte(s)",
            invocation_id.len()
        );
        let Some(hex) = invocation_id_hex(&invocation_id) else {
            return Err(UnitLookupError::invalid_args(
                sysa::l10n::t_("Invalid invocation ID.").to_string(),
            ));
        };
        // An all-zero ID asks for the unit the caller belongs to.
        if invocation_id.iter().all(|byte| *byte == 0) {
            let pid = self.caller_pid_if_zero(0, header).await?;
            let name = self.unit_name_for_pid(pid).map_err(|_| {
                UnitLookupError::NoSuchUnit(sysa::l10n::fmt(
                    sysa::l10n::t_("Client {pid} not member of any unit."),
                    &[("pid", &pid.to_string())],
                ))
            })?;
            return Ok(unit_object_path(&name));
        }
        if self.ctx.mirror.read().find_by_invocation(&hex).is_none() {
            return Err(UnitLookupError::NoUnitForInvocationID(sysa::l10n::fmt(
                sysa::l10n::t_("No unit with the specified invocation ID {id} known."),
                &[("id", &hex)],
            )));
        }
        // systemd answers with the invocation ID path, not the unit's own path.
        Ok(unit_object_path(&hex))
    }

    // ------------------------------------------------------------------
    // Manager properties (mirror reads + constants like System A served)
    // ------------------------------------------------------------------

    #[zbus(property)]
    fn version(&self) -> &str {
        "255"
    }

    #[zbus(property)]
    fn features(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn virtualization(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn architecture(&self) -> &str {
        std::env::consts::ARCH
    }

    #[zbus(property)]
    fn tainted(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn firmware_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn loader_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn kernel_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn init_r_d_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn userspace_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn security_start_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn security_finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn generators_start_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn generators_finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn units_load_start_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn units_load_finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn log_level(&self) -> String {
        sysa::logging::log_level()
    }

    #[zbus(property)]
    fn set_log_level(&self, level: String) -> zbus::fdo::Result<()> {
        super::log_control::apply_log_level(&level, true)
    }

    #[zbus(property)]
    fn log_target(&self) -> String {
        super::log_control::log_target()
    }

    #[zbus(property)]
    fn set_log_target(&self, target: String) -> zbus::fdo::Result<()> {
        super::log_control::apply_log_target(&target)
    }

    #[zbus(property)]
    fn n_names(&self) -> u32 {
        self.ctx.mirror.read().len() as u32
    }

    #[zbus(property)]
    fn n_failed_units(&self) -> u32 {
        self.ctx.mirror.read().failed_count()
    }

    #[zbus(property)]
    fn n_jobs(&self) -> u32 {
        self.ctx.mirror.read().running_jobs().len() as u32
    }

    #[zbus(property)]
    fn n_installed_jobs(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn n_failed_jobs(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn progress(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn environment(&self) -> Vec<String> {
        std::env::vars()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect()
    }

    #[zbus(property)]
    fn confirm_spawn(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn show_status(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn unit_path(&self) -> Vec<String> {
        sysa::paths::instance()
            .unit_search_paths
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[zbus(property)]
    fn default_standard_output(&self) -> &str {
        "journal"
    }

    #[zbus(property)]
    fn default_standard_error(&self) -> &str {
        "journal"
    }

    #[zbus(property)]
    fn runtime_watchdog_u_sec(&self) -> u64 {
        RUNTIME_WATCHDOG_USEC.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn set_runtime_watchdog_u_sec(&self, usec: u64) {
        RUNTIME_WATCHDOG_USEC.store(usec, Ordering::Relaxed);
    }

    #[zbus(property)]
    fn reboot_watchdog_u_sec(&self) -> u64 {
        REBOOT_WATCHDOG_USEC.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn set_reboot_watchdog_u_sec(&self, usec: u64) {
        REBOOT_WATCHDOG_USEC.store(usec, Ordering::Relaxed);
    }

    #[zbus(property)]
    fn k_exec_watchdog_u_sec(&self) -> u64 {
        KEXEC_WATCHDOG_USEC.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn set_k_exec_watchdog_u_sec(&self, usec: u64) {
        KEXEC_WATCHDOG_USEC.store(usec, Ordering::Relaxed);
    }

    #[zbus(property)]
    fn service_watchdogs(&self) -> bool {
        SERVICE_WATCHDOGS.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn set_service_watchdogs(&self, enabled: bool) {
        SERVICE_WATCHDOGS.store(enabled, Ordering::Relaxed);
    }

    #[zbus(property)]
    fn control_group(&self) -> &str {
        "/"
    }

    #[zbus(property)]
    fn system_state(&self) -> &str {
        "running"
    }

    #[zbus(property)]
    fn exit_code(&self) -> u8 {
        0
    }

    #[zbus(property)]
    fn default_timer_accuracy_u_sec(&self) -> u64 {
        60_000_000
    }

    #[zbus(property)]
    fn default_timeout_start_u_sec(&self) -> u64 {
        90_000_000
    }

    #[zbus(property)]
    fn default_timeout_stop_u_sec(&self) -> u64 {
        90_000_000
    }

    #[zbus(property)]
    fn default_timeout_abort_u_sec(&self) -> u64 {
        90_000_000
    }

    #[zbus(property)]
    fn default_restart_u_sec(&self) -> u64 {
        100_000
    }

    #[zbus(property)]
    fn default_start_limit_interval_u_sec(&self) -> u64 {
        10_000_000
    }

    #[zbus(property)]
    fn default_start_limit_burst(&self) -> u32 {
        5
    }

    #[zbus(property)]
    fn default_c_p_u_accounting(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn default_block_i_o_accounting(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn default_memory_accounting(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn default_tasks_accounting(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn default_limit_c_p_u(&self) -> u64 {
        u64::MAX
    }

    #[zbus(property)]
    fn default_tasks_max(&self) -> u64 {
        u64::MAX
    }

    #[zbus(property)]
    fn timer_slack_n_sec(&self) -> u64 {
        50_000
    }

    #[zbus(property)]
    fn shutdown_finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn previous_shutdown_start_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn previous_shutdown_finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn previous_shutdown_late_start_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn previous_shutdown_late_finish_timestamp(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn k_execs_count(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn reload_count(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn event_loop_rate_limit_interval_u_sec(&self) -> u64 {
        1_000_000
    }

    #[zbus(property)]
    fn event_loop_rate_limit_burst(&self) -> u32 {
        50_000
    }

    #[zbus(property)]
    fn c_p_u_set_partition(&self) -> &str {
        "member"
    }

    #[zbus(property)]
    fn o_o_m_rules(&self) -> Vec<String> {
        Vec::new()
    }
}

// --------------------------------------------------------------------------
// Helpers
// --------------------------------------------------------------------------

fn matches_glob(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let nm: Vec<char> = name.chars().collect();
    glob_match(&pat, &nm)
}

fn glob_match(pattern: &[char], name: &[char]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(&'*'), _) => {
            for i in 0..=name.len() {
                if glob_match(&pattern[1..], &name[i..]) {
                    return true;
                }
            }
            false
        }
        (Some(&'?'), Some(_)) => glob_match(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) if p == n => glob_match(&pattern[1..], &name[1..]),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_unit_path_matches_systema_encoding() {
        assert_eq!(encode_unit_path("nginx.service"), "nginx_2eservice");
        assert_eq!(encode_unit_path("-.slice"), "_2d_2eslice");
        assert_eq!(encode_unit_path("dev-sda1.mount"), "dev_2dsda1_2emount");
        assert_eq!(encode_unit_path("plain"), "plain");
        // `_` is escaped like any other non-alphanumeric character, matching
        // `sd_bus_path_encode` (systemctl computes this path client-side).
        assert_eq!(
            encode_unit_path("proc-sys-fs-binfmt_misc.automount"),
            "proc_2dsys_2dfs_2dbinfmt_5fmisc_2eautomount"
        );
    }

    #[test]
    fn decode_unit_path_inverts_the_encoding() {
        for name in [
            "nginx.service",
            "-.slice",
            "dev-sda1.mount",
            "plain",
            "proc-sys-fs-binfmt_misc.automount",
            "modprobe@ntfs.service",
            "vncserver@:1.service",
        ] {
            assert_eq!(
                decode_unit_path(&encode_unit_path(name)).as_deref(),
                Some(name)
            );
        }
        // Invalid escapes and non-UTF-8 byte sequences are rejected.
        assert_eq!(decode_unit_path("bad_2"), None);
        assert_eq!(decode_unit_path("bad_zz"), None);
        assert_eq!(decode_unit_path("bad_ff"), None);
    }

    #[test]
    fn job_info_uses_systemd_tuple_and_paths() {
        let job = JobInfo {
            job_id: 42,
            unit_name: "nginx.service".to_string(),
            job_type: "start".to_string(),
            status: "running".to_string(),
        };
        let info = job_info_tuple(&job);
        assert_eq!(info.0, 42);
        assert_eq!(info.1, "nginx.service");
        assert_eq!(info.2, "start");
        assert_eq!(info.3, "running");
        assert_eq!(info.4.as_str(), "/org/freedesktop/systemd1/job/42");
        assert_eq!(
            info.5.as_str(),
            "/org/freedesktop/systemd1/unit/nginx_2eservice"
        );
    }

    #[test]
    fn missing_job_uses_the_systemd_error_name() {
        let error = JobError::no_such_job(7);
        assert_eq!(
            zbus::DBusError::name(&error).as_str(),
            "org.freedesktop.systemd1.NoSuchJob"
        );
        assert!(zbus::DBusError::description(&error)
            .unwrap()
            .contains("Job 7 does not exist"));
    }

    #[test]
    fn unit_lookup_errors_use_the_systemd_error_names() {
        for (error, expected) in [
            (
                UnitLookupError::NoUnitForPID(String::new()),
                "org.freedesktop.systemd1.NoUnitForPID",
            ),
            (
                UnitLookupError::NoUnitForInvocationID(String::new()),
                "org.freedesktop.systemd1.NoUnitForInvocationID",
            ),
            (
                UnitLookupError::NoSuchUnit(String::new()),
                "org.freedesktop.systemd1.NoSuchUnit",
            ),
            (
                UnitLookupError::NoSuchProcess(String::new()),
                "org.freedesktop.systemd1.NoSuchProcess",
            ),
        ] {
            assert_eq!(zbus::DBusError::name(&error).as_str(), expected);
        }
    }

    #[test]
    fn invocation_ids_convert_between_ay_and_hex() {
        let hex = "0123456789abcdef0123456789abcdef";
        let bytes = invocation_id_bytes(hex);
        assert_eq!(bytes.len(), 16);
        assert_eq!(invocation_id_hex(&bytes).as_deref(), Some(hex));
        assert_eq!(invocation_id_hex(&bytes[..15]), None);
        assert_eq!(invocation_id_hex(&[]), None);
        assert_eq!(invocation_id_bytes(""), vec![0; 16]);
        assert_eq!(invocation_id_bytes("not-hex"), vec![0; 16]);
    }

    #[test]
    fn parse_job_type_accepts_all_systemd_types() {
        assert_eq!(parse_job_type("start").unwrap(), ("start", false));
        assert_eq!(parse_job_type("stop").unwrap(), ("stop", false));
        assert_eq!(parse_job_type("restart").unwrap(), ("restart", false));
        assert_eq!(parse_job_type("reload").unwrap(), ("reload", false));
        assert_eq!(
            parse_job_type("try-restart").unwrap(),
            ("try-restart", false)
        );
        assert_eq!(parse_job_type("try-reload").unwrap(), ("try-reload", false));
        assert_eq!(
            parse_job_type("reload-or-start").unwrap(),
            ("reload-or-start", false)
        );
        assert_eq!(
            parse_job_type("verify-active").unwrap(),
            ("verify-active", false)
        );
        assert_eq!(parse_job_type("nop").unwrap(), ("nop", false));
        assert_eq!(
            parse_job_type("reload-or-restart").unwrap(),
            ("restart", true)
        );
        assert_eq!(
            parse_job_type("reload-or-try-restart").unwrap(),
            ("try-restart", true)
        );
        assert!(parse_job_type("bogus").is_err());
    }

    #[test]
    fn parse_job_mode_accepts_all_systemd_modes() {
        for mode in [
            "fail",
            "lenient",
            "replace",
            "replace-irreversibly",
            "isolate",
            "flush",
            "ignore-dependencies",
            "ignore-requirements",
            "triggering",
            "restart-dependencies",
            "queue",
        ] {
            assert!(parse_job_mode(mode).is_ok(), "mode {mode} accepted");
        }
        assert!(parse_job_mode("bogus").is_err());
    }

    #[test]
    fn glob_matching() {
        assert!(matches_glob("sshd.service", "sshd.service"));
        assert!(matches_glob("ssh*.service", "sshd.service"));
        assert!(matches_glob("s?hd.service", "sshd.service"));
        assert!(!matches_glob("s?hd.service", "sshd2.service"));
        assert!(!matches_glob("*.socket", "sshd.service"));
        assert!(matches_glob("*", "anything"));
    }

    #[test]
    fn unit_info_from_view_defaults() {
        use sysa::ir::{UnitIR, UnitType};
        use sysa::proto::UnitStatus;
        let unit = UnitData::from_parts(
            UnitIR {
                id: "foo.service".to_string(),
                unit_type: Some(UnitType::Service),
                description: Some("Foo".to_string()),
                ..Default::default()
            },
            UnitStatus {
                unit_name: "foo.service".to_string(),
                load_state: "loaded".to_string(),
                active_state: "active".to_string(),
                sub_state: "running".to_string(),
                running_job_id: 42,
                ..Default::default()
            },
        );
        let info = unit_info_entry(&unit);
        assert_eq!(info.0, "foo.service");
        assert_eq!(info.1, "Foo");
        assert_eq!(info.2, "loaded");
        assert_eq!(info.3, "active");
        assert_eq!(info.4, "running");
        assert_eq!(info.7, 42);
        assert_eq!(info.9.as_str(), "/org/freedesktop/systemd1/job/42");
    }

    #[test]
    fn properties_to_bag_flattens_string_arrays() {
        use zbus::Variant as Value;
        let s = |v: &str| OwnedValue::try_from(Value::new(v)).unwrap();
        let arr = OwnedValue::try_from(Value::new(vec!["a", "b", "c"])).unwrap();
        let props = vec![
            ("After".to_string(), arr),
            ("Description".to_string(), s("Hi")),
            ("DefaultDependencies".to_string(), OwnedValue::from(true)),
        ];
        let bag = properties_to_bag(&props).expect("bag");
        assert_eq!(bag.properties.len(), 5);
        assert!(bag
            .properties
            .iter()
            .any(|p| p.key == "After" && p.value.as_ref().is_some()));
        assert!(bag.properties.iter().any(|p| p.key == "Description"
            && matches!(
                p.value.as_ref().unwrap().value,
                Some(sysa::proto::manager_value::Value::S(_))
            )));
        assert!(bag
            .properties
            .iter()
            .any(|p| p.key == "DefaultDependencies"));
    }

    /// `TimersMonotonic` (`a(st)`) and `Paths` / `TimersCalendar` (`a(ss)`)
    /// carry trigger directives as container properties.  They must be
    /// flattened into the per-directive keys the control plane reads, or a
    /// transient timer/path reaches System A with an empty configuration and
    /// its worker reports the unit failed (`lastoreAutoCheck.timer`).
    #[test]
    fn properties_to_bag_flattens_container_trigger_properties() {
        use zbus::Variant as Value;

        let monotonic_struct = zbus::wire::StructureBuilder::new()
            .add_field("OnBootSec")
            .add_field(90_000_000u64)
            .build()
            .expect("(st) structure");
        let st_sig: zbus::Signature = "(st)".parse().expect("(st) signature");
        let mut monotonic = zbus::Array::new(&st_sig);
        monotonic
            .append(Value::Structure(monotonic_struct))
            .expect("(st) element");
        let monotonic = OwnedValue::try_from(Value::Array(monotonic)).unwrap();

        let paths_struct = zbus::wire::StructureBuilder::new()
            .add_field("PathModified")
            .add_field("/var/lib/lastore/status.json")
            .build()
            .expect("(ss) structure");
        let ss_sig: zbus::Signature = "(ss)".parse().expect("(ss) signature");
        let mut paths = zbus::Array::new(&ss_sig);
        paths
            .append(Value::Structure(paths_struct))
            .expect("(ss) element");
        let paths = OwnedValue::try_from(Value::Array(paths)).unwrap();

        let bag = properties_to_bag(&[
            ("TimersMonotonic".to_string(), monotonic),
            ("Paths".to_string(), paths),
        ])
        .expect("bag");

        assert!(bag.properties.iter().any(|p| p.key == "OnBootSec"
            && matches!(
                p.value.as_ref().and_then(|v| v.value.as_ref()),
                Some(sysa::proto::manager_value::Value::U(90_000_000))
            )));
        assert!(bag.properties.iter().any(|p| p.key == "PathModified"
            && matches!(
                p.value.as_ref().and_then(|v| v.value.as_ref()),
                Some(sysa::proto::manager_value::Value::S(path)) if path == "/var/lib/lastore/status.json"
            )));
    }

    /// Open a pidfd naming `pid`.  Needs Linux 5.3+.
    #[cfg(target_os = "linux")]
    fn pidfd_for(pid: u32) -> std::os::fd::OwnedFd {
        use std::os::fd::FromRawFd;
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        assert!(
            raw >= 0,
            "pidfd_open({pid}): {}",
            std::io::Error::last_os_error()
        );
        unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as std::os::fd::RawFd) }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pid_from_pidfd_reads_the_pid_it_names() {
        let fd = pidfd_for(std::process::id());
        assert_eq!(
            pid_from_pidfd(fd.as_raw_fd()).expect("fdinfo readable"),
            Some(std::process::id())
        );
    }

    #[test]
    fn pid_from_pidfd_rejects_ordinary_descriptors() {
        // An ordinary descriptor's fdinfo carries no `Pid:` line at all, and
        // that absence is the only thing separating a pidfd from the rest.
        let file = std::fs::File::open("/proc/self").expect("open /proc/self");
        assert_eq!(
            pid_from_pidfd(file.as_raw_fd()).expect("fdinfo readable"),
            None
        );
    }

    /// `PIDFDs=` (ah) is how logind names a session scope's processes.  The
    /// control protocol carries no file descriptors, so the bridge has to
    /// resolve each one to the PID it names before the request goes over IPC.
    #[cfg(target_os = "linux")]
    #[test]
    fn properties_to_bag_resolves_pidfds_into_pids() {
        let own = pidfd_for(std::process::id());
        let h_sig: zbus::Signature = "h".parse().expect("h signature");
        let mut arr = zbus::Array::new(&h_sig);
        arr.append(zbus::Variant::Fd(zbus::Fd::Owned(own)))
            .expect("h element inside ah array");
        let pidfd_list = OwnedValue::try_from(zbus::Variant::Array(arr)).expect("owned array");

        let bag = properties_to_bag(&[("PIDFDs".to_string(), pidfd_list)]).expect("bag");
        let resolved: Vec<_> = bag
            .properties
            .iter()
            .filter(|p| p.key == "PIDFDs")
            .collect();

        assert_eq!(resolved.len(), 1);
        assert!(matches!(
            resolved[0].value.as_ref().and_then(|v| v.value.as_ref()),
            Some(sysa::proto::manager_value::Value::U(pid)) if *pid == std::process::id() as u64
        ));
    }

    /// A descriptor that is not a pidfd must be dropped, not turned into a
    /// plausible-looking PID.
    #[test]
    fn properties_to_bag_drops_non_pidfd_handles() {
        let file = std::fs::File::open("/proc/self").expect("open /proc/self");
        let h_sig: zbus::Signature = "h".parse().expect("h signature");
        let mut arr = zbus::Array::new(&h_sig);
        arr.append(zbus::Variant::Fd(zbus::Fd::Owned(file.into())))
            .expect("h element inside ah array");
        let value = OwnedValue::try_from(zbus::Variant::Array(arr)).expect("owned array");

        let bag = properties_to_bag(&[("PIDFDs".to_string(), value)]).expect("bag");
        assert!(bag.properties.iter().all(|p| p.key != "PIDFDs"));
    }
}
