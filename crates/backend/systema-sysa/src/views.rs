//! Control-plane unit views and job projections.
//!
//! Builds [`UnitView`] protobuf messages (`UnitIR` + `UnitStatus`) from a read
//! lock on [`AllocatorState`], giving the System Wrapper bridge flavors and
//! `sactl` everything they need to serve the
//! `org.freedesktop.systemd1.Unit` (and per-type) interfaces without reaching
//! into the allocator.  View building is pure and lock-confined: it takes no
//! locks beyond the single read lock the call site already holds.

use std::collections::{HashMap, HashSet};

use sysa::ir::UnitIR;
use sysa::proto::{JobEvent, JobInfo, ListJobsResult, UnitQuery, UnitStatus, UnitView};

use crate::state::{AllocatorState, Job, JobKind, JobResultKind, JobStatus};
use sysa::unit::projection;
use sysa::unit::types::UnitKind;

/// Build a full view of one unit.
///
/// When the unit is unknown, a minimal view with `status.load_state =
/// "not-found"` is returned; the IR carries the canonical id and
/// `unit_file_state = "not-found"` so callers can represent the unit as
/// `not-found` + `inactive`, matching systemd.
pub fn unit_view(state: &AllocatorState, name: &str) -> UnitView {
    let canonical = state.resolve_unit_name(name);
    let Some(unit) = state.units.get(&canonical) else {
        let ir = UnitIR {
            id: canonical.clone(),
            unit_file_state: Some("not-found".to_string()),
            ..Default::default()
        };
        let status = UnitStatus {
            unit_name: canonical,
            load_state: "not-found".to_string(),
            active_state: "inactive".to_string(),
            ..Default::default()
        };
        return UnitView {
            ir_json: serde_json::to_vec(&ir).unwrap_or_default(),
            status: Some(status),
        };
    };

    let ir = projection::unit_file_to_ir(unit);
    let mut status = UnitStatus {
        unit_name: canonical.clone(),
        load_state: "loaded".to_string(),
        active_state: "inactive".to_string(),
        transient: unit.transient,
        ..Default::default()
    };

    if let Some(cached) = state.unit_states.get(&canonical) {
        status.active_state = cached.active_state.clone();
        status.sub_state = cached.sub_state.clone();
        status.main_pid = cached.main_pid;
        status.invocation_id = cached.invocation_id.clone();
        status.active_enter_timestamp = cached.active_enter_timestamp;
        status.inactive_enter_timestamp = cached.inactive_enter_timestamp;
        status.extensions = cached.extensions.clone();
        status.pids = cached.pids.clone();
        status.controller = cached.controller.clone();
        if unit.kind == UnitKind::Timer {
            status.timer_next_elapse = cached
                .extensions
                .get("next_elapse")
                .and_then(|value| value.parse::<u64>().ok())
                .map(|secs| secs.saturating_mul(1_000_000))
                .unwrap_or(0);
            status.timer_last_trigger = cached
                .extensions
                .get("last_elapse")
                .and_then(|value| value.parse::<u64>().ok())
                .map(|secs| secs.saturating_mul(1_000_000))
                .unwrap_or(0);
        }
    }

    status.metrics = state.cgroup_metrics.get(&canonical).cloned();

    for (job_id, job) in &state.jobs {
        if job.unit_name == canonical && job.status == JobStatus::Running {
            status.running_job_id = *job_id;
            break;
        }
    }

    let mut refs = state.get_refs(&canonical);
    refs.sort();
    status.refs = refs;
    status.markers = state
        .unit_markers
        .get(&canonical)
        .map(sorted)
        .unwrap_or_default();

    UnitView {
        ir_json: serde_json::to_vec(&ir).unwrap_or_default(),
        status: Some(status),
    }
}

/// Sort a set into a deterministic vector (protobuf messages must be
/// stable to make bridge mirrors converge).
fn sorted(set: &HashSet<String>) -> Vec<String> {
    let mut values: Vec<String> = set.iter().cloned().collect();
    values.sort();
    values
}

/// Build the `manager.list_views` reply payload.
pub fn list_views(state: &AllocatorState) -> Vec<UnitView> {
    let mut units: Vec<String> = state.units.keys().cloned().collect();
    units.sort();
    units
        .into_iter()
        .map(|name| unit_view(state, &name))
        .collect()
}

/// Build the `manager.query_units` reply payload.
///
/// The filter fields are ANDed; the values inside one field are ORed.  With
/// `is_regex`, every value is an unanchored Rust regex matched with its own
/// case rules; otherwise the values are matched as case-insensitive plain
/// text.  `name` is matched against the canonical unit name.  An invalid
/// regex is returned as an error so the control handler can answer with
/// `manager.error`.
pub fn query_units(state: &AllocatorState, query: &UnitQuery) -> Result<Vec<UnitView>, QueryError> {
    let types = FieldFilter::new("types", &query.types, query.is_regex)?;
    let load_states = FieldFilter::new("load_states", &query.load_states, query.is_regex)?;
    let active_states = FieldFilter::new("active_states", &query.active_states, query.is_regex)?;
    let sub_states = FieldFilter::new("sub_states", &query.sub_states, query.is_regex)?;
    let name = FieldFilter::name(&query.name, query.is_regex)?;

    let mut units: Vec<UnitView> = state
        .units
        .iter()
        .filter(|(unit_name, unit)| {
            types.matches(unit.kind.worker_type())
                && (!query.enabled_only || unit.enabled)
                && name.matches(unit_name.as_str())
        })
        .map(|(unit_name, _)| unit_view(state, unit_name))
        .filter(|view| {
            let Some(unit) = projection::UnitData::from_view(view) else {
                return false;
            };
            load_states.matches(unit.load_state())
                && active_states.matches(unit.active_state())
                && sub_states.matches(unit.sub_state())
        })
        .collect();
    units.sort_by(|a, b| {
        let left = projection::UnitData::from_view(a)
            .map(|unit| unit.name().to_string())
            .unwrap_or_default();
        let right = projection::UnitData::from_view(b)
            .map(|unit| unit.name().to_string())
            .unwrap_or_default();
        left.cmp(&right)
    });
    Ok(units)
}

/// How one [`UnitQuery`] field's values are interpreted.
enum FieldFilter {
    Any,
    Plain(Vec<String>),
    Regex(Vec<regex::Regex>),
}

impl FieldFilter {
    fn new(field: &'static str, values: &[String], is_regex: bool) -> Result<Self, QueryError> {
        if values.is_empty() {
            return Ok(Self::Any);
        }
        if is_regex {
            let regexes = values
                .iter()
                .map(|value| compile(field, value))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Self::Regex(regexes))
        } else {
            Ok(Self::Plain(values.to_vec()))
        }
    }

    /// The single `name` field: empty means no restriction.
    fn name(value: &str, is_regex: bool) -> Result<Self, QueryError> {
        if value.is_empty() {
            Ok(Self::Any)
        } else if is_regex {
            Ok(Self::Regex(vec![compile("name", value)?]))
        } else {
            Ok(Self::Plain(vec![value.to_string()]))
        }
    }

    fn matches(&self, value: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Plain(candidates) => candidates
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(value)),
            Self::Regex(regexes) => regexes.iter().any(|regex| regex.is_match(value)),
        }
    }
}

fn compile(field: &'static str, pattern: &str) -> Result<regex::Regex, QueryError> {
    regex::Regex::new(pattern).map_err(|error| QueryError {
        field,
        pattern: pattern.to_string(),
        error,
    })
}

/// A regex that failed to compile, with the query field and pattern that
/// produced it.
#[derive(Debug)]
pub struct QueryError {
    field: &'static str,
    pattern: String,
    error: regex::Error,
}

impl QueryError {
    /// The pattern that failed to compile.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.field, self.error)
    }
}

impl std::error::Error for QueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

fn job_info(job: &Job) -> JobInfo {
    JobInfo {
        job_id: job.id,
        unit_name: job.unit_name.clone(),
        job_type: job.kind.as_str().to_string(),
        status: "running".to_string(),
    }
}

/// Build the `manager.list_jobs` reply payload (running jobs only, like
/// systemd's `ListJobs`).
pub fn list_jobs(state: &AllocatorState) -> Vec<JobInfo> {
    let mut jobs: Vec<JobInfo> = state
        .jobs
        .values()
        .filter(|job| job.status == JobStatus::Running)
        .map(job_info)
        .collect();
    jobs.sort_by_key(|j| j.job_id);
    jobs
}

/// One running job by id.
pub fn get_job(state: &AllocatorState, job_id: u64) -> Option<JobInfo> {
    state
        .jobs
        .get(&job_id)
        .filter(|job| job.status == JobStatus::Running)
        .map(job_info)
}

/// Pick the running job of one unit deterministically when the table ever
/// holds more than one (systemd keeps a single `Unit.job`).
fn running_job_for<'a>(state: &'a AllocatorState, unit_name: &str) -> Option<&'a Job> {
    state
        .jobs
        .values()
        .filter(|job| job.unit_name == unit_name && job.status == JobStatus::Running)
        .min_by_key(|job| job.id)
}

/// Units this unit must be started after, including inverse `Before=` edges.
fn units_after(state: &AllocatorState, unit_name: &str) -> HashSet<String> {
    let mut units = state
        .units
        .get(unit_name)
        .map(|unit| unit.unit.after.clone())
        .unwrap_or_default();
    for (other, unit) in &state.units {
        if unit.unit.before.contains(unit_name) {
            units.insert(other.clone());
        }
    }
    units.remove(unit_name);
    units
}

/// Units this unit must be started before, including inverse `After=` edges.
fn units_before(state: &AllocatorState, unit_name: &str) -> HashSet<String> {
    let mut units = state
        .units
        .get(unit_name)
        .map(|unit| unit.unit.before.clone())
        .unwrap_or_default();
    for (other, unit) in &state.units {
        if unit.unit.after.contains(unit_name) {
            units.insert(other.clone());
        }
    }
    units.remove(unit_name);
    units
}

/// systemd `job_compare()` for the job kinds System A stores.
fn compare_jobs(a: &Job, b: &Job, assume_after: bool) -> i32 {
    if a.kind == JobKind::Nop || b.kind == JobKind::Nop {
        return 0;
    }
    if a.ignore_order || b.ignore_order {
        return 0;
    }
    if assume_after {
        return -compare_jobs(b, a, false);
    }
    if matches!(b.kind, JobKind::Stop | JobKind::Restart) {
        1
    } else {
        -1
    }
}

fn ordered_jobs(
    state: &AllocatorState,
    job: &Job,
    candidates: impl IntoIterator<Item = String>,
    assume_after: bool,
) -> Vec<JobInfo> {
    let mut selected: HashMap<u64, &Job> = HashMap::new();
    for unit_name in candidates {
        let Some(other) = running_job_for(state, &unit_name) else {
            continue;
        };
        if compare_jobs(job, other, assume_after) <= 0 {
            continue;
        }
        selected.insert(other.id, other);
    }
    let mut jobs: Vec<JobInfo> = selected.values().map(|job| job_info(job)).collect();
    jobs.sort_by_key(|job| job.job_id);
    jobs
}

/// Jobs that must finish before `job_id` may start (systemd `GetJobBefore`).
pub fn jobs_before(state: &AllocatorState, job_id: u64) -> Option<Vec<JobInfo>> {
    let job = state
        .jobs
        .get(&job_id)
        .filter(|job| job.status == JobStatus::Running)?;
    if job.ignore_order {
        return Some(Vec::new());
    }
    let mut before = ordered_jobs(state, job, units_after(state, &job.unit_name), true);
    before.extend(ordered_jobs(
        state,
        job,
        units_before(state, &job.unit_name),
        false,
    ));
    before.sort_by_key(|job| job.job_id);
    before.dedup_by_key(|job| job.job_id);
    Some(before)
}

/// Jobs waiting for `job_id` to finish (systemd `GetJobAfter`).
pub fn jobs_after(state: &AllocatorState, job_id: u64) -> Option<Vec<JobInfo>> {
    let job = state
        .jobs
        .get(&job_id)
        .filter(|job| job.status == JobStatus::Running)?;
    if job.ignore_order {
        return Some(Vec::new());
    }
    let mut after = Vec::new();
    for unit_name in units_before(state, &job.unit_name) {
        let Some(other) = running_job_for(state, &unit_name) else {
            continue;
        };
        if other.ignore_order || compare_jobs(job, other, false) >= 0 {
            continue;
        }
        after.push(job_info(other));
    }
    for unit_name in units_after(state, &job.unit_name) {
        let Some(other) = running_job_for(state, &unit_name) else {
            continue;
        };
        if other.ignore_order || compare_jobs(job, other, true) >= 0 {
            continue;
        }
        after.push(job_info(other));
    }
    after.sort_by_key(|job| job.job_id);
    after.dedup_by_key(|job| job.job_id);
    Some(after)
}

/// Build the `job.completed` event payload.  `result` is one of
/// `JobResultKind::as_str()` values ("done", "failed", "cancelled", ...).
pub fn job_completion_event(job_id: u64, unit_name: &str, result: &JobResultKind) -> JobEvent {
    JobEvent {
        job_id,
        unit_name: unit_name.to_string(),
        result: result.as_str().to_string(),
        job_type: String::new(),
    }
}

/// Convenience: build a `ListJobsResult` under a read lock.
pub fn list_jobs_result(state: &AllocatorState) -> ListJobsResult {
    ListJobsResult {
        success: true,
        message: String::new(),
        jobs: list_jobs(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::CachedUnitState;
    use std::collections::{HashMap, HashSet};
    use sysa::unit::projection::UnitData;
    use sysa::unit::types::{
        ExecCommand, RestartPolicy, ServiceSection, ServiceType, UnitFile, UnitKind,
    };

    fn service_unit() -> UnitFile {
        let mut unit = UnitFile::new("sshd.service");
        unit.kind = UnitKind::Service;
        unit.unit.description = "OpenBSD Secure Shell server".to_string();
        unit.unit.documentation = vec!["man:sshd(8)".to_string()];
        unit.unit.requires.insert("sshd-keygen.service".to_string());
        unit.unit.wants.insert("syslog.service".to_string());
        unit.unit.after.insert("network.target".to_string());
        unit.install.wanted_by = HashSet::from(["sshd.socket".to_string()]);
        unit.service = Some(ServiceSection {
            service_type: ServiceType::Notify,
            exec_reload: vec![ExecCommand {
                raw: "/bin/kill -HUP $MAINPID".to_string(),
                program: "/bin/kill".to_string(),
                args: vec!["-HUP".to_string(), "$MAINPID".to_string()],
                ignore_failure: false,
                privileged: false,
                no_env_lookup: false,
                no_kill_on_stop: false,
                no_new_privileges: false,
            }],
            restart: RestartPolicy::Always,
            restart_sec: 100,
            notify_access: "main".to_string(),
            bus_name: "org.openssh.sshd".to_string(),
            rc: sysa::unit::types::ResourceControl {
                cpu_quota: "50%".to_string(),
                memory_max: "1G".to_string(),
                tasks_max: 512,
                ..Default::default()
            },
            ..Default::default()
        });
        unit
    }

    fn cached_state() -> CachedUnitState {
        CachedUnitState {
            active_state: "active".to_string(),
            sub_state: "running".to_string(),
            main_pid: 12345,
            recent_start_failed: false,
            invocation_id: "0123456789abcdef0123456789abcdef".to_string(),
            active_enter_timestamp: 1_700_000_000_000_000,
            inactive_enter_timestamp: 0,
            extensions: HashMap::from([("last_exit_code".to_string(), "0".to_string())]),
            pids: Vec::new(),
            controller: String::new(),
        }
    }

    fn data(view: &UnitView) -> UnitData {
        UnitData::from_view(view).expect("view decodes")
    }

    #[test]
    fn service_view_maps_config_runtime_and_deps() {
        let mut state = AllocatorState::new();
        let unit = service_unit();
        state.units.insert(unit.name.clone(), unit);
        state
            .unit_states
            .insert("sshd.service".to_string(), cached_state());

        let view = unit_view(&state, "sshd.service");
        let unit = data(&view);

        assert_eq!(unit.name(), "sshd.service");
        assert_eq!(unit.kind(), "service");
        assert_eq!(unit.load_state(), "loaded");
        assert_eq!(unit.description(), "OpenBSD Secure Shell server");
        assert_eq!(unit.documentation(), &["man:sshd(8)".to_string()]);
        assert_eq!(unit.requires(), vec!["sshd-keygen.service".to_string()]);
        assert_eq!(unit.wants(), vec!["syslog.service".to_string()]);
        assert_eq!(unit.after(), vec!["network.target".to_string()]);
        assert_eq!(unit.wanted_by(), vec!["sshd.socket".to_string()]);

        // Service projection.
        assert_eq!(unit.service_type(), "notify");
        assert_eq!(unit.restart(), "always");
        assert_eq!(unit.restart_sec(), 100);
        assert_eq!(unit.notify_access(), "main");
        assert_eq!(unit.bus_name(), "org.openssh.sshd");
        assert_eq!(unit.exec_reload_line(), "/bin/kill -HUP $MAINPID");

        // Runtime projection from CachedUnitState.
        assert_eq!(unit.active_state(), "active");
        assert_eq!(unit.sub_state(), "running");
        assert_eq!(unit.main_pid(), 12345);
        assert_eq!(unit.invocation_id(), "0123456789abcdef0123456789abcdef");
        assert_eq!(unit.active_enter_timestamp(), 1_700_000_000_000_000);
        assert_eq!(
            unit.extensions().get("last_exit_code").map(String::as_str),
            Some("0")
        );

        // Resource projection.
        let resource = unit.resource_control().expect("resource block present");
        assert_eq!(resource.cpu_quota, "50%");
        assert_eq!(resource.memory_max, "1G");
        assert_eq!(resource.tasks_max, 512);
    }

    #[test]
    fn query_units_filters_types_names_states_and_enablement() {
        let mut state = AllocatorState::new();
        let mut sshd = service_unit();
        sshd.enabled = true;
        state.units.insert(sshd.name.clone(), sshd);
        state
            .unit_states
            .insert("sshd.service".to_string(), cached_state());

        let mut cups = UnitFile::new("cups.service");
        cups.kind = UnitKind::Service;
        cups.enabled = false;
        state.units.insert(cups.name.clone(), cups);

        let mut target = UnitFile::new("basic.target");
        target.kind = UnitKind::Target;
        target.enabled = true;
        state.units.insert(target.name.clone(), target);

        let names = |query: &UnitQuery| {
            query_units(&state, query)
                .unwrap()
                .into_iter()
                .map(|view| data(&view).name().to_string())
                .collect::<Vec<_>>()
        };

        // Regex mode: every string field is a regex.
        let typed = UnitQuery {
            types: vec!["serv.*".to_string()],
            name: "^ssh".to_string(),
            is_regex: true,
            enabled_only: true,
            ..Default::default()
        };
        assert_eq!(names(&typed), vec!["sshd.service"]);

        // Plain-text mode: case-insensitive exact values, never patterns.
        let plain = UnitQuery {
            types: vec!["SERVICE".to_string()],
            name: "SSHD.SERVICE".to_string(),
            enabled_only: true,
            ..Default::default()
        };
        assert_eq!(names(&plain), vec!["sshd.service"]);
        let literal = UnitQuery {
            name: "^ssh".to_string(),
            ..Default::default()
        };
        assert!(names(&literal).is_empty());

        // `is_regex` also governs the repeated state fields.
        let active = UnitQuery {
            types: vec!["service".to_string()],
            active_states: vec!["^active$".to_string()],
            is_regex: true,
            ..Default::default()
        };
        assert_eq!(names(&active), vec!["sshd.service"]);
        let active_plain = UnitQuery {
            types: vec!["service".to_string()],
            active_states: vec!["ACTIVE".to_string()],
            ..Default::default()
        };
        assert_eq!(names(&active_plain), vec!["sshd.service"]);

        let invalid = UnitQuery {
            name: "[".to_string(),
            is_regex: true,
            ..Default::default()
        };
        assert!(query_units(&state, &invalid).is_err());

        let invalid_type = UnitQuery {
            types: vec!["[".to_string()],
            is_regex: true,
            ..Default::default()
        };
        assert!(query_units(&state, &invalid_type).is_err());
    }

    #[test]
    fn snapshot_deps_are_sorted_for_mirror_convergence() {
        let mut state = AllocatorState::new();
        let mut unit = service_unit();
        // Deliberately insert in reverse order.
        unit.unit.after = HashSet::from([
            "z.target".to_string(),
            "a.target".to_string(),
            "m.target".to_string(),
        ]);
        state.units.insert(unit.name.clone(), unit);

        let view = unit_view(&state, "sshd.service");
        let unit = data(&view);
        assert_eq!(unit.after(), vec!["a.target", "m.target", "z.target"]);
    }

    #[test]
    fn mount_view_maps_mount_section() {
        use sysa::unit::types::MountSection;

        let mut state = AllocatorState::new();
        let mut unit = UnitFile::new("boot.mount");
        unit.kind = UnitKind::Mount;
        unit.mount = Some(MountSection {
            what: "/dev/sda1".to_string(),
            where_: "/boot".to_string(),
            type_: "ext4".to_string(),
            options: "rw,relatime".to_string(),
            timeout_sec: 90,
            ..Default::default()
        });
        state.units.insert(unit.name.clone(), unit);

        let view = unit_view(&state, "boot.mount");
        let unit = data(&view);
        assert_eq!(unit.kind(), "mount");
        assert_eq!(unit.load_state(), "loaded");
        assert_eq!(unit.mount_where(), "/boot");
        assert_eq!(unit.mount_what(), "/dev/sda1");
        assert_eq!(unit.mount_options(), "rw,relatime");
        assert_eq!(unit.mount_timeout_sec(), 90);
    }

    #[test]
    fn automount_and_device_views_map_their_sections() {
        use sysa::unit::types::{AutomountSection, DeviceSection};

        let mut state = AllocatorState::new();
        let mut automount = UnitFile::new("data.automount");
        automount.kind = UnitKind::Automount;
        automount.automount = Some(AutomountSection {
            where_: "/data".to_string(),
            extra_options: "allow_other".to_string(),
            timeout_idle_sec: 120,
            directory_mode: "0o750".to_string(),
        });
        state.units.insert(automount.name.clone(), automount);

        let view = unit_view(&state, "data.automount");
        let unit = data(&view);
        assert_eq!(unit.kind(), "automount");
        assert_eq!(unit.automount_where(), "/data");
        assert_eq!(unit.automount_extra_options(), "allow_other");
        assert_eq!(unit.automount_directory_mode(), 0o750);
        assert_eq!(unit.automount_timeout_idle_sec(), 120);

        let mut device = UnitFile::new("dev-sda.device");
        device.kind = UnitKind::Device;
        device.device = Some(DeviceSection {
            sysfs_path: "/sys/devices/pci0000:00/block/sda".to_string(),
            ..Default::default()
        });
        state.units.insert(device.name.clone(), device);

        let view = unit_view(&state, "dev-sda.device");
        let unit = data(&view);
        assert_eq!(unit.kind(), "device");
        assert_eq!(
            unit.device_sysfs_path(),
            "/sys/devices/pci0000:00/block/sda"
        );
    }

    #[test]
    fn scope_view_maps_scope_section() {
        use sysa::unit::types::ScopeSection;

        let mut state = AllocatorState::new();
        let mut unit = UnitFile::new("session-1.scope");
        unit.kind = UnitKind::Scope;
        unit.scope = Some(ScopeSection {
            timeout_stop_sec: 30,
            runtime_max_sec: 3600,
            ..Default::default()
        });
        state.units.insert(unit.name.clone(), unit);

        let view = unit_view(&state, "session-1.scope");
        let unit = data(&view);
        assert_eq!(unit.kind(), "scope");
        assert_eq!(unit.scope_timeout_stop_sec(), 30);
        assert_eq!(unit.scope_runtime_max_sec(), 3600);
    }

    #[test]
    fn unknown_unit_returns_not_found_inactive() {
        let state = AllocatorState::new();
        let view = unit_view(&state, "missing.service");
        let unit = data(&view);
        assert_eq!(unit.name(), "missing.service");
        assert_eq!(unit.load_state(), "not-found");
        assert_eq!(unit.active_state(), "inactive");
        assert_eq!(unit.unit_file_state(), "not-found");
    }

    #[test]
    fn view_resolves_alias_to_canonical_name() {
        let mut state = AllocatorState::new();
        let mut unit = service_unit();
        unit.install.alias = vec!["ssh.service".to_string()];
        state.units.insert(unit.name.clone(), unit);
        state.rebuild_alias_map();

        let view = unit_view(&state, "ssh.service");
        assert_eq!(data(&view).name(), "sshd.service");
    }

    #[test]
    fn job_order_follows_unit_dependencies_and_job_types() {
        let mut state = AllocatorState::new();
        let mut a = UnitFile::new("a.service");
        a.kind = UnitKind::Service;
        a.unit.after.insert("b.service".to_string());
        let mut b = UnitFile::new("b.service");
        b.kind = UnitKind::Service;
        state.units.insert(a.name.clone(), a);
        state.units.insert(b.name.clone(), b);
        for (id, unit) in [(1, "a.service"), (2, "b.service")] {
            state.jobs.insert(
                id,
                crate::state::Job {
                    id,
                    task_id: 0,
                    unit_name: unit.to_string(),
                    kind: crate::state::JobKind::Start,
                    status: crate::state::JobStatus::Running,
                    ignore_order: false,
                    timeout_abort: None,
                },
            );
        }

        assert_eq!(
            jobs_before(&state, 1).unwrap(),
            vec![JobInfo {
                job_id: 2,
                unit_name: "b.service".to_string(),
                job_type: "start".to_string(),
                status: "running".to_string(),
            }]
        );
        assert_eq!(jobs_after(&state, 2).unwrap()[0].job_id, 1);
        assert!(jobs_after(&state, 1).unwrap().is_empty());
    }

    #[test]
    fn view_projects_sorted_unit_markers() {
        let mut state = AllocatorState::new();
        let unit = service_unit();
        state.units.insert(unit.name.clone(), unit);
        state.unit_markers.insert(
            "sshd.service".to_string(),
            HashSet::from(["needs-start".to_string(), "needs-reload".to_string()]),
        );

        let view = unit_view(&state, "sshd.service");
        assert_eq!(
            data(&view).markers(),
            &["needs-reload".to_string(), "needs-start".to_string()]
        );
    }

    #[test]
    fn view_reports_running_job_id() {
        let mut state = AllocatorState::new();
        let unit = service_unit();
        state.units.insert(unit.name.clone(), unit);
        state.jobs.insert(
            7,
            crate::state::Job {
                id: 7,
                task_id: 0,
                unit_name: "sshd.service".to_string(),
                kind: crate::state::JobKind::Start,
                status: crate::state::JobStatus::Running,
                ignore_order: false,
                timeout_abort: None,
            },
        );

        let view = unit_view(&state, "sshd.service");
        assert_eq!(data(&view).running_job_id(), 7);
    }

    #[test]
    fn unit_file_state_reflects_transient_enablement_and_install_info() {
        let mut state = AllocatorState::new();

        // Transient overrides everything.
        let mut transient = service_unit();
        transient.transient = true;
        transient.enabled = true;
        state.units.insert(transient.name.clone(), transient);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "transient"
        );

        // Enabled = the Finder reported an enablement link.
        state.units.clear();
        let mut enabled = service_unit();
        enabled.enabled = true;
        state.units.insert(enabled.name.clone(), enabled);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "enabled"
        );

        // Disabled = installable (`[Install]` info present) but not enabled.
        state.units.clear();
        let installable = service_unit();
        state.units.insert(installable.name.clone(), installable);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "disabled"
        );

        // Static = nothing `systemctl enable` could act on.
        state.units.clear();
        let mut statik = service_unit();
        statik.install.wanted_by.clear();
        statik.install.required_by.clear();
        statik.install.alias.clear();
        state.units.insert(statik.name.clone(), statik);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "static"
        );

        // Indirect = `[Install]` only carries `Also=`.
        state.units.clear();
        let mut indirect = service_unit();
        indirect.install.wanted_by.clear();
        indirect.install.required_by.clear();
        indirect.install.alias.clear();
        indirect.install.also.insert("other.service".to_string());
        state.units.insert(indirect.name.clone(), indirect);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "indirect"
        );
    }

    #[test]
    fn unit_file_state_prefers_the_finders_verdict() {
        let mut state = AllocatorState::new();
        let mut unit = service_unit();
        unit.file_state = Some("enabled-runtime".to_string());
        state.units.insert(unit.name.clone(), unit);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "enabled-runtime"
        );

        let mut unit = service_unit();
        unit.file_state = Some("linked".to_string());
        unit.enabled = true;
        state.units.insert(unit.name.clone(), unit);
        assert_eq!(
            data(&unit_view(&state, "sshd.service")).unit_file_state(),
            "linked"
        );
    }

    #[test]
    fn timer_and_socket_views_project_schedule_and_listen_addresses() {
        use sysa::unit::types::{SocketSection, TimerSection};

        let mut state = AllocatorState::new();
        let mut timer = UnitFile::new("backup.timer");
        timer.kind = UnitKind::Timer;
        timer.timer = Some(TimerSection {
            unit: "backup.service".to_string(),
            on_calendar: vec!["*-*-* 02:00:00".to_string()],
            ..Default::default()
        });
        state.units.insert(timer.name.clone(), timer);
        state.unit_states.insert(
            "backup.timer".to_string(),
            CachedUnitState {
                active_state: "active".to_string(),
                sub_state: "waiting".to_string(),
                extensions: HashMap::from([
                    ("next_elapse".to_string(), "1700000000".to_string()),
                    ("last_elapse".to_string(), "1699990000".to_string()),
                    ("target_unit".to_string(), "backup.service".to_string()),
                ]),
                ..Default::default()
            },
        );

        let view = unit_view(&state, "backup.timer");
        let unit = data(&view);
        assert_eq!(unit.activates(), "backup.service");
        assert_eq!(unit.timer_next_elapse(), 1_700_000_000_000_000);
        assert_eq!(unit.timer_last_trigger(), 1_699_990_000_000_000);

        let mut socket = UnitFile::new("myapp.socket");
        socket.kind = UnitKind::Socket;
        socket.socket = Some(SocketSection {
            listen_stream: vec!["/run/myapp.sock".to_string()],
            listen_datagram: vec!["127.0.0.1:9999".to_string()],
            ..Default::default()
        });
        state.units.insert(socket.name.clone(), socket);

        let view = unit_view(&state, "myapp.socket");
        let unit = data(&view);
        assert_eq!(unit.activates(), "myapp.service");
        assert_eq!(
            unit.socket_listen(),
            vec![
                ("Stream".to_string(), "/run/myapp.sock".to_string()),
                ("Datagram".to_string(), "127.0.0.1:9999".to_string()),
            ]
        );
    }
}
