//! Offline `--bus-introspect` support.
//!
//! systemd's `--bus-introspect` reads its compiled-in vtable registrations
//! instead of connecting to a bus.  The bridge has no equivalent registry, so
//! this module builds temporary interface instances and asks zbus for their
//! introspection XML, then wraps that XML in systemd's document and default
//! interfaces.  The output is suitable for
//! `fork-utils/generate-dbus-api.py`.

use std::fmt::Write as _;
use std::sync::Arc;

use anyhow::{bail, Result};
use zbus::object_server::Interface;

use super::automount_obj::AutomountObject;
use super::device_obj::DeviceObject;
use super::job_obj::JobObject;
use super::log_control::{LogControl1, LOG_CONTROL_INTERFACE, LOG_CONTROL_PATH};
use super::manager::ManagerInterface;
use super::mount_obj::MountObject;
use super::path_obj::PathObject;
use super::scope_obj::ScopeObject;
use super::service_obj::ServiceObject;
use super::slice_obj::SliceObject;
use super::socket_obj::SocketObject;
use super::target_obj::TargetObject;
use super::timer_obj::TimerObject;
use super::unit_obj::UnitObject;
use super::BridgeContext;
use crate::mirror::UnitMirror;
use crate::service_install::ServiceInstallFallback;
use systema_sysw_common::ControlClient;

const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const JOB_PATH: &str = "/org/freedesktop/systemd1/job";
const UNIT_PATH: &str = "/org/freedesktop/systemd1/unit";
const MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";
const JOB_INTERFACE: &str = "org.freedesktop.systemd1.Job";
const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";

const UNIT_TYPE_INTERFACES: &[&str] = &[
    "org.freedesktop.systemd1.Automount",
    "org.freedesktop.systemd1.Device",
    "org.freedesktop.systemd1.Mount",
    "org.freedesktop.systemd1.Path",
    "org.freedesktop.systemd1.Scope",
    "org.freedesktop.systemd1.Service",
    "org.freedesktop.systemd1.Slice",
    "org.freedesktop.systemd1.Socket",
    "org.freedesktop.systemd1.Target",
    "org.freedesktop.systemd1.Timer",
];

const DOCTYPE: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"https://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
"#;

/// The interfaces systemd writes for every object before its own interfaces.
const DEFAULT_INTERFACES: &str = r#" <interface name="org.freedesktop.DBus.Peer">
  <method name="Ping"/>
  <method name="GetMachineId">
   <arg type="s" name="machine_uuid" direction="out"/>
  </method>
 </interface>
 <interface name="org.freedesktop.DBus.Introspectable">
  <method name="Introspect">
   <arg name="xml_data" type="s" direction="out"/>
  </method>
 </interface>
 <interface name="org.freedesktop.DBus.Properties">
  <method name="Get">
   <arg name="interface_name" direction="in" type="s"/>
   <arg name="property_name" direction="in" type="s"/>
   <arg name="value" direction="out" type="v"/>
  </method>
  <method name="GetAll">
   <arg name="interface_name" direction="in" type="s"/>
   <arg name="props" direction="out" type="a{sv}"/>
  </method>
  <method name="Set">
   <arg name="interface_name" direction="in" type="s"/>
   <arg name="property_name" direction="in" type="s"/>
   <arg name="value" direction="in" type="v"/>
  </method>
  <signal name="PropertiesChanged">
   <arg type="s" name="interface_name"/>
   <arg type="a{sv}" name="changed_properties"/>
   <arg type="as" name="invalidated_properties"/>
  </signal>
 </interface>
"#;

/// Print introspection data for `pattern`, which is either `list`, an object
/// path, or an interface name.
pub fn write(pattern: &str) -> Result<()> {
    print!("{}", render(pattern)?);
    Ok(())
}

fn render(pattern: &str) -> Result<String> {
    if pattern == "list" {
        return Ok(render_list());
    }

    let (path, interfaces) = resolve(pattern)?;
    let ctx = dummy_context();
    let mut xml = String::new();
    xml.push_str(DOCTYPE);
    xml.push_str(DEFAULT_INTERFACES);

    for name in interfaces {
        let mut raw = String::new();
        interface_for(name, &ctx).introspect_to_writer(&mut raw, 0);
        xml.push_str(&reindent(&strip_doc_comments(&raw), 1));
    }

    if path == MANAGER_PATH {
        xml.push_str(" <node name=\"job\"/>\n <node name=\"unit\"/>\n");
    }
    xml.push_str("</node>\n");

    Ok(xml)
}

fn render_list() -> String {
    let mut out = String::new();
    writeln!(out, "{MANAGER_PATH}\t{MANAGER_INTERFACE}").unwrap();
    writeln!(out, "{JOB_PATH}\t{JOB_INTERFACE}").unwrap();
    writeln!(out, "{UNIT_PATH}\t{UNIT_INTERFACE}").unwrap();
    for interface in UNIT_TYPE_INTERFACES {
        writeln!(out, "{UNIT_PATH}\t{interface}").unwrap();
    }
    writeln!(out, "{LOG_CONTROL_PATH}\t{LOG_CONTROL_INTERFACE}").unwrap();
    out
}

/// Resolve a path or interface name to the interfaces systemd would print.
///
/// For a unit-type interface, systemd prints the non-fallback `Unit`
/// interface first and then the requested type interface.
fn resolve(pattern: &str) -> Result<(&'static str, Vec<&'static str>)> {
    if pattern == MANAGER_PATH || pattern == MANAGER_INTERFACE {
        return Ok((MANAGER_PATH, vec![MANAGER_INTERFACE]));
    }
    if pattern == JOB_PATH || pattern == JOB_INTERFACE {
        return Ok((JOB_PATH, vec![JOB_INTERFACE]));
    }
    if pattern == UNIT_PATH || pattern == UNIT_INTERFACE {
        return Ok((UNIT_PATH, vec![UNIT_INTERFACE]));
    }
    if let Some(interface) = UNIT_TYPE_INTERFACES.iter().find(|name| **name == pattern) {
        return Ok((UNIT_PATH, vec![UNIT_INTERFACE, interface]));
    }
    if pattern == LOG_CONTROL_PATH || pattern == LOG_CONTROL_INTERFACE {
        return Ok((LOG_CONTROL_PATH, vec![LOG_CONTROL_INTERFACE]));
    }

    let kind = if zbus::names::InterfaceName::try_from(pattern).is_ok() {
        sysa::l10n::t_("Interface")
    } else {
        sysa::l10n::t_("Object path")
    };
    bail!(sysa::l10n::fmt(
        sysa::l10n::t_("{kind} {pattern} not found"),
        &[("kind", &kind), ("pattern", pattern)],
    ))
}

/// Build the minimum context the interface structs need.  Introspection only
/// reads the generated XML, so none of this is ever used for an RPC.
fn dummy_context() -> Arc<BridgeContext> {
    let mirror = Arc::new(parking_lot::RwLock::new(UnitMirror::new()));
    let client = Arc::new(ControlClient::detached("systemd-introspect"));
    BridgeContext::new(mirror, client, None, ServiceInstallFallback::Auto)
}

fn interface_for(name: &str, ctx: &Arc<BridgeContext>) -> Box<dyn Interface> {
    let unit_name = "introspect.service".to_string();
    match name {
        MANAGER_INTERFACE => Box::new(ManagerInterface::new(ctx.clone())),
        UNIT_INTERFACE => Box::new(UnitObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        JOB_INTERFACE => Box::new(JobObject {
            ctx: ctx.clone(),
            job_id: 0,
        }),
        "org.freedesktop.systemd1.Automount" => Box::new(AutomountObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        "org.freedesktop.systemd1.Device" => Box::new(DeviceObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        "org.freedesktop.systemd1.Mount" => Box::new(MountObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        "org.freedesktop.systemd1.Path" => Box::new(PathObject),
        "org.freedesktop.systemd1.Scope" => Box::new(ScopeObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        "org.freedesktop.systemd1.Service" => Box::new(ServiceObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        "org.freedesktop.systemd1.Slice" => Box::new(SliceObject { unit_name }),
        "org.freedesktop.systemd1.Socket" => Box::new(SocketObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        "org.freedesktop.systemd1.Target" => Box::new(TargetObject),
        LOG_CONTROL_INTERFACE => Box::new(LogControl1),
        "org.freedesktop.systemd1.Timer" => Box::new(TimerObject {
            ctx: ctx.clone(),
            unit_name,
        }),
        // `resolve()` only returns names handled above.
        _ => unreachable!("unknown interface {name}"),
    }
}

/// Re-indent a zbus interface fragment with one space per nesting level, the
/// style systemd's `introspect_write_interface()` uses.
fn reindent(xml: &str, base: usize) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut depth = base;
    for line in xml.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("</") {
            depth = depth.saturating_sub(1);
        }
        out.push_str(&" ".repeat(depth));
        out.push_str(line);
        out.push('\n');
        if line.starts_with('<')
            && !line.starts_with("</")
            && !line.starts_with("<!")
            && !line.ends_with("/>")
        {
            depth += 1;
        }
    }
    out
}

/// zbus includes Rust doc comments in its XML.  systemd's output has none, and
/// the API generator does not need them.
fn strip_doc_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut in_comment = false;
    for line in xml.lines() {
        let trimmed = line.trim_start();
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_has_one_tab_separated_pair_per_interface() {
        let list = render_list();
        let lines: Vec<&str> = list.lines().collect();
        assert_eq!(lines.len(), 4 + UNIT_TYPE_INTERFACES.len());
        assert_eq!(
            lines[0],
            "/org/freedesktop/systemd1\torg.freedesktop.systemd1.Manager"
        );
        assert_eq!(
            lines[1],
            "/org/freedesktop/systemd1/job\torg.freedesktop.systemd1.Job"
        );
        assert_eq!(
            lines[2],
            "/org/freedesktop/systemd1/unit\torg.freedesktop.systemd1.Unit"
        );
        for line in &lines[..lines.len() - 1] {
            let (path, interface) = line.split_once('\t').unwrap();
            assert!(path.starts_with("/org/freedesktop/systemd1"));
            assert!(interface.starts_with("org.freedesktop.systemd1."));
        }
        assert_eq!(
            *lines.last().unwrap(),
            "/org/freedesktop/LogControl1\torg.freedesktop.LogControl1"
        );
    }

    #[test]
    fn unit_type_requests_include_unit_first() {
        let xml = render("org.freedesktop.systemd1.Service").unwrap();
        let unit = xml.find("<interface name=\"org.freedesktop.systemd1.Unit\">");
        let service = xml.find("<interface name=\"org.freedesktop.systemd1.Service\">");
        assert!(unit.is_some());
        assert!(service.is_some());
        assert!(unit < service);
        assert!(xml.contains("<interface name=\"org.freedesktop.DBus.Peer\">"));
        assert!(xml.contains("<interface name=\"org.freedesktop.DBus.Introspectable\">"));
        assert!(xml.contains("<interface name=\"org.freedesktop.DBus.Properties\">"));
    }

    #[test]
    fn manager_output_has_the_unit_child_node() {
        let xml = render(MANAGER_PATH).unwrap();
        assert!(xml.starts_with("<!DOCTYPE node PUBLIC"));
        assert!(xml.contains(" <node name=\"job\"/>"));
        assert!(xml.contains(" <node name=\"unit\"/>"));
        assert!(xml.contains("<interface name=\"org.freedesktop.systemd1.Manager\">"));
        for method in [
            "GetJob",
            "GetJobAfter",
            "GetJobBefore",
            "CancelJob",
            "ClearJobs",
            "EnqueueMarkedJobs",
            "GetUnitByPID",
            "GetUnitByPIDFD",
            "GetUnitByInvocationID",
        ] {
            assert!(
                xml.contains(&format!("<method name=\"{method}\">")),
                "manager exposes {method}"
            );
        }
        assert!(!xml.contains("<!--"));
    }

    #[test]
    fn job_interface_exposes_cancel_and_ordering_methods() {
        let xml = render(JOB_INTERFACE).unwrap();
        for method in ["Cancel", "GetAfter", "GetBefore"] {
            assert!(
                xml.contains(&format!("<method name=\"{method}\">")),
                "job exposes {method}"
            );
        }
    }

    #[test]
    fn unit_interface_exposes_its_lifecycle_methods() {
        let xml = render(UNIT_INTERFACE).unwrap();
        for method in [
            "Start",
            "Stop",
            "Reload",
            "Restart",
            "TryRestart",
            "ReloadOrRestart",
            "ReloadOrTryRestart",
            "EnqueueJob",
            "Kill",
            "KillSubgroup",
            "SetProperties",
            "Ref",
            "Unref",
            "ResetFailed",
        ] {
            assert!(
                xml.contains(&format!("<method name=\"{method}\">")),
                "unit exposes {method}"
            );
        }
        // systemd names the job return value, not `ret`/`arg0`.
        assert!(xml.contains("<arg name=\"job\" type=\"o\" direction=\"out\"/>"));
    }

    #[test]
    fn interface_members_use_one_space_per_level() {
        let xml = render("org.freedesktop.systemd1.Service").unwrap();
        assert!(xml.contains("\n  <property name=\"BusName\" type=\"s\" access=\"read\"/>"));
        assert!(!xml.contains("\n   <property"));
    }

    #[test]
    fn manager_exposes_systemds_writable_properties() {
        let xml = render(MANAGER_PATH).unwrap();
        for (property, ty) in [
            ("LogLevel", "s"),
            ("LogTarget", "s"),
            ("RuntimeWatchdogUSec", "t"),
            ("RebootWatchdogUSec", "t"),
            ("KExecWatchdogUSec", "t"),
            ("ServiceWatchdogs", "b"),
        ] {
            let declared =
                format!("<property name=\"{property}\" type=\"{ty}\" access=\"readwrite\"/>");
            assert!(xml.contains(&declared), "{property} is writable");
        }
        // Everything else stays read-only, as systemd declares it.
        assert!(xml.contains("<property name=\"NNames\" type=\"u\" access=\"read\"/>"));
    }

    #[test]
    fn log_control_properties_match_systemd() {
        let xml = render(LOG_CONTROL_PATH).unwrap();
        assert!(xml.contains("<interface name=\"org.freedesktop.LogControl1\">"));
        assert!(xml.contains("<property name=\"LogLevel\" type=\"s\" access=\"readwrite\"/>"));
        assert!(xml.contains("<property name=\"LogTarget\" type=\"s\" access=\"readwrite\"/>"));
        assert!(xml.contains("<property name=\"SyslogIdentifier\" type=\"s\" access=\"read\"/>"));
        // The interface is properties-only.
        let start = xml
            .find("<interface name=\"org.freedesktop.LogControl1\">")
            .unwrap();
        let block = &xml[start..];
        assert!(!block[..block.find("</interface>").unwrap()].contains("<method"));
    }

    #[test]
    fn unknown_pattern_is_an_error() {
        let error = render("org.example.Nope").unwrap_err().to_string();
        assert!(error.contains("org.example.Nope"));
        assert!(error.contains("not found"));
    }
}
