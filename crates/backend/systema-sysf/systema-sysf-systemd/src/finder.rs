use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use sysa::ir::{Condition, DependencySet, TemplateInfo, UnitIR, UnitType};
use systema_sysf::Finder;

use crate::loader;
use sysa::unit::config_map;
use sysa::unit::types::{UnitFile, UnitKind};

/// Systemd implementation of the [`Finder`] trait.
///
/// Parses `.service`, `.target`, `.mount`, `.timer`, `.socket`, etc.
/// unit files from standard systemd search paths and converts them
/// into the unified [`UnitIR`] representation.
pub struct SystemdFinder;

#[async_trait]
impl Finder for SystemdFinder {
    fn name(&self) -> &str {
        "systemd"
    }

    async fn find_all(&self) -> Result<HashMap<String, UnitIR>> {
        let files = loader::discover_all()?;
        let mut map: HashMap<String, UnitIR> = HashMap::new();
        for file in &files {
            merge_unit_ir(&mut map, file);
        }
        // Alias ownership is decided here, where the filesystem evidence is:
        // emit one alias record per name, so System A never sees two units
        // competing for the same name.
        emit_alias_records(&mut map, &files);
        Ok(map)
    }

    async fn find_one(&self, id: &str) -> Result<Option<UnitIR>> {
        let file = loader::discover_one(id)?;
        Ok(file.as_ref().map(convert_unit_file))
    }
}

/// Merge one discovered unit file into the canonical-name map.
///
/// The same canonical unit can be discovered more than once (e.g. an `/etc`
/// symlink alias plus the real file under `/usr/lib`).  Keep the first
/// (highest-precedence) definition, exactly like systemd's `unit_file_find`;
/// the lower-priority copies are shadowed.  Aliases are not merged here:
/// [`emit_alias_records`] resolves them globally, because one name can be
/// claimed by several different units.
///
/// Enablement is the one property that is *not* shadowed: it describes the
/// file set as a whole.  A definition in a higher-priority directory does not
/// undo an enablement link found in a lower-priority one, so the merged record
/// is enabled as soon as any copy is.
fn merge_unit_ir(map: &mut HashMap<String, UnitIR>, file: &UnitFile) {
    if let Some(existing) = map.get_mut(&file.name) {
        if file.enabled {
            existing.enabled = Some(true);
        }
        merge_file_state(&mut existing.unit_file_state, file.file_state.as_deref());
        return;
    }
    map.insert(file.name.clone(), convert_unit_file(file));
}

/// Combine two copies of the same unit file into one `UnitFileState`.
///
/// The copies carry different evidence: the winning definition (first in
/// search-path order) reports `linked`/`linked-runtime` when the file itself
/// is a link, and `static`/`indirect`/`disabled` otherwise; enablement copies
/// (the same file reached through a `<target>.wants/` directory) report
/// `enabled`/`enabled-runtime`.  A unit-file link describes the definition and
/// wins over enablement, exactly like `unit_file_lookup_state()`'s early
/// `linked` return; enablement is not shadowed by a lower-priority duplicate
/// definition, so it upgrades the definition state.
fn merge_file_state(current: &mut Option<String>, incoming: Option<&str>) {
    let Some(incoming) = incoming else {
        return;
    };
    fn rank(state: &str) -> u8 {
        match state {
            "linked" | "linked-runtime" => 4,
            "enabled" => 3,
            "enabled-runtime" => 2,
            // `static` / `indirect` / `disabled`: the winning definition's
            // state; a shadowed duplicate must not overwrite it.
            _ => 1,
        }
    }
    match current {
        Some(existing) if rank(incoming) > rank(existing) => *current = Some(incoming.to_string()),
        None => *current = Some(incoming.to_string()),
        _ => {}
    }
}

fn convert_unit_file(uf: &UnitFile) -> UnitIR {
    UnitIR {
        id: uf.name.clone(),
        unit_type: Some(convert_unit_kind(&uf.kind)),
        description: Some(uf.unit.description.clone()),
        documentation: uf.unit.documentation.clone(),
        source_format: Some("systemd".to_string()),
        source_path: uf.source_path.clone(),
        drop_in_paths: Some(uf.drop_in_paths.clone()),
        owner: None,
        slice: (!uf.unit.slice.is_empty()).then(|| uf.unit.slice.clone()),
        dependencies: Some(convert_dependencies(uf)),
        // The unit's own section travels as the flattened systemd directive
        // map: the consumer parses the directives it owns.
        config: Some(config_map::to_config_map(uf)),
        conditions: Some(convert_conditions(uf)),
        asserts: Some(convert_asserts(uf)),
        wanted_by: Some(uf.install.wanted_by.iter().cloned().collect()),
        required_by: Some(uf.install.required_by.iter().cloned().collect()),
        // The loader saw the search paths; this is its verdict on the file
        // set, not a re-derivation from `[Install]`.
        enabled: Some(uf.enabled),
        unit_file_state: uf.file_state.clone(),
        // Aliases travel as `alias_of` records (see `emit_alias_records`): the
        // finder is the component that knows whether a name is backing a real
        // file and which search-path directory wins.  A template's aliases are
        // the exception: they name another template (`autovt@.service` ->
        // `getty@.service`) and have no unit of their own, so they stay on the
        // definition and System A resolves instances of them
        // (`autovt@tty3.service` -> `getty@tty3.service`).
        aliases: if sysa::unit_name::is_template(&uf.name) {
            uf.install
                .alias
                .iter()
                .filter(|alias| {
                    alias.as_str() != uf.name.as_str()
                        && sysa::unit_name::is_template(alias.as_str())
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        },
        alias_of: None,
        template: convert_template_info(&uf.name),
    }
}

/// Describe a name as a template definition or an instance of one.
///
/// The naming convention carries the template relation (`getty@tty3.service`
/// is an instance of `getty@.service`), so the finder can report it without a
/// separate index.  A template's values keep `%i`/`%I` unexpanded (the parser
/// preserves them for template names) because only the consumer knows which
/// instance it will materialize.
fn convert_template_info(name: &str) -> Option<TemplateInfo> {
    if sysa::unit_name::is_template(name) {
        return Some(TemplateInfo {
            definition: true,
            of: None,
            parameters: Vec::new(),
        });
    }
    let template = sysa::unit_name::template_of(name)?;
    Some(TemplateInfo {
        definition: false,
        of: Some(template),
        parameters: sysa::unit_name::instance_of(name).into_iter().collect(),
    })
}

/// Resolve every alias name reported by the discovered unit files to exactly
/// one owner, and insert one alias record per name.
///
/// The evidence is the filesystem: a name materialised as a unit-file symlink
/// (`UnitFile::alias_links`) beats an `[Install] Alias=` declaration, and
/// among equals the first discovered file wins — the loader scans the search
/// paths in priority order.  Only the first file found under a given name
/// counts: a lower-priority duplicate of that name is shadowed, so its alias
/// declarations are not part of the loaded unit.
///
/// Deduplication is by *file* name, not by canonical name: several names may
/// point at one unit (`ssh.service` and `sshd.service`), and each of them is
/// a valid alias.  The loader records a symlink file's own basename as a link
/// alias, so the first entry of `alias_links` identifies the file.
///
/// A name that is itself a loaded unit keeps owning itself: no record is
/// emitted, and the real unit wins over any alias claim.
fn emit_alias_records(map: &mut HashMap<String, UnitIR>, files: &[UnitFile]) {
    // alias -> (rank, discovery index, canonical unit).  Rank 0 is a
    // materialised link, rank 1 a bare `[Install] Alias=` declaration.
    let mut claims: HashMap<&str, (u8, usize, &str)> = HashMap::new();
    let mut seen_files: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (index, file) in files.iter().enumerate() {
        // A template's `[Install] Alias=` names another template; those are
        // template aliases, not names for a unit, and are not resolved here.
        if sysa::unit_name::is_template(&file.name) {
            continue;
        }
        let file_name = file
            .alias_links
            .first()
            .map(String::as_str)
            .unwrap_or(file.name.as_str());
        if !seen_files.insert(file_name) {
            continue; // shadowed duplicate at a lower-priority search path
        }
        for alias in &file.install.alias {
            // A template alias names another template (`autovt@.service` for
            // `getty@.service`), not a unit: it is carried on the template
            // definition and must never become an alias record, even when an
            // instance file (e.g. `getty@t.service`) inherits it from the
            // template it links to.
            if sysa::unit_name::is_template(alias) {
                continue;
            }
            let claim = (
                u8::from(!file.alias_links.contains(alias)),
                index,
                file.name.as_str(),
            );
            match claims.get(alias.as_str()) {
                Some(&current) if (current.0, current.1) <= (claim.0, claim.1) => {}
                _ => {
                    claims.insert(alias.as_str(), claim);
                }
            }
        }
    }

    for (alias, (_, _, canonical)) in claims {
        if map.contains_key(alias) {
            continue; // a real unit owns the name; it is not an alias
        }
        map.insert(alias.to_string(), alias_record(alias, canonical));
    }
}

/// Build the alias record for `alias` → `canonical`.
///
/// It carries no definition: the alias shares the target's jobs, state and
/// object identity, so System A only records the name mapping.
fn alias_record(alias: &str, canonical: &str) -> UnitIR {
    UnitIR {
        id: alias.to_string(),
        unit_type: None,
        description: None,
        documentation: Vec::new(),
        source_format: Some("systemd".to_string()),
        source_path: None,
        drop_in_paths: None,
        owner: None,
        slice: None,
        dependencies: None,
        config: None,
        conditions: None,
        asserts: None,
        wanted_by: None,
        required_by: None,
        enabled: None,
        unit_file_state: None,
        aliases: Vec::new(),
        alias_of: Some(canonical.to_string()),
        template: None,
    }
}

fn convert_unit_kind(kind: &UnitKind) -> UnitType {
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
        UnitKind::Unknown(s) => UnitType::Other(s.clone()),
    }
}

fn convert_dependencies(uf: &UnitFile) -> DependencySet {
    DependencySet {
        after: uf.unit.after.clone(),
        before: uf.unit.before.clone(),
        requires: uf.unit.requires.clone(),
        wants: uf.unit.wants.clone(),
        conflicts: uf.unit.conflicts.clone(),
        binds_to: uf.unit.binds_to.clone(),
        requisite: uf.unit.requisite.clone(),
        part_of: uf.unit.part_of.clone(),
        upholds: uf.unit.upholds.clone(),
        on_success: uf.unit.on_success.clone(),
        on_failure: uf.unit.on_failure.clone(),
        propagates_reload_to: uf.unit.propagates_reload_to.clone(),
        success_action: uf.unit.success_action.as_str().to_string(),
        default_dependencies: uf.unit.default_dependencies,
    }
}

/// Build condition entries from UnitSection condition fields.
fn convert_conditions(uf: &UnitFile) -> Vec<Condition> {
    let mut conds = Vec::new();
    for v in &uf.unit.condition_path_exists {
        conds.push(Condition::from_value("PathExists", v));
    }
    for v in &uf.unit.condition_path_exists_glob {
        conds.push(Condition::from_value("PathExistsGlob", v));
    }
    for v in &uf.unit.condition_file_not_empty {
        conds.push(Condition::from_value("FileNotEmpty", v));
    }
    for v in &uf.unit.condition_directory_not_empty {
        conds.push(Condition::from_value("DirectoryNotEmpty", v));
    }
    for v in &uf.unit.condition_host {
        conds.push(Condition::from_value("Host", v));
    }
    for v in &uf.unit.condition_kernel_command_line {
        conds.push(Condition::from_value("KernelCommandLine", v));
    }
    for v in &uf.unit.condition_virtualization {
        conds.push(Condition::from_value("Virtualization", v));
    }
    for v in &uf.unit.condition_security {
        conds.push(Condition::from_value("Security", v));
    }
    for v in &uf.unit.condition_capability {
        conds.push(Condition::from_value("Capability", v));
    }
    for v in &uf.unit.condition_ac_power {
        conds.push(Condition::from_value("ACPower", v));
    }
    for v in &uf.unit.condition_needs_update {
        conds.push(Condition::from_value("NeedsUpdate", v));
    }
    for v in &uf.unit.condition_first_boot {
        conds.push(Condition::from_value("FirstBoot", v));
    }
    for v in &uf.unit.condition_environment {
        conds.push(Condition::from_value("Environment", v));
    }
    for v in &uf.unit.condition_memory {
        conds.push(Condition::from_value("Memory", v));
    }
    for v in &uf.unit.condition_kernel_module_loaded {
        conds.push(Condition::from_value("KernelModuleLoaded", v));
    }
    conds
}

/// Build condition entries from UnitSection assert fields.
fn convert_asserts(uf: &UnitFile) -> Vec<Condition> {
    let mut conds = Vec::new();
    for v in &uf.unit.assert_path_exists {
        conds.push(Condition::from_value("PathExists", v));
    }
    for v in &uf.unit.assert_path_exists_glob {
        conds.push(Condition::from_value("PathExistsGlob", v));
    }
    for v in &uf.unit.assert_file_not_empty {
        conds.push(Condition::from_value("FileNotEmpty", v));
    }
    for v in &uf.unit.assert_directory_not_empty {
        conds.push(Condition::from_value("DirectoryNotEmpty", v));
    }
    for v in &uf.unit.assert_host {
        conds.push(Condition::from_value("Host", v));
    }
    for v in &uf.unit.assert_first_boot {
        conds.push(Condition::from_value("FirstBoot", v));
    }
    for v in &uf.unit.assert_memory {
        conds.push(Condition::from_value("Memory", v));
    }
    conds
}

impl SystemdFinder {
    pub fn new() -> Arc<Self> {
        Arc::new(SystemdFinder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit whose aliases are `[Install] Alias=` declarations only.
    fn unit_file(name: &str, aliases: &[&str]) -> UnitFile {
        let mut uf = UnitFile::new(name);
        uf.unit.description = format!("desc of {name}");
        uf.install.alias = aliases.iter().map(|s| s.to_string()).collect();
        uf
    }

    /// A unit whose aliases exist as unit-file symlinks on disk.
    fn linked_unit_file(name: &str, aliases: &[&str]) -> UnitFile {
        let mut uf = unit_file(name, aliases);
        uf.alias_links = aliases.iter().map(|s| s.to_string()).collect();
        uf
    }

    fn build(files: &[UnitFile]) -> HashMap<String, UnitIR> {
        let mut map = HashMap::new();
        for file in files {
            merge_unit_ir(&mut map, file);
        }
        emit_alias_records(&mut map, files);
        map
    }

    #[test]
    fn convert_unit_file_describes_templates_and_instances() {
        let tpl = convert_unit_file(&unit_file("getty@.service", &[]));
        let info = tpl.template.as_ref().expect("template metadata");
        assert!(tpl.is_template());
        assert!(info.definition);
        assert!(info.of.is_none());
        assert!(info.parameters.is_empty());

        let instance = convert_unit_file(&unit_file("getty@tty3.service", &[]));
        assert!(!instance.is_template());
        assert!(instance.is_template_instance());
        assert_eq!(instance.template_of(), Some("getty@.service"));
        assert_eq!(instance.template_parameters(), ["tty3"]);

        assert!(convert_unit_file(&unit_file("plain.service", &[]))
            .template
            .is_none());
    }

    #[test]
    fn convert_unit_file_keeps_template_aliases_on_the_definition() {
        let ir = convert_unit_file(&unit_file("getty@.service", &["autovt@.service"]));
        assert_eq!(ir.aliases, vec!["autovt@.service".to_string()]);
    }

    #[test]
    fn convert_unit_file_reports_no_aliases_of_its_own() {
        let uf = linked_unit_file("lightdm.service", &["display-manager.service"]);
        let ir = convert_unit_file(&uf);
        assert_eq!(ir.id, "lightdm.service");
        assert!(ir.aliases.is_empty());
        assert!(ir.alias_of.is_none());
    }

    #[test]
    fn convert_unit_file_carries_the_enablement_verdict() {
        // `[Install] WantedBy=` is only the enable recipe: it must not be
        // mistaken for an enablement link.
        let mut uf = unit_file("sshd.service", &[]);
        uf.install.wanted_by = ["multi-user.target".to_string()].into_iter().collect();
        assert_eq!(convert_unit_file(&uf).enabled, Some(false));

        uf.enabled = true;
        assert_eq!(convert_unit_file(&uf).enabled, Some(true));
    }

    #[test]
    fn enablement_is_not_shadowed_by_a_higher_priority_copy() {
        // The `/etc` copy wins the definition, but the enablement link sits
        // next to the `/usr/lib` copy: enablement describes the file set as a
        // whole, so the merged record stays enabled.
        let etc = unit_file("foo.service", &[]);
        let mut lib = unit_file("foo.service", &[]);
        lib.enabled = true;
        lib.unit.description = "lower-priority copy".to_string();
        let map = build(&[etc, lib]);

        assert_eq!(map["foo.service"].enabled, Some(true));
        // Shadowing still picks the higher-priority definition.
        assert_eq!(
            map["foo.service"].description.as_deref(),
            Some("desc of foo.service")
        );
    }

    #[test]
    fn unit_file_state_is_carried_into_the_ir() {
        let mut uf = unit_file("foo.service", &[]);
        uf.file_state = Some("enabled-runtime".to_string());
        assert_eq!(
            convert_unit_file(&uf).unit_file_state.as_deref(),
            Some("enabled-runtime")
        );
    }

    #[test]
    fn merged_file_state_prefers_linked_then_enablement_then_definition() {
        fn with_state(name: &str, state: &str) -> UnitFile {
            let mut uf = unit_file(name, &[]);
            uf.file_state = Some(state.to_string());
            uf
        }

        // A `.wants/` copy upgrades the plain definition to enabled.
        let map = build(&[
            with_state("a.service", "disabled"),
            with_state("a.service", "enabled"),
        ]);
        assert_eq!(map["a.service"].unit_file_state.as_deref(), Some("enabled"));

        // A unit-file link describes the winning definition, so it wins over
        // enablement evidence found in a lower-priority copy.
        let map = build(&[
            with_state("b.service", "linked"),
            with_state("b.service", "enabled"),
        ]);
        assert_eq!(map["b.service"].unit_file_state.as_deref(), Some("linked"));

        // Shadowed duplicate definitions do not replace the winning one.
        let map = build(&[
            with_state("c.service", "static"),
            with_state("c.service", "disabled"),
        ]);
        assert_eq!(map["c.service"].unit_file_state.as_deref(), Some("static"));
    }

    #[test]
    fn convert_unit_file_carries_the_service_type() {
        // Type= decides when a start job completes, so it must survive the
        // conversion into the IR instead of being re-inferred downstream.
        let mut uf = unit_file("user@.service", &[]);
        uf.service = Some(sysa::unit::types::ServiceSection {
            service_type: sysa::unit::types::ServiceType::NotifyReload,
            ..Default::default()
        });
        let ir = convert_unit_file(&uf);
        let config = ir.config.expect("service directives");
        assert_eq!(
            config.get("Type").and_then(|v| v.as_str()),
            Some("notify-reload")
        );
    }

    #[test]
    fn convert_unit_file_carries_dbus_bus_name() {
        let mut uf = unit_file("deepin-authenticate.service", &[]);
        uf.service = Some(sysa::unit::types::ServiceSection {
            service_type: sysa::unit::types::ServiceType::Dbus,
            bus_name: "org.deepin.dde.Authenticate1".to_string(),
            ..Default::default()
        });

        let ir = convert_unit_file(&uf);
        let config = ir.config.expect("service directives");
        assert_eq!(config.get("Type").and_then(|v| v.as_str()), Some("dbus"));
        assert_eq!(
            config.get("BusName").and_then(|v| v.as_str()),
            Some("org.deepin.dde.Authenticate1")
        );
    }

    #[test]
    fn path_and_socket_config_survive_finder_serialization() {
        let path = crate::parser::parse_unit(
            "acpid.path",
            "[Path]\nPathExists=/run/acpid.socket\nPathChanged=/var/run/test\nUnit=acpid.service\nMakeDirectory=yes\n",
        )
        .unwrap();
        let socket = crate::parser::parse_unit(
            "systemd-udevd-control.socket",
            "[Socket]\nListenSequentialPacket=@/org/kernel/udev/udevd\nListenNetlink=kobject-uevent 1\n",
        )
        .unwrap();
        for unit in [path, socket] {
            let json = serde_json::to_vec(&convert_unit_file(&unit)).unwrap();
            let ir: UnitIR = serde_json::from_slice(&json).unwrap();
            let config = ir.config.expect("type-specific directives");
            let strings = |key: &str| {
                config
                    .get(key)
                    .and_then(|value| value.as_array())
                    .expect("array directive")
                    .iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
            };
            if ir.id.ends_with(".path") {
                assert_eq!(strings("PathExists"), ["/run/acpid.socket"]);
                assert_eq!(strings("PathChanged"), ["/var/run/test"]);
                assert_eq!(
                    config.get("Unit").and_then(|v| v.as_str()),
                    Some("acpid.service")
                );
                assert_eq!(
                    config.get("MakeDirectory").and_then(|v| v.as_bool()),
                    Some(true)
                );
            } else {
                assert_eq!(
                    strings("ListenSequentialPacket"),
                    ["@/org/kernel/udev/udevd"]
                );
                assert_eq!(strings("ListenNetlink"), ["kobject-uevent 1"]);
            }
        }
    }

    #[test]
    fn alias_record_prefers_a_materialised_link_over_a_declaration() {
        let files = vec![
            linked_unit_file("lightdm.service", &["display-manager.service"]),
            unit_file("ddm.service", &["display-manager.service"]),
        ];
        let map = build(&files);

        let record = map
            .get("display-manager.service")
            .expect("alias record emitted");
        assert_eq!(record.alias_of.as_deref(), Some("lightdm.service"));
        assert!(record.unit_type.is_none());
        assert!(record.config.is_none());
        // The canonical units carry no competing alias list.
        assert!(map["lightdm.service"].aliases.is_empty());
        assert!(map["ddm.service"].aliases.is_empty());
    }

    #[test]
    fn alias_record_uses_discovery_order_between_two_links() {
        // Search paths are scanned in priority order and the loader pushes
        // files as it finds them, so the first link wins.
        let files = vec![
            linked_unit_file("lightdm.service", &["display-manager.service"]),
            linked_unit_file("ddm.service", &["display-manager.service"]),
        ];
        let map = build(&files);
        assert_eq!(
            map["display-manager.service"].alias_of.as_deref(),
            Some("lightdm.service")
        );
    }

    #[test]
    fn a_template_alias_inherited_by_an_instance_is_not_an_alias_record() {
        // A file named `getty@t.service` (typically a symlink to
        // `getty@.service`) inherits `[Install] Alias=autovt@.service`.  That
        // alias names a template, not this instance, so no record is emitted.
        let files = vec![unit_file("getty@t.service", &["autovt@.service"])];
        let map = build(&files);
        assert!(!map.contains_key("autovt@.service"));
    }

    #[test]
    fn install_alias_declaration_alone_becomes_an_alias_record() {
        let files = vec![unit_file("lightdm.service", &["display-manager.service"])];
        let map = build(&files);
        assert_eq!(
            map["display-manager.service"].alias_of.as_deref(),
            Some("lightdm.service")
        );
    }

    #[test]
    fn alias_from_a_shadowed_duplicate_is_ignored() {
        // /etc overrides /usr/lib: the shadowed file's declarations are not
        // part of the loaded unit, so they must not claim a name.
        let files = vec![
            unit_file("lightdm.service", &[]),
            unit_file("lightdm.service", &["display-manager.service"]),
        ];
        let map = build(&files);
        assert_eq!(map.len(), 1);
        assert!(!map.contains_key("display-manager.service"));
    }

    #[test]
    fn every_link_to_one_unit_is_reported() {
        // Two different names point at the same unit; neither may be lost to
        // deduplication (they are not duplicates of the same file).
        let files = vec![
            linked_unit_file("lightdm.service", &["display-manager.service"]),
            linked_unit_file("lightdm.service", &["x-display-manager.service"]),
        ];
        let map = build(&files);
        assert_eq!(
            map["display-manager.service"].alias_of.as_deref(),
            Some("lightdm.service")
        );
        assert_eq!(
            map["x-display-manager.service"].alias_of.as_deref(),
            Some("lightdm.service")
        );
    }

    #[test]
    fn alias_record_never_shadows_a_real_unit() {
        let files = vec![
            linked_unit_file("lightdm.service", &["display-manager.service"]),
            unit_file("display-manager.service", &[]),
        ];
        let map = build(&files);
        let real = map.get("display-manager.service").unwrap();
        assert_eq!(real.id, "display-manager.service");
        assert!(real.alias_of.is_none());
    }
}
