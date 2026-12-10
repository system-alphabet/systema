//! Control-plane unit snapshots.
//!
//! Builds [`UnitSnapshot`] protobuf messages from a read lock on
//! [`AllocatorState`], giving the System Wrapper bridge flavors everything
//! they need to serve the `org.freedesktop.systemd1.Unit` (and per-type)
//! interfaces without reaching into the allocator.  Snapshot building is
//! pure and lock-confined: it takes no locks beyond the single read lock the
//! call site already holds.

use std::collections::{HashMap, HashSet};

use sysa::proto::{JobEvent, JobInfo, ListJobsResult, ResourceConfig, SocketListen, UnitSnapshot};

use crate::state::{AllocatorState, Job, JobKind, JobResultKind, JobStatus};
use crate::unit::types::ResourceControl;

/// Convert a parsed `ResourceControl` block into the protobuf projection.
fn rc_to_proto(rc: &ResourceControl) -> ResourceConfig {
    ResourceConfig {
        cpu_quota: rc.cpu_quota.clone(),
        cpu_quota_period: rc.cpu_quota_period.clone(),
        cpu_weight: rc.cpu_weight,
        startup_cpu_weight: rc.startup_cpu_weight,
        cpu_set_cpus: rc.cpu_set_cpus.clone(),
        cpu_set_memory_nodes: rc.cpu_set_memory_nodes.clone(),
        memory_min: rc.memory_min.clone(),
        memory_low: rc.memory_low.clone(),
        memory_high: rc.memory_high.clone(),
        memory_max: rc.memory_max.clone(),
        memory_swap_max: rc.memory_swap_max.clone(),
        io_weight: rc.io_weight,
        startup_io_weight: rc.startup_io_weight,
        io_device_weight: rc.io_device_weight.clone(),
        io_read_bandwidth_max: rc.io_read_bandwidth_max.clone(),
        io_write_bandwidth_max: rc.io_write_bandwidth_max.clone(),
        tasks_max: rc.tasks_max,
        allowed_cpus: rc.allowed_cpus.clone(),
        allowed_memory_nodes: rc.allowed_memory_nodes.clone(),
        delegate: rc.delegate,
        delegate_controllers: rc.delegate_controllers.clone(),
        delegate_subgroup: rc.delegate_subgroup.clone(),
    }
}

/// The resource-control block of a unit, regardless of unit kind.
fn unit_rc(unit: &crate::unit::types::UnitFile) -> Option<&ResourceControl> {
    unit.service
        .as_ref()
        .map(|s| &s.rc)
        .or_else(|| unit.slice.as_ref().map(|s| &s.rc))
        .or_else(|| unit.scope.as_ref().map(|s| &s.rc))
}

/// `[Service]` projection consumed by the bridge's Service object.
fn service_snapshot(unit: &crate::unit::types::UnitFile, snap: &mut UnitSnapshot) {
    let Some(s) = unit.service.as_ref() else {
        return;
    };
    snap.service_type = s.service_type.as_str().to_string();
    snap.restart = s.restart.as_str().to_string();
    snap.restart_sec = s.restart_sec as u64;
    snap.notify_access = s.notify_access.clone();
    snap.bus_name = s.bus_name.clone();
}

/// `[Scope]` projection consumed by the bridge's Scope object.
fn scope_snapshot(unit: &crate::unit::types::UnitFile, snap: &mut UnitSnapshot) {
    let Some(s) = unit.scope.as_ref() else { return };
    snap.scope_timeout_stop_sec = s.timeout_stop_sec as u64;
    snap.scope_runtime_max_sec = s.runtime_max_sec as u64;
}

/// `[Mount]` projection consumed by the bridge's Mount object.
fn mount_snapshot(unit: &crate::unit::types::UnitFile, snap: &mut UnitSnapshot) {
    let Some(m) = unit.mount.as_ref() else { return };
    snap.mount_where = m.where_.clone();
    snap.mount_what = m.what.clone();
    snap.mount_options = m.options.clone();
    snap.mount_timeout_sec = m.timeout_sec as u64;
}

/// Parse a `DirectoryMode=` value into the numeric mode systemd exposes on
/// D-Bus.  Accepts both `0755` and `0o755`; malformed values fall back to
/// systemd's default.
fn parse_mode(value: &str) -> u32 {
    let value = value.trim();
    let digits = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
        .unwrap_or(value);
    u32::from_str_radix(digits, 8)
        .or_else(|_| digits.parse())
        .unwrap_or(0o755)
}

/// `[Automount]` projection consumed by the bridge's Automount object.
fn automount_snapshot(unit: &crate::unit::types::UnitFile, snap: &mut UnitSnapshot) {
    let Some(a) = unit.automount.as_ref() else {
        return;
    };
    snap.automount_where = a.where_.clone();
    snap.automount_extra_options = a.extra_options.clone();
    snap.automount_directory_mode = parse_mode(&a.directory_mode);
    snap.automount_timeout_idle_sec = a.timeout_idle_sec as u64;
}

/// `[Device]` projection consumed by the bridge's Device object.
fn device_snapshot(unit: &crate::unit::types::UnitFile, snap: &mut UnitSnapshot) {
    let Some(d) = unit.device.as_ref() else {
        return;
    };
    snap.device_sysfs_path = d.sysfs_path.clone();
}

/// The unit a timer/socket activates by default: the same stem with a
/// `.service` suffix (`backup.timer` → `backup.service`).
fn default_activates(name: &str) -> String {
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    format!("{stem}.service")
}

/// `[Timer]` projection plus the schedule the timer worker reports through
/// `UnitStatus.extensions` (epoch seconds).
fn timer_snapshot(
    unit: &crate::unit::types::UnitFile,
    cached: Option<&crate::state::CachedUnitState>,
    snap: &mut UnitSnapshot,
) {
    let Some(timer) = unit.timer.as_ref() else {
        return;
    };
    snap.activates = if timer.unit.is_empty() {
        default_activates(&unit.name)
    } else {
        timer.unit.clone()
    };
    let Some(cached) = cached else {
        return;
    };
    if let Some(target) = cached.extensions.get("target_unit") {
        snap.activates = target.clone();
    }
    snap.timer_next_elapse = cached
        .extensions
        .get("next_elapse")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1_000_000))
        .unwrap_or(0);
    snap.timer_last_trigger = cached
        .extensions
        .get("last_elapse")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1_000_000))
        .unwrap_or(0);
}

/// `[Socket]` projection: every configured `Listen*=` address with its
/// socket type, plus the service the socket activates.
fn socket_snapshot(unit: &crate::unit::types::UnitFile, snap: &mut UnitSnapshot) {
    let Some(socket) = unit.socket.as_ref() else {
        return;
    };
    snap.activates = if socket.service.is_empty() {
        default_activates(&unit.name)
    } else {
        socket.service.clone()
    };
    let lists = [
        ("Stream", &socket.listen_stream),
        ("Datagram", &socket.listen_datagram),
        ("SequentialPacket", &socket.listen_sequential_packet),
        ("FIFO", &socket.listen_fifo),
        ("Netlink", &socket.listen_netlink),
        ("Special", &socket.listen_special),
    ];
    for (kind, addresses) in lists {
        for address in addresses {
            snap.socket_listen.push(SocketListen {
                kind: kind.to_string(),
                address: address.clone(),
            });
        }
    }
}

/// The `ExecReload=` command line, or empty when unset/not a service unit.
fn exec_reload_line(unit: &crate::unit::types::UnitFile) -> String {
    unit.service
        .as_ref()
        .and_then(|s| s.exec_reload.first())
        .map(|c| c.raw.clone())
        .unwrap_or_default()
}

/// systemd's `UnitFileState`: transient overrides everything, then the state
/// the Finder reported (it alone can see which search-path directory holds
/// the enablement link), then a derivation from the local model
/// (`enabled` when the coarse flag is set; otherwise `static` when nothing
/// `enable` could act on, `indirect` when `[Install]` only carries `Also=`,
/// `disabled` when it is installable but unlinked).
fn unit_file_state(unit: &crate::unit::types::UnitFile) -> String {
    if unit.transient {
        return "transient".to_string();
    }
    if let Some(state) = &unit.file_state {
        return state.clone();
    }
    if unit.enabled {
        return "enabled".to_string();
    }
    if !unit.install.wanted_by.is_empty()
        || !unit.install.required_by.is_empty()
        || !unit.install.alias.is_empty()
    {
        "disabled".to_string()
    } else if !unit.install.also.is_empty() {
        "indirect".to_string()
    } else {
        "static".to_string()
    }
}

/// Build a full snapshot of one unit.
///
/// When the unit is unknown, a minimal snapshot with `load_state =
/// "not-found"` is returned with `success = false` semantics left to the
/// caller (the snapshot itself is always produced so the bridge can
/// represent the unit as `not-found` + `inactive`, matching systemd).
pub fn unit_snapshot(state: &AllocatorState, name: &str) -> UnitSnapshot {
    let canonical = state.resolve_unit_name(name);
    let mut snap = UnitSnapshot {
        name: canonical.clone(),
        kind: String::new(),
        load_state: "not-found".to_string(),
        active_state: "inactive".to_string(),
        sub_state: String::new(),
        transient: false,
        description: String::new(),
        documentation: Vec::new(),
        requires: Vec::new(),
        wants: Vec::new(),
        after: Vec::new(),
        wanted_by: Vec::new(),
        exec_reload: String::new(),
        main_pid: 0,
        invocation_id: String::new(),
        active_enter_timestamp: 0,
        inactive_enter_timestamp: 0,
        extensions: HashMap::new(),
        pids: Vec::new(),
        controller: String::new(),
        running_job_id: 0,
        unit_file_state: "not-found".to_string(),
        resource: None,
        metrics: None,
        refs: Vec::new(),
        service_type: String::new(),
        restart: String::new(),
        restart_sec: 0,
        notify_access: String::new(),
        bus_name: String::new(),
        scope_timeout_stop_sec: 0,
        scope_runtime_max_sec: 0,
        mount_where: String::new(),
        mount_what: String::new(),
        mount_options: String::new(),
        mount_timeout_sec: 0,
        fragment_path: String::new(),
        drop_in_paths: Vec::new(),
        timer_next_elapse: 0,
        timer_last_trigger: 0,
        activates: String::new(),
        socket_listen: Vec::new(),
        automount_where: String::new(),
        automount_extra_options: String::new(),
        automount_directory_mode: 0o755,
        automount_timeout_idle_sec: 0,
        device_sysfs_path: String::new(),
        markers: Vec::new(),
    };

    let Some(unit) = state.units.get(&canonical) else {
        return snap;
    };

    snap.kind = unit.kind.worker_type().to_string();
    snap.load_state = "loaded".to_string();
    snap.transient = unit.transient;
    snap.unit_file_state = unit_file_state(unit);
    snap.fragment_path = unit.source_path.clone().unwrap_or_default();
    snap.drop_in_paths = unit.drop_in_paths.clone();
    snap.description = unit.unit.description.clone();
    snap.documentation = unit.unit.documentation.clone();
    snap.requires = sorted(&unit.unit.requires);
    snap.wants = sorted(&unit.unit.wants);
    snap.after = sorted(&unit.unit.after);
    snap.wanted_by = sorted(&unit.install.wanted_by);
    snap.markers = state
        .unit_markers
        .get(&canonical)
        .map(sorted)
        .unwrap_or_default();
    snap.exec_reload = exec_reload_line(unit);
    snap.resource = unit_rc(unit).map(rc_to_proto);
    service_snapshot(unit, &mut snap);
    scope_snapshot(unit, &mut snap);
    mount_snapshot(unit, &mut snap);
    automount_snapshot(unit, &mut snap);
    device_snapshot(unit, &mut snap);
    timer_snapshot(unit, state.unit_states.get(&canonical), &mut snap);
    socket_snapshot(unit, &mut snap);

    if let Some(cached) = state.unit_states.get(&canonical) {
        snap.active_state = cached.active_state.clone();
        snap.sub_state = cached.sub_state.clone();
        snap.main_pid = cached.main_pid;
        snap.invocation_id = cached.invocation_id.clone();
        snap.active_enter_timestamp = cached.active_enter_timestamp;
        snap.inactive_enter_timestamp = cached.inactive_enter_timestamp;
        snap.extensions = cached.extensions.clone();
        snap.pids = cached.pids.clone();
        snap.controller = cached.controller.clone();
    }

    if let Some(metrics) = state.cgroup_metrics.get(&canonical) {
        snap.metrics = Some(metrics.clone());
    }

    for (job_id, job) in &state.jobs {
        if job.unit_name == canonical && job.status == JobStatus::Running {
            snap.running_job_id = *job_id;
            break;
        }
    }

    snap.refs = state.get_refs(&canonical);
    snap
}

/// Sort a set into a deterministic vector (protobuf messages must be
/// stable to make bridge mirrors converge).
fn sorted(set: &std::collections::HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    v
}

/// Build the `manager.list_snapshots` reply payload.
pub fn list_snapshots(state: &AllocatorState) -> Vec<UnitSnapshot> {
    let mut units: Vec<String> = state.units.keys().cloned().collect();
    units.sort();
    units
        .into_iter()
        .map(|n| unit_snapshot(state, &n))
        .collect()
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
    use crate::unit::types::{
        ExecCommand, RestartPolicy, ServiceSection, ServiceType, UnitFile, UnitKind,
    };
    use std::collections::{HashMap, HashSet};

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
            rc: ResourceControl {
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

    #[test]
    fn service_snapshot_maps_config_runtime_and_deps() {
        let mut state = AllocatorState::new();
        let unit = service_unit();
        state.units.insert(unit.name.clone(), unit);
        state
            .unit_states
            .insert("sshd.service".to_string(), cached_state());

        let snap = unit_snapshot(&state, "sshd.service");

        assert_eq!(snap.name, "sshd.service");
        assert_eq!(snap.kind, "service");
        assert_eq!(snap.load_state, "loaded");
        assert_eq!(snap.description, "OpenBSD Secure Shell server");
        assert_eq!(snap.documentation, vec!["man:sshd(8)".to_string()]);
        assert_eq!(snap.requires, vec!["sshd-keygen.service".to_string()]);
        assert_eq!(snap.wants, vec!["syslog.service".to_string()]);
        assert_eq!(snap.after, vec!["network.target".to_string()]);
        assert_eq!(snap.wanted_by, vec!["sshd.socket".to_string()]);

        // Service projection.
        assert_eq!(snap.service_type, "notify");
        assert_eq!(snap.restart, "always");
        assert_eq!(snap.restart_sec, 100);
        assert_eq!(snap.notify_access, "main");
        assert_eq!(snap.bus_name, "org.openssh.sshd");
        assert_eq!(snap.exec_reload, "/bin/kill -HUP $MAINPID");

        // Runtime projection from CachedUnitState.
        assert_eq!(snap.active_state, "active");
        assert_eq!(snap.sub_state, "running");
        assert_eq!(snap.main_pid, 12345);
        assert_eq!(snap.invocation_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(snap.active_enter_timestamp, 1_700_000_000_000_000);
        assert_eq!(
            snap.extensions.get("last_exit_code").map(String::as_str),
            Some("0")
        );

        // Resource projection.
        let resource = snap.resource.expect("resource block present");
        assert_eq!(resource.cpu_quota, "50%");
        assert_eq!(resource.memory_max, "1G");
        assert_eq!(resource.tasks_max, 512);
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

        let snap = unit_snapshot(&state, "sshd.service");
        assert_eq!(snap.after, vec!["a.target", "m.target", "z.target"]);
    }

    #[test]
    fn mount_snapshot_maps_mount_section() {
        use crate::unit::types::MountSection;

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

        let snap = unit_snapshot(&state, "boot.mount");
        assert_eq!(snap.kind, "mount");
        assert_eq!(snap.load_state, "loaded");
        assert_eq!(snap.mount_where, "/boot");
        assert_eq!(snap.mount_what, "/dev/sda1");
        assert_eq!(snap.mount_options, "rw,relatime");
        assert_eq!(snap.mount_timeout_sec, 90);
    }

    #[test]
    fn automount_and_device_snapshots_map_their_sections() {
        use crate::unit::types::{AutomountSection, DeviceSection};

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

        let snap = unit_snapshot(&state, "data.automount");
        assert_eq!(snap.kind, "automount");
        assert_eq!(snap.automount_where, "/data");
        assert_eq!(snap.automount_extra_options, "allow_other");
        assert_eq!(snap.automount_directory_mode, 0o750);
        assert_eq!(snap.automount_timeout_idle_sec, 120);

        let mut device = UnitFile::new("dev-sda.device");
        device.kind = UnitKind::Device;
        device.device = Some(DeviceSection {
            sysfs_path: "/sys/devices/pci0000:00/block/sda".to_string(),
            ..Default::default()
        });
        state.units.insert(device.name.clone(), device);

        let snap = unit_snapshot(&state, "dev-sda.device");
        assert_eq!(snap.kind, "device");
        assert_eq!(snap.device_sysfs_path, "/sys/devices/pci0000:00/block/sda");
    }

    #[test]
    fn scope_snapshot_maps_scope_section() {
        use crate::unit::types::ScopeSection;

        let mut state = AllocatorState::new();
        let mut unit = UnitFile::new("session-1.scope");
        unit.kind = UnitKind::Scope;
        unit.scope = Some(ScopeSection {
            timeout_stop_sec: 30,
            runtime_max_sec: 3600,
            ..Default::default()
        });
        state.units.insert(unit.name.clone(), unit);

        let snap = unit_snapshot(&state, "session-1.scope");
        assert_eq!(snap.kind, "scope");
        assert_eq!(snap.scope_timeout_stop_sec, 30);
        assert_eq!(snap.scope_runtime_max_sec, 3600);
    }

    #[test]
    fn unknown_unit_returns_not_found_inactive() {
        let state = AllocatorState::new();
        let snap = unit_snapshot(&state, "missing.service");
        assert_eq!(snap.name, "missing.service");
        assert_eq!(snap.load_state, "not-found");
        assert_eq!(snap.active_state, "inactive");
        assert_eq!(snap.unit_file_state, "not-found");
    }

    #[test]
    fn snapshot_resolves_alias_to_canonical_name() {
        let mut state = AllocatorState::new();
        let mut unit = service_unit();
        unit.install.alias = vec!["ssh.service".to_string()];
        state.units.insert(unit.name.clone(), unit);
        state.rebuild_alias_map();

        let snap = unit_snapshot(&state, "ssh.service");
        assert_eq!(snap.name, "sshd.service");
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
    fn snapshot_projects_sorted_unit_markers() {
        let mut state = AllocatorState::new();
        let unit = service_unit();
        state.units.insert(unit.name.clone(), unit);
        state.unit_markers.insert(
            "sshd.service".to_string(),
            HashSet::from(["needs-start".to_string(), "needs-reload".to_string()]),
        );

        assert_eq!(
            unit_snapshot(&state, "sshd.service").markers,
            vec!["needs-reload".to_string(), "needs-start".to_string()]
        );
    }

    #[test]
    fn snapshot_reports_running_job_id() {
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

        let snap = unit_snapshot(&state, "sshd.service");
        assert_eq!(snap.running_job_id, 7);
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
            unit_snapshot(&state, "sshd.service").unit_file_state,
            "transient"
        );

        // Enabled = the Finder reported an enablement link.
        state.units.clear();
        let mut enabled = service_unit();
        enabled.enabled = true;
        state.units.insert(enabled.name.clone(), enabled);
        assert_eq!(
            unit_snapshot(&state, "sshd.service").unit_file_state,
            "enabled"
        );

        // Disabled = installable (`[Install]` info present) but not enabled.
        // `[Install] WantedBy=` alone is only the enable recipe, never proof
        // that `systemctl enable` ran.
        state.units.clear();
        let installable = service_unit();
        state.units.insert(installable.name.clone(), installable);
        assert_eq!(
            unit_snapshot(&state, "sshd.service").unit_file_state,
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
            unit_snapshot(&state, "sshd.service").unit_file_state,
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
            unit_snapshot(&state, "sshd.service").unit_file_state,
            "indirect"
        );
    }

    #[test]
    fn unit_file_state_prefers_the_finders_verdict() {
        // Distinctions the local model cannot reconstruct (runtime links,
        // unit-file links) travel with the unit from the Finder.
        let mut state = AllocatorState::new();
        let mut unit = service_unit();
        unit.file_state = Some("enabled-runtime".to_string());
        state.units.insert(unit.name.clone(), unit);
        assert_eq!(
            unit_snapshot(&state, "sshd.service").unit_file_state,
            "enabled-runtime"
        );

        let mut unit = service_unit();
        unit.file_state = Some("linked".to_string());
        unit.enabled = true;
        state.units.insert(unit.name.clone(), unit);
        assert_eq!(
            unit_snapshot(&state, "sshd.service").unit_file_state,
            "linked"
        );
    }

    #[test]
    fn timer_and_socket_snapshots_project_schedule_and_listen_addresses() {
        use crate::unit::types::{SocketSection, TimerSection};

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

        let snap = unit_snapshot(&state, "backup.timer");
        assert_eq!(snap.activates, "backup.service");
        assert_eq!(snap.timer_next_elapse, 1_700_000_000_000_000);
        assert_eq!(snap.timer_last_trigger, 1_699_990_000_000_000);

        let mut socket = UnitFile::new("myapp.socket");
        socket.kind = UnitKind::Socket;
        socket.socket = Some(SocketSection {
            listen_stream: vec!["/run/myapp.sock".to_string()],
            listen_datagram: vec!["127.0.0.1:9999".to_string()],
            ..Default::default()
        });
        state.units.insert(socket.name.clone(), socket);

        let snap = unit_snapshot(&state, "myapp.socket");
        assert_eq!(snap.activates, "myapp.service");
        assert_eq!(
            snap.socket_listen,
            vec![
                SocketListen {
                    kind: "Stream".to_string(),
                    address: "/run/myapp.sock".to_string(),
                },
                SocketListen {
                    kind: "Datagram".to_string(),
                    address: "127.0.0.1:9999".to_string(),
                },
            ]
        );
    }
}
