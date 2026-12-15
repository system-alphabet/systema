//! C wrapper around the control-port (`manager.*`) client.
//!
//! One handle owns one established control session.  Requests block the
//! calling thread on the library runtime; events are pulled with
//! [`sysa_control_client_next_event`] instead of callbacks, so no C function
//! pointer is ever invoked from a library thread.

use std::ffi::{c_char, CString};
use std::sync::Arc;
use std::time::Duration;

use prost::Message;
use systema_shared::manager::{ControlClient, ControlEventKind, ControlEventStream};
use systema_shared::proto::{
    CancelJobRequest, ClearJobsRequest, EnqueueJobRequest, EnqueueMarkedJobsRequest, GetJobRequest,
    GetUnitByInvocationRequest, GetUnitByPidRequest, JobOrderRequest, ListJobsRequest,
    ListViewsRequest, LoadUnitRequest, QueryUnitsRequest, SetUnitMarkersRequest, UnitQuery,
    UnitViewRequest,
};
use tokio::sync::Mutex;

fn read_string_array(
    items: *const *const c_char,
    count: usize,
    what: &str,
) -> Result<Vec<String>, SysaStatus> {
    if count == 0 {
        return Ok(Vec::new());
    }
    if items.is_null() {
        return Err(crate::error::fail(
            SysaStatus::InvalidArgument,
            format!("{what} is null"),
        ));
    }
    let mut values = Vec::with_capacity(count);
    for index in 0..count {
        let entry = unsafe { *items.add(index) };
        values.push(unsafe { crate::ffi::require_str(entry, what) }?.to_string());
    }
    Ok(values)
}

use crate::status::SysaStatus;

/// A zero timeout waits for an event indefinitely, bounded only by this
/// (effectively infinite) outer budget.
const INDEFINITE_WAIT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The control events System A pushes to a bridge session.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SysaControlEventKind {
    /// Full `UnitView`; the unit's configuration or active state changed.
    UnitChanged = 0,
    /// Full `UnitView`; a unit was loaded into memory.
    UnitNew = 1,
    /// `UnitRemovedEvent`; a unit was unloaded / removed from memory.
    UnitRemoved = 2,
    /// Raw `UnitCgroupMetrics`.
    UnitMetrics = 3,
    /// `JobEvent`; a job was newly enqueued.
    JobNew = 4,
    /// `JobEvent`; a job reached a terminal state (`result` is set).
    JobCompleted = 5,
}

impl SysaControlEventKind {
    fn from_kind(kind: ControlEventKind) -> Self {
        match kind {
            ControlEventKind::UnitChanged => SysaControlEventKind::UnitChanged,
            ControlEventKind::UnitNew => SysaControlEventKind::UnitNew,
            ControlEventKind::UnitRemoved => SysaControlEventKind::UnitRemoved,
            ControlEventKind::UnitMetrics => SysaControlEventKind::UnitMetrics,
            ControlEventKind::JobNew => SysaControlEventKind::JobNew,
            ControlEventKind::JobCompleted => SysaControlEventKind::JobCompleted,
        }
    }
}

/// Opaque, library-owned control-port client.
pub struct SysaControlClient {
    client: Arc<ControlClient>,
    events: Arc<Mutex<ControlEventStream>>,
    flavor: CString,
}

/// Filters for [`sysa_control_client_query_units`].
///
/// Every populated field is ANDed; the values inside one array are ORed.
/// Empty arrays and a null or empty `name` impose no restriction.  Every
/// string is plain text, or an unanchored Rust regex when `is_regex` is
/// nonzero.  All pointers are borrowed for the duration of the call.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SysaUnitQuery {
    pub name: *const c_char,
    pub types: *const *const c_char,
    pub type_count: usize,
    pub load_states: *const *const c_char,
    pub load_state_count: usize,
    pub active_states: *const *const c_char,
    pub active_state_count: usize,
    pub sub_states: *const *const c_char,
    pub sub_state_count: usize,
    pub enabled_only: u8,
    /// Nonzero: every string above is a Rust regex.
    pub is_regex: u8,
}

/// What one `next_event` call observed.
enum NextEvent {
    Event(systema_shared::manager::ControlEvent),
    Closed,
    TimedOut,
}

/// Run one pre-encoded request on the library runtime.
fn raw_call(
    handle: &SysaControlClient,
    method: &str,
    payload: Vec<u8>,
) -> Result<Vec<u8>, SysaStatus> {
    let client = Arc::clone(&handle.client);
    let method = method.to_string();
    crate::runtime::block_on(
        async move { client.call_raw(&method, &payload).await },
        crate::runtime::DEFAULT_WAIT,
    )
}

/// Copy a reply payload into the caller's output pair.
fn write_reply(
    out: *mut *mut u8,
    out_len: *mut usize,
    reply: Result<Vec<u8>, SysaStatus>,
) -> SysaStatus {
    match reply {
        Ok(data) => crate::ffi::check(crate::ffi::write_out_bytes(out, out_len, data)),
        Err(status) => status,
    }
}

/// Connect to `socket_path`, perform the version + `manager.hello` handshake,
/// and return a control client.
///
/// `worker_id` may be null; a non-null value identifies a supervised bridge so
/// the session handler can broadcast `WORKER_READY`.
#[no_mangle]
pub extern "C" fn sysa_control_client_new(
    socket_path: *const c_char,
    flavor: *const c_char,
    worker_id: *const c_char,
    out: *mut *mut SysaControlClient,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if out.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "out is null");
        }
        let path = match unsafe { crate::ffi::require_str(socket_path, "socket_path") } {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let flavor = match unsafe { crate::ffi::require_str(flavor, "flavor") } {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let worker_id = if worker_id.is_null() {
            None
        } else {
            match unsafe { crate::ffi::require_str(worker_id, "worker_id") } {
                Ok(value) => Some(value.to_string()),
                Err(status) => return status,
            }
        };

        let flavor_text = crate::ffi::sanitize(&flavor);
        let client = match crate::runtime::block_on(
            async move { ControlClient::connect(&path, &flavor, worker_id.as_deref()).await },
            crate::runtime::DEFAULT_WAIT,
        ) {
            Ok(client) => client,
            Err(status) => return status,
        };
        let events = client.events();
        let handle = SysaControlClient {
            client: Arc::new(client),
            events,
            flavor: flavor_text,
        };
        unsafe { *out = Box::into_raw(Box::new(handle)) };
        SysaStatus::Ok
    })
}

/// The bridge identity reported during the handshake.
///
/// The pointer is owned by `client` and stays valid until it is freed.
#[no_mangle]
pub extern "C" fn sysa_control_client_flavor(client: *const SysaControlClient) -> *const c_char {
    ffi_try!(std::ptr::null(), {
        if client.is_null() {
            crate::error::fail(SysaStatus::InvalidArgument, "client is null");
            return std::ptr::null();
        }
        unsafe { &*client }.flavor.as_ptr()
    })
}

/// Issue one `manager.*` request with a pre-encoded protobuf payload.
///
/// The reply payload (protobuf bytes) is written to `out` / `out_len` and
/// must be released with `sysa_bytes_free`.  A `manager.error` reply becomes a
/// failure status with its message in the thread-local error state.
#[no_mangle]
pub extern "C" fn sysa_control_client_call(
    client: *const SysaControlClient,
    method: *const c_char,
    request: *const u8,
    request_len: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let method = match unsafe { crate::ffi::require_str(method, "method") } {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let payload = match unsafe { crate::ffi::require_bytes(request, request_len, "request") } {
            Ok(value) => value.to_vec(),
            Err(status) => return status,
        };
        let handle = unsafe { &*client };
        write_reply(out, out_len, raw_call(handle, &method, payload))
    })
}

/// Shared body of `sysa_control_client_enqueue` and the fixed-action
/// convenience wrappers: parse the name array and issue `manager.enqueue`.
fn enqueue_names(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    job_type: &str,
    mode: &str,
    reload_if_possible: bool,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let names = match read_string_array(names, name_count, "names") {
            Ok(values) => values,
            Err(status) => return status,
        };
        let request = EnqueueJobRequest {
            names,
            job_type: job_type.to_string(),
            mode: mode.to_string(),
            reload_if_possible,
        };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.enqueue", request.encode_to_vec()),
        )
    })
}

/// Enqueue one transaction with all `names` as roots (protobuf
/// `EnqueueJobResult`).
///
/// `reload_if_possible` is a C boolean: zero is false, any other value true.
#[no_mangle]
pub extern "C" fn sysa_control_client_enqueue(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    job_type: *const c_char,
    mode: *const c_char,
    reload_if_possible: u8,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    let job_type = match unsafe { crate::ffi::require_str(job_type, "job_type") } {
        Ok(value) => value.to_string(),
        Err(status) => return status,
    };
    let mode = match unsafe { crate::ffi::require_str(mode, "mode") } {
        Ok(value) => value.to_string(),
        Err(status) => return status,
    };
    enqueue_names(
        client,
        names,
        name_count,
        &job_type,
        &mode,
        reload_if_possible != 0,
        out,
        out_len,
    )
}

/// Enqueue a `start` job for every name in `names` (job mode `replace`).
///
/// The reply is a protobuf `EnqueueJobResult`.
#[no_mangle]
pub extern "C" fn sysa_control_client_start(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    enqueue_names(
        client, names, name_count, "start", "replace", false, out, out_len,
    )
}

/// Enqueue a `stop` job for every name in `names` (job mode `replace`).
#[no_mangle]
pub extern "C" fn sysa_control_client_stop(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    enqueue_names(
        client, names, name_count, "stop", "replace", false, out, out_len,
    )
}

/// Enqueue a `restart` job for every name in `names` (job mode `replace`).
#[no_mangle]
pub extern "C" fn sysa_control_client_restart(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    enqueue_names(
        client, names, name_count, "restart", "replace", false, out, out_len,
    )
}

/// Enqueue a `reload` job for every name in `names` (job mode `replace`).
#[no_mangle]
pub extern "C" fn sysa_control_client_reload(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    enqueue_names(
        client, names, name_count, "reload", "replace", false, out, out_len,
    )
}

/// Enqueue a `try-restart` job for every name in `names` (job mode
/// `replace`); units that are not running collapse to a no-op.
#[no_mangle]
pub extern "C" fn sysa_control_client_try_restart(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    enqueue_names(
        client,
        names,
        name_count,
        "try-restart",
        "replace",
        false,
        out,
        out_len,
    )
}

/// Enqueue a `reload-or-restart` job for every name in `names` (job mode
/// `replace`): prefer a reload and fall back to a restart.
#[no_mangle]
pub extern "C" fn sysa_control_client_reload_or_restart(
    client: *const SysaControlClient,
    names: *const *const c_char,
    name_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    enqueue_names(
        client,
        names,
        name_count,
        "reload-or-restart",
        "replace",
        true,
        out,
        out_len,
    )
}

/// Fetch the full current unit set (protobuf `ListViewsResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_list_views(
    client: *const SysaControlClient,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(
                handle,
                "manager.list_views",
                ListViewsRequest::default().encode_to_vec(),
            ),
        )
    })
}

/// Query loaded units (protobuf `QueryUnitsResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_query_units(
    client: *const SysaControlClient,
    query: *const SysaUnitQuery,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        if query.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "query is null");
        }
        let query = unsafe { &*query };
        let name = if query.name.is_null() {
            String::new()
        } else {
            match unsafe { crate::ffi::require_str(query.name, "name") } {
                Ok(value) => value.to_string(),
                Err(status) => return status,
            }
        };
        let types = match read_string_array(query.types, query.type_count, "types") {
            Ok(values) => values,
            Err(status) => return status,
        };
        let load_states =
            match read_string_array(query.load_states, query.load_state_count, "load_states") {
                Ok(values) => values,
                Err(status) => return status,
            };
        let active_states = match read_string_array(
            query.active_states,
            query.active_state_count,
            "active_states",
        ) {
            Ok(values) => values,
            Err(status) => return status,
        };
        let sub_states =
            match read_string_array(query.sub_states, query.sub_state_count, "sub_states") {
                Ok(values) => values,
                Err(status) => return status,
            };
        let request = QueryUnitsRequest {
            query: Some(UnitQuery {
                types,
                load_states,
                active_states,
                sub_states,
                name,
                enabled_only: query.enabled_only != 0,
                is_regex: query.is_regex != 0,
            }),
        };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.query_units", request.encode_to_vec()),
        )
    })
}

/// Fetch one unit's view (protobuf `UnitViewResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_unit_view(
    client: *const SysaControlClient,
    name: *const c_char,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let name = match unsafe { crate::ffi::require_str(name, "name") } {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let request = UnitViewRequest { name };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.unit_view", request.encode_to_vec()),
        )
    })
}

/// Cancel one running job (protobuf `CancelJobResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_cancel_job(
    client: *const SysaControlClient,
    job_id: u64,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let request = CancelJobRequest { job_id };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.cancel_job", request.encode_to_vec()),
        )
    })
}

/// Fetch one running job (protobuf `GetJobResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_get_job(
    client: *const SysaControlClient,
    job_id: u64,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let request = GetJobRequest { job_id };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.get_job", request.encode_to_vec()),
        )
    })
}

/// Jobs that must finish before one job (protobuf `JobOrderResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_get_job_before(
    client: *const SysaControlClient,
    job_id: u64,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let request = JobOrderRequest { job_id };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.get_job_before", request.encode_to_vec()),
        )
    })
}

/// Jobs waiting for one job to finish (protobuf `JobOrderResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_get_job_after(
    client: *const SysaControlClient,
    job_id: u64,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let request = JobOrderRequest { job_id };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.get_job_after", request.encode_to_vec()),
        )
    })
}

/// Cancel every running job (protobuf `SimpleManagerResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_clear_jobs(
    client: *const SysaControlClient,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(
                handle,
                "manager.clear_jobs",
                ClearJobsRequest {}.encode_to_vec(),
            ),
        )
    })
}

/// Replace one unit's runtime markers (protobuf `SetUnitMarkersResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_set_unit_markers(
    client: *const SysaControlClient,
    name: *const c_char,
    markers: *const *const c_char,
    marker_count: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let name = match unsafe { crate::ffi::require_str(name, "name") } {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let markers = match read_string_array(markers, marker_count, "markers") {
            Ok(values) => values,
            Err(status) => return status,
        };
        let request = SetUnitMarkersRequest { name, markers };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.set_unit_markers", request.encode_to_vec()),
        )
    })
}

/// Enqueue the jobs requested by current unit markers (protobuf
/// `EnqueueMarkedJobsResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_enqueue_marked_jobs(
    client: *const SysaControlClient,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(
                handle,
                "manager.enqueue_marked_jobs",
                EnqueueMarkedJobsRequest {}.encode_to_vec(),
            ),
        )
    })
}

/// List the current running jobs (protobuf `ListJobsResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_list_jobs(
    client: *const SysaControlClient,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(
                handle,
                "manager.list_jobs",
                ListJobsRequest::default().encode_to_vec(),
            ),
        )
    })
}

/// Ask System A to load one unit (protobuf `LoadUnitResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_load_unit(
    client: *const SysaControlClient,
    name: *const c_char,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let name = match unsafe { crate::ffi::require_str(name, "name") } {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let request = LoadUnitRequest { name };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.load_unit", request.encode_to_vec()),
        )
    })
}

/// Resolve a PID to a canonical unit name (protobuf `GetUnitByPidResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_get_unit_by_pid(
    client: *const SysaControlClient,
    pid: u32,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let request = GetUnitByPidRequest { pid };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(handle, "manager.get_unit_by_pid", request.encode_to_vec()),
        )
    })
}

/// Resolve an invocation ID to a canonical unit name (protobuf
/// `GetUnitByPidResult`).
#[no_mangle]
pub extern "C" fn sysa_control_client_get_unit_by_invocation(
    client: *const SysaControlClient,
    invocation_id: *const c_char,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        let invocation_id = match unsafe { crate::ffi::require_str(invocation_id, "invocation_id") }
        {
            Ok(value) => value.to_string(),
            Err(status) => return status,
        };
        let request = GetUnitByInvocationRequest { invocation_id };
        let handle = unsafe { &*client };
        write_reply(
            out,
            out_len,
            raw_call(
                handle,
                "manager.get_unit_by_invocation",
                request.encode_to_vec(),
            ),
        )
    })
}

/// Wait for the next server-pushed event.
///
/// `timeout_ms` of zero waits indefinitely; a positive value bounds the wait
/// and yields [`SysaStatus::Timeout`] when no event arrives.  The payload is
/// protobuf bytes matching `kind` and must be released with
/// `sysa_bytes_free`.
#[no_mangle]
pub extern "C" fn sysa_control_client_next_event(
    client: *const SysaControlClient,
    timeout_ms: u64,
    out_kind: *mut SysaControlEventKind,
    out_payload: *mut *mut u8,
    out_len: *mut usize,
) -> SysaStatus {
    ffi_try!(SysaStatus::Internal, {
        if client.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "client is null");
        }
        if out_kind.is_null() {
            return crate::error::fail(SysaStatus::InvalidArgument, "out_kind is null");
        }
        let wait = if timeout_ms == 0 {
            INDEFINITE_WAIT
        } else {
            Duration::from_millis(timeout_ms)
        };
        let outer = wait.saturating_add(Duration::from_secs(5));
        let events = Arc::clone(&unsafe { &*client }.events);

        // The timeout covers both lock acquisition and the wait, and lives
        // inside the future, so an expired wait cancels `recv` instead of
        // leaving a task behind to swallow the next event.
        let outcome = match crate::runtime::block_on(
            async move {
                match tokio::time::timeout(wait, async {
                    let mut rx = events.lock().await;
                    rx.recv().await
                })
                .await
                {
                    Ok(Some(event)) => Ok(NextEvent::Event(event)),
                    Ok(None) => Ok(NextEvent::Closed),
                    Err(_) => Ok(NextEvent::TimedOut),
                }
            },
            outer,
        ) {
            Ok(outcome) => outcome,
            Err(status) => return status,
        };

        match outcome {
            NextEvent::Event(event) => {
                unsafe { *out_kind = SysaControlEventKind::from_kind(event.kind) };
                crate::ffi::check(crate::ffi::write_out_bytes(
                    out_payload,
                    out_len,
                    event.envelope.payload,
                ))
            }
            NextEvent::Closed => {
                crate::error::fail(SysaStatus::Disconnected, "the control event stream closed")
            }
            NextEvent::TimedOut => {
                crate::error::fail(SysaStatus::Timeout, "no control event arrived in time")
            }
        }
    })
}

/// Release a control client.
#[no_mangle]
pub extern "C" fn sysa_control_client_free(client: *mut SysaControlClient) {
    ffi_try!((), {
        if !client.is_null() {
            drop(unsafe { Box::from_raw(client) });
        }
    })
}
