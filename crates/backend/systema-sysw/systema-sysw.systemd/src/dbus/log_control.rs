//! `org.freedesktop.LogControl1` for the bridge.
//!
//! systemd registers this properties-only interface at a fixed path so any
//! client can read and change the logging configuration of one of its
//! services (`systemctl log-level`, journald tooling, tests).  The bridge
//! serves the same three properties, sharing their state with the
//! `org.freedesktop.systemd1.Manager` properties of the same name.
//!
//! `LogLevel` really swaps the active tracing filter.  `LogTarget` only
//! records the request: this process always writes to stderr and its log
//! file, so there is no second sink to redirect to, but the value reads back
//! like systemd's so clients can round-trip it.

use std::sync::RwLock;

use tracing::info;
use zbus::interface;

/// Where systemd registers this interface.
pub const LOG_CONTROL_PATH: &str = "/org/freedesktop/LogControl1";

/// The interface name this module serves.
pub const LOG_CONTROL_INTERFACE: &str = "org.freedesktop.LogControl1";

/// The target reported before any client asks for another one.
const DEFAULT_TARGET: &str = "journal";

/// The target names systemd accepts (`log_target_table`).
const TARGETS: [&str; 9] = [
    "console",
    "console-prefixed",
    "kmsg",
    "journal",
    "journal-or-kmsg",
    "syslog",
    "syslog-or-kmsg",
    "auto",
    "null",
];

/// The target a client last selected; `None` until someone sets one.
static TARGET: RwLock<Option<String>> = RwLock::new(None);

/// The log target a `LogTarget` property reads back.
pub fn log_target() -> String {
    TARGET
        .read()
        .ok()
        .and_then(|target| target.clone())
        .unwrap_or_else(|| DEFAULT_TARGET.to_string())
}

/// Record a `LogTarget` request; the empty string restores the default.
pub fn apply_log_target(target: &str) -> zbus::fdo::Result<()> {
    let name = if target.is_empty() {
        DEFAULT_TARGET
    } else {
        target
    };
    if !TARGETS.contains(&name) {
        return Err(zbus::fdo::Error::InvalidArgs(sysa::l10n::fmt(
            sysa::l10n::t_("Invalid log target '{target}'."),
            &[("target", name)],
        )));
    }
    if let Ok(mut current) = TARGET.write() {
        *current = Some(name.to_string());
    }
    info!("Setting log target to {}.", name);
    Ok(())
}

/// Apply a `LogLevel` request through [`sysa::logging`].
///
/// `restore_on_empty` follows systemd: the manager property treats the empty
/// string as "go back to the level this process started with", while the
/// `LogControl1` property rejects it as an unknown level.
pub fn apply_log_level(level: &str, restore_on_empty: bool) -> zbus::fdo::Result<()> {
    use sysa::logging::SetLogLevelError;

    let result = if level.is_empty() {
        if restore_on_empty {
            sysa::logging::restore_log_level()
        } else {
            Err(SetLogLevelError::UnknownLevel)
        }
    } else {
        sysa::logging::set_log_level(level)
    };

    match result {
        Ok(()) => Ok(()),
        Err(SetLogLevelError::UnknownLevel) => Err(zbus::fdo::Error::InvalidArgs(sysa::l10n::fmt(
            sysa::l10n::t_("Invalid log level '{level}'."),
            &[("level", level)],
        ))),
        Err(SetLogLevelError::NotApplied) => Err(zbus::fdo::Error::Failed(
            sysa::l10n::t_("Logging is not initialized.").to_string(),
        )),
    }
}

/// The `SyslogIdentifier` systemd reports: the process's own short name.
fn syslog_identifier() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "systema-sysw.systemd".to_string())
}

pub struct LogControl1;

#[interface(name = "org.freedesktop.LogControl1")]
impl LogControl1 {
    #[zbus(property)]
    fn log_level(&self) -> String {
        sysa::logging::log_level()
    }

    #[zbus(property)]
    fn set_log_level(&self, level: String) -> zbus::fdo::Result<()> {
        apply_log_level(&level, false)
    }

    #[zbus(property)]
    fn log_target(&self) -> String {
        log_target()
    }

    #[zbus(property)]
    fn set_log_target(&self, target: String) -> zbus::fdo::Result<()> {
        apply_log_target(&target)
    }

    #[zbus(property)]
    fn syslog_identifier(&self) -> String {
        syslog_identifier()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_targets_are_validated_and_restored_like_systemd() {
        assert!(apply_log_target("kmsg").is_ok());
        assert_eq!(log_target(), "kmsg");

        let error = apply_log_target("nowhere").unwrap_err();
        assert!(matches!(error, zbus::fdo::Error::InvalidArgs(_)));
        assert_eq!(log_target(), "kmsg");

        // The empty string restores the default target.
        assert!(apply_log_target("").is_ok());
        assert_eq!(log_target(), DEFAULT_TARGET);
    }

    #[test]
    fn log_levels_are_rejected_when_logging_is_not_running() {
        let error = apply_log_level("nonsense", true).unwrap_err();
        assert!(matches!(error, zbus::fdo::Error::InvalidArgs(_)));
        // Without a subscriber there is nothing to filter.
        let error = apply_log_level("debug", false).unwrap_err();
        assert!(matches!(error, zbus::fdo::Error::Failed(_)));
    }
}
