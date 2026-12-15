//! Per-unit `Automount` interface (bridge).

use std::sync::Arc;

use zbus::interface;

use super::BridgeContext;
use sysa::unit::projection::UnitData;

pub struct AutomountObject {
    pub ctx: Arc<BridgeContext>,
    pub unit_name: String,
}

impl AutomountObject {
    fn unit(&self) -> UnitData {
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
        self.unit().automount_where()
    }

    #[zbus(property)]
    fn extra_options(&self) -> String {
        self.unit().automount_extra_options()
    }

    #[zbus(property)]
    fn directory_mode(&self) -> u32 {
        self.unit().automount_directory_mode()
    }

    #[zbus(property)]
    fn result(&self) -> String {
        let unit = self.unit();
        if let Some(result) = unit.extensions().get("automount_result") {
            return result.clone();
        }
        if unit.active_state() == "failed" || unit.extensions().contains_key("last_error") {
            "resources".to_string()
        } else {
            "success".to_string()
        }
    }

    #[zbus(property, name = "TimeoutIdleUSec")]
    fn timeout_idle_u_sec(&self) -> u64 {
        self.unit()
            .automount_timeout_idle_sec()
            .saturating_mul(1_000_000)
    }
}
