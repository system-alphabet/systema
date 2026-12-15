//! Projection helpers between the typed [`UnitFile`], the serialized
//! [`UnitIR`] and the runtime [`UnitStatus`] carried by a `UnitView`.
//!
//! `UnitView` on the control plane splits a unit into configuration
//! (`UnitIR`) and runtime state (`UnitStatus`).  Consumers such as the System
//! Wrapper bridge and `sactl` decode the IR once into [`UnitData`], which also
//! rebuilds the typed [`UnitFile`] so per-type sections can be read without
//! hand-parsing the flattened directive map.

use std::collections::{HashMap, HashSet};

use crate::ir::{DependencySet, UnitIR, UnitType};
use crate::proto::{UnitCgroupMetrics, UnitStatus, UnitView};
use crate::unit::config_map;
use crate::unit::types::{ResourceControl, UnitFile, UnitKind};

/// Map a typed [`UnitKind`] onto the IR [`UnitType`].
pub fn unit_type_from_kind(kind: &UnitKind) -> UnitType {
    match kind {
        UnitKind::Service => UnitType::Service,
        UnitKind::Target => UnitType::Target,
        UnitKind::Mount => UnitType::Mount,
        UnitKind::Automount => UnitType::Automount,
        UnitKind::Timer => UnitType::Timer,
        UnitKind::Socket => UnitType::Socket,
        UnitKind::Slice => UnitType::Slice,
        UnitKind::Scope => UnitType::Scope,
        UnitKind::Swap => UnitType::Swap,
        UnitKind::Path => UnitType::Path,
        UnitKind::Device => UnitType::Device,
        UnitKind::Power => UnitType::Power,
        UnitKind::Unknown(name) => UnitType::Other(name.clone()),
    }
}

/// Map an IR [`UnitType`] onto the typed [`UnitKind`].
pub fn unit_kind_from_type(kind: &UnitType) -> UnitKind {
    match kind {
        UnitType::Service => UnitKind::Service,
        UnitType::Target => UnitKind::Target,
        UnitType::Mount => UnitKind::Mount,
        UnitType::Automount => UnitKind::Automount,
        UnitType::Timer => UnitKind::Timer,
        UnitType::Socket => UnitKind::Socket,
        UnitType::Slice => UnitKind::Slice,
        UnitType::Scope => UnitKind::Scope,
        UnitType::Swap => UnitKind::Swap,
        UnitType::Path => UnitKind::Path,
        UnitType::Device => UnitKind::Device,
        UnitType::Power => UnitKind::Power,
        UnitType::Other(name) => UnitKind::Unknown(name.clone()),
    }
}

/// systemd's `UnitFileState` for a loaded unit: transient overrides
/// everything, then the state the Finder reported, then a derivation from the
/// local model (`enabled` when the coarse flag is set; otherwise `static`
/// when nothing `enable` could act on, `indirect` when `[Install]` only
/// carries `Also=`, `disabled` when it is installable but unlinked).
pub fn unit_file_state(unit: &UnitFile) -> String {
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

/// Parse a `DirectoryMode=` value into the numeric mode systemd exposes on
/// D-Bus.  Accepts both `0755` and `0o755`; malformed values fall back to
/// systemd's default.
pub fn parse_mode(value: &str) -> u32 {
    let value = value.trim();
    let digits = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
        .unwrap_or(value);
    u32::from_str_radix(digits, 8)
        .or_else(|_| digits.parse())
        .unwrap_or(0o755)
}

fn sorted(set: &HashSet<String>) -> Vec<String> {
    let mut values: Vec<String> = set.iter().cloned().collect();
    values.sort();
    values
}

/// Build the complete configuration [`UnitIR`] for a loaded [`UnitFile`].
pub fn unit_file_to_ir(unit: &UnitFile) -> UnitIR {
    let deps = DependencySet {
        after: unit.unit.after.clone(),
        before: unit.unit.before.clone(),
        requires: unit.unit.requires.clone(),
        wants: unit.unit.wants.clone(),
        conflicts: unit.unit.conflicts.clone(),
        binds_to: unit.unit.binds_to.clone(),
        requisite: unit.unit.requisite.clone(),
        part_of: unit.unit.part_of.clone(),
        upholds: unit.unit.upholds.clone(),
        on_success: unit.unit.on_success.clone(),
        on_failure: unit.unit.on_failure.clone(),
        propagates_reload_to: unit.unit.propagates_reload_to.clone(),
        success_action: unit.unit.success_action.as_str().to_string(),
        default_dependencies: unit.unit.default_dependencies,
    };
    UnitIR {
        id: unit.name.clone(),
        unit_type: Some(unit_type_from_kind(&unit.kind)),
        description: Some(unit.unit.description.clone()),
        documentation: unit.unit.documentation.clone(),
        source_format: None,
        source_path: unit.source_path.clone(),
        drop_in_paths: Some(unit.drop_in_paths.clone()),
        owner: unit.owner.clone(),
        aliases: unit.install.alias.clone(),
        alias_of: None,
        slice: (!unit.unit.slice.is_empty()).then(|| unit.unit.slice.clone()),
        dependencies: Some(deps),
        config: Some(config_map::to_config_map(unit)),
        conditions: Some(unit.unit.conditions.clone()),
        asserts: Some(unit.unit.asserts.clone()),
        wanted_by: Some(sorted(&unit.install.wanted_by)),
        required_by: Some(sorted(&unit.install.required_by)),
        enabled: Some(unit.enabled),
        unit_file_state: Some(unit_file_state(unit)),
        template: None,
    }
}

/// Apply a partial [`UnitIR`] update onto an existing [`UnitFile`].
///
/// Only entries actually provided by the IR are overwritten; everything else
/// keeps its current value.
pub fn apply_ir_patch(ir: &UnitIR, unit: &mut UnitFile) {
    if let Some(kind) = &ir.unit_type {
        unit.kind = unit_kind_from_type(kind);
    }
    if let Some(description) = &ir.description {
        unit.unit.description.clone_from(description);
    }
    if !ir.documentation.is_empty() {
        unit.unit.documentation.clone_from(&ir.documentation);
    }
    if let Some(path) = &ir.source_path {
        unit.source_path = Some(path.clone());
    }
    if let Some(paths) = &ir.drop_in_paths {
        unit.drop_in_paths.clone_from(paths);
    }
    if let Some(slice) = &ir.slice {
        unit.unit.slice.clone_from(slice);
    }
    if let Some(owner) = &ir.owner {
        unit.owner = Some(owner.clone());
    }
    if let Some(deps) = &ir.dependencies {
        unit.unit.after.clone_from(&deps.after);
        unit.unit.before.clone_from(&deps.before);
        unit.unit.requires.clone_from(&deps.requires);
        unit.unit.wants.clone_from(&deps.wants);
        unit.unit.conflicts.clone_from(&deps.conflicts);
        unit.unit.binds_to.clone_from(&deps.binds_to);
        unit.unit.requisite.clone_from(&deps.requisite);
        unit.unit.part_of.clone_from(&deps.part_of);
        unit.unit.upholds.clone_from(&deps.upholds);
        unit.unit.on_success.clone_from(&deps.on_success);
        unit.unit.on_failure.clone_from(&deps.on_failure);
        unit.unit
            .propagates_reload_to
            .clone_from(&deps.propagates_reload_to);
        unit.unit.success_action =
            crate::unit::types::SuccessAction::from(deps.success_action.as_str());
        unit.unit.default_dependencies = deps.default_dependencies;
    }
    if let Some(wanted) = &ir.wanted_by {
        unit.install.wanted_by = wanted.iter().cloned().collect();
    }
    if let Some(required) = &ir.required_by {
        unit.install.required_by = required.iter().cloned().collect();
    }
    if let Some(enabled) = ir.enabled {
        unit.enabled = enabled;
    }
    if let Some(state) = &ir.unit_file_state {
        if state == "transient" {
            unit.transient = true;
        } else if state != "not-found" {
            unit.file_state = Some(state.clone());
        }
    }
    if !ir.aliases.is_empty() {
        unit.install.alias.clear();
        unit.install.alias.extend(ir.aliases.iter().cloned());
    }
    if let Some(conditions) = &ir.conditions {
        unit.unit.conditions.clone_from(conditions);
    }
    if let Some(asserts) = &ir.asserts {
        unit.unit.asserts.clone_from(asserts);
    }
    if let Some(config) = &ir.config {
        config_map::apply_config_map(unit, config);
    }
}

/// Convert a complete [`UnitIR`] into a new typed [`UnitFile`].
///
/// Creating a unit requires `unit_type` to be present; a partial IR patch is
/// rejected with the same error the allocator reports.
pub fn unit_file_from_ir(ir: &UnitIR) -> Result<UnitFile, String> {
    if ir.unit_type.is_none() {
        return Err(format!(
            "cannot create new unit \"{}\": missing required field \"unit_type\"",
            ir.id
        ));
    }
    let mut unit = UnitFile::new(&ir.id);
    apply_ir_patch(ir, &mut unit);
    Ok(unit)
}

/// Decoded view of one unit: configuration IR, runtime status and the typed
/// unit-file projection derived from the IR.
#[derive(Debug, Clone)]
pub struct UnitData {
    pub ir: UnitIR,
    pub status: UnitStatus,
    pub file: UnitFile,
}

impl Default for UnitData {
    fn default() -> Self {
        Self {
            ir: UnitIR::default(),
            status: UnitStatus::default(),
            file: UnitFile::new(""),
        }
    }
}

impl UnitData {
    /// Assemble from an IR and runtime status, rebuilding the typed model.
    pub fn from_parts(ir: UnitIR, status: UnitStatus) -> Self {
        let file = match unit_file_from_ir(&ir) {
            Ok(file) => file,
            Err(_) => {
                let mut file = UnitFile::new(&ir.id);
                apply_ir_patch(&ir, &mut file);
                file
            }
        };
        Self { ir, status, file }
    }

    /// Decode a `UnitView` protobuf message.
    pub fn from_view(view: &UnitView) -> Option<Self> {
        let ir: UnitIR = if view.ir_json.is_empty() {
            UnitIR::default()
        } else {
            serde_json::from_slice(&view.ir_json).ok()?
        };
        let status = view.status.clone().unwrap_or_default();
        Some(Self::from_parts(ir, status))
    }

    /// Encode this unit back into a `UnitView` protobuf message.
    pub fn to_view(&self) -> UnitView {
        UnitView {
            ir_json: serde_json::to_vec(&self.ir).unwrap_or_default(),
            status: Some(self.status.clone()),
        }
    }

    pub fn name(&self) -> &str {
        if self.ir.id.is_empty() {
            &self.status.unit_name
        } else {
            &self.ir.id
        }
    }

    pub fn kind(&self) -> &str {
        self.ir
            .unit_type
            .as_ref()
            .map(|kind| kind.as_str())
            .unwrap_or("")
    }

    pub fn description(&self) -> &str {
        self.ir.description.as_deref().unwrap_or("")
    }

    pub fn documentation(&self) -> &[String] {
        &self.ir.documentation
    }

    pub fn load_state(&self) -> &str {
        &self.status.load_state
    }

    pub fn active_state(&self) -> &str {
        &self.status.active_state
    }

    pub fn sub_state(&self) -> &str {
        &self.status.sub_state
    }

    pub fn transient(&self) -> bool {
        self.status.transient
    }

    pub fn unit_file_state(&self) -> &str {
        self.ir.unit_file_state.as_deref().unwrap_or("")
    }

    pub fn fragment_path(&self) -> &str {
        self.ir.source_path.as_deref().unwrap_or("")
    }

    pub fn drop_in_paths(&self) -> &[String] {
        self.ir.drop_in_paths.as_deref().unwrap_or(&[])
    }

    pub fn main_pid(&self) -> u32 {
        self.status.main_pid
    }

    pub fn invocation_id(&self) -> &str {
        &self.status.invocation_id
    }

    pub fn active_enter_timestamp(&self) -> u64 {
        self.status.active_enter_timestamp
    }

    pub fn inactive_enter_timestamp(&self) -> u64 {
        self.status.inactive_enter_timestamp
    }

    pub fn extensions(&self) -> &HashMap<String, String> {
        &self.status.extensions
    }

    pub fn pids(&self) -> &[u32] {
        &self.status.pids
    }

    pub fn controller(&self) -> &str {
        &self.status.controller
    }

    pub fn running_job_id(&self) -> u64 {
        self.status.running_job_id
    }

    pub fn refs(&self) -> &[String] {
        &self.status.refs
    }

    pub fn markers(&self) -> &[String] {
        &self.status.markers
    }

    pub fn metrics(&self) -> Option<&UnitCgroupMetrics> {
        self.status.metrics.as_ref()
    }

    pub fn timer_next_elapse(&self) -> u64 {
        self.status.timer_next_elapse
    }

    pub fn timer_last_trigger(&self) -> u64 {
        self.status.timer_last_trigger
    }

    pub fn requires(&self) -> Vec<String> {
        self.ir
            .dependencies
            .as_ref()
            .map(|deps| sorted(&deps.requires))
            .unwrap_or_default()
    }

    pub fn wants(&self) -> Vec<String> {
        self.ir
            .dependencies
            .as_ref()
            .map(|deps| sorted(&deps.wants))
            .unwrap_or_default()
    }

    pub fn after(&self) -> Vec<String> {
        self.ir
            .dependencies
            .as_ref()
            .map(|deps| sorted(&deps.after))
            .unwrap_or_default()
    }

    pub fn wanted_by(&self) -> Vec<String> {
        self.ir
            .wanted_by
            .as_ref()
            .map(|names| {
                let mut names = names.clone();
                names.sort();
                names
            })
            .unwrap_or_default()
    }

    /// The resource-control block for unit kinds that own a cgroup.
    pub fn resource_control(&self) -> Option<&ResourceControl> {
        self.file
            .service
            .as_ref()
            .map(|section| &section.rc)
            .or_else(|| self.file.slice.as_ref().map(|section| &section.rc))
            .or_else(|| self.file.scope.as_ref().map(|section| &section.rc))
    }

    /// `ExecReload=` command line, or empty when unset/not a service.
    pub fn exec_reload_line(&self) -> String {
        self.file
            .service
            .as_ref()
            .and_then(|section| section.exec_reload.first())
            .map(|command| command.raw.clone())
            .unwrap_or_default()
    }

    pub fn service_type(&self) -> String {
        self.file
            .service
            .as_ref()
            .map(|section| section.service_type.as_str().to_string())
            .unwrap_or_default()
    }

    pub fn restart(&self) -> String {
        self.file
            .service
            .as_ref()
            .map(|section| section.restart.as_str().to_string())
            .unwrap_or_default()
    }

    pub fn restart_sec(&self) -> u64 {
        self.file
            .service
            .as_ref()
            .map(|section| section.restart_sec as u64)
            .unwrap_or(0)
    }

    pub fn notify_access(&self) -> String {
        self.file
            .service
            .as_ref()
            .map(|section| section.notify_access.clone())
            .unwrap_or_default()
    }

    pub fn bus_name(&self) -> String {
        self.file
            .service
            .as_ref()
            .map(|section| section.bus_name.clone())
            .unwrap_or_default()
    }

    pub fn scope_timeout_stop_sec(&self) -> u64 {
        self.file
            .scope
            .as_ref()
            .map(|section| section.timeout_stop_sec as u64)
            .unwrap_or(0)
    }

    pub fn scope_runtime_max_sec(&self) -> u64 {
        self.file
            .scope
            .as_ref()
            .map(|section| section.runtime_max_sec as u64)
            .unwrap_or(0)
    }

    pub fn mount_where(&self) -> String {
        self.file
            .mount
            .as_ref()
            .map(|section| section.where_.clone())
            .unwrap_or_default()
    }

    pub fn mount_what(&self) -> String {
        self.file
            .mount
            .as_ref()
            .map(|section| section.what.clone())
            .unwrap_or_default()
    }

    pub fn mount_options(&self) -> String {
        self.file
            .mount
            .as_ref()
            .map(|section| section.options.clone())
            .unwrap_or_default()
    }

    pub fn mount_timeout_sec(&self) -> u64 {
        self.file
            .mount
            .as_ref()
            .map(|section| section.timeout_sec as u64)
            .unwrap_or(0)
    }

    pub fn automount_where(&self) -> String {
        self.file
            .automount
            .as_ref()
            .map(|section| section.where_.clone())
            .unwrap_or_default()
    }

    pub fn automount_extra_options(&self) -> String {
        self.file
            .automount
            .as_ref()
            .map(|section| section.extra_options.clone())
            .unwrap_or_default()
    }

    pub fn automount_directory_mode(&self) -> u32 {
        self.file
            .automount
            .as_ref()
            .map(|section| parse_mode(&section.directory_mode))
            .unwrap_or(0o755)
    }

    pub fn automount_timeout_idle_sec(&self) -> u64 {
        self.file
            .automount
            .as_ref()
            .map(|section| section.timeout_idle_sec as u64)
            .unwrap_or(0)
    }

    pub fn device_sysfs_path(&self) -> String {
        self.file
            .device
            .as_ref()
            .map(|section| section.sysfs_path.clone())
            .unwrap_or_default()
    }

    /// Configured socket listen addresses as `(kind, address)` pairs.
    pub fn socket_listen(&self) -> Vec<(String, String)> {
        let Some(socket) = self.file.socket.as_ref() else {
            return Vec::new();
        };
        let lists = [
            ("Stream", &socket.listen_stream),
            ("Datagram", &socket.listen_datagram),
            ("SequentialPacket", &socket.listen_sequential_packet),
            ("FIFO", &socket.listen_fifo),
            ("Netlink", &socket.listen_netlink),
            ("Special", &socket.listen_special),
        ];
        let mut out = Vec::new();
        for (kind, addresses) in lists {
            for address in addresses {
                out.push((kind.to_string(), address.clone()));
            }
        }
        out
    }

    /// Unit activated by a timer or socket (systemd `Activates=`).
    pub fn activates(&self) -> String {
        let default = || {
            let name = self.name();
            let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
            format!("{stem}.service")
        };
        if let Some(timer) = self.file.timer.as_ref() {
            let mut target = if timer.unit.is_empty() {
                default()
            } else {
                timer.unit.clone()
            };
            if let Some(unit) = self.status.extensions.get("target_unit") {
                target = unit.clone();
            }
            return target;
        }
        if let Some(socket) = self.file.socket.as_ref() {
            return if socket.service.is_empty() {
                default()
            } else {
                socket.service.clone()
            };
        }
        String::new()
    }
}
