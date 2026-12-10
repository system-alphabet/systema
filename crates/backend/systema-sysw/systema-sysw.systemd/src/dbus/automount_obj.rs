//! Per-unit `Automount` interface (bridge).

use std::sync::Arc;

use zbus::interface;

use super::BridgeContext;

pub struct AutomountObject {
    pub ctx: Arc<BridgeContext>,
    pub unit_name: String,
}

impl AutomountObject {
    fn snapshot(&self) -> sysa::proto::UnitSnapshot {
        self.ctx
            .mirror
            .read()
            .get(&self.unit_name)
            .cloned()
            .unwrap_or_default()
    }
}

#[interface(name = "org.freedesktop.systemd1.Automount")]
impl AutomountObject {
    #[zbus(property)]
    fn where_(&self) -> String {
        self.snapshot().automount_where
    }

    #[zbus(property)]
    fn extra_options(&self) -> String {
        self.snapshot().automount_extra_options
    }

    #[zbus(property)]
    fn directory_mode(&self) -> u32 {
        self.snapshot().automount_directory_mode
    }

    #[zbus(property)]
    fn result(&self) -> String {
        let snapshot = self.snapshot();
        if let Some(result) = snapshot.extensions.get("automount_result") {
            return result.clone();
        }
        if snapshot.active_state == "failed" || snapshot.extensions.contains_key("last_error") {
            "resources".to_string()
        } else {
            "success".to_string()
        }
    }

    #[zbus(property, name = "TimeoutIdleUSec")]
    fn timeout_idle_u_sec(&self) -> u64 {
        self.snapshot()
            .automount_timeout_idle_sec
            .saturating_mul(1_000_000)
    }
}
