//! Per-unit `Device` interface (bridge).

use std::sync::Arc;

use zbus::interface;

use super::BridgeContext;
use sysa::unit::projection::UnitData;

pub struct DeviceObject {
    pub ctx: Arc<BridgeContext>,
    pub unit_name: String,
}

impl DeviceObject {
    fn unit(&self) -> UnitData {
        self.ctx
            .mirror
            .read()
            .get(&self.unit_name)
            .cloned()
            .unwrap_or_default()
    }
}

#[interface(name = "org.freedesktop.systemd1.Device")]
impl DeviceObject {
    #[zbus(property, name = "SysFSPath")]
    fn sys_fs_path(&self) -> String {
        let unit = self.unit();
        unit.extensions()
            .get("sysfs_path")
            .filter(|path| !path.is_empty())
            .cloned()
            .unwrap_or_else(|| unit.device_sysfs_path())
    }
}
