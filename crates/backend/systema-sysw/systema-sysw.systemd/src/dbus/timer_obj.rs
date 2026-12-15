//! Per-unit `Timer` interface (bridge).
//!
//! `systemctl list-timers` reads these members with fatally-checked
//! `Properties.Get` calls.  The schedule comes from the timer worker through
//! `UnitStatus.timer_next_elapse` / `timer_last_trigger`; a timer that is not
//! scheduled reports systemd's `USEC_INFINITY` / `0` defaults.

use std::sync::Arc;

use zbus::interface;

use super::BridgeContext;
use sysa::unit::projection::UnitData;

pub struct TimerObject {
    pub ctx: Arc<BridgeContext>,
    pub unit_name: String,
}

#[interface(name = "org.freedesktop.systemd1.Timer")]
impl TimerObject {
    /// Unit this timer activates (systemd `Activates=`).
    #[zbus(property)]
    fn unit(&self) -> String {
        self.unit_data().activates()
    }

    #[zbus(property)]
    fn next_elapse_u_sec_realtime(&self) -> u64 {
        let next = self.unit_data().timer_next_elapse();
        if next == 0 {
            u64::MAX
        } else {
            next
        }
    }

    #[zbus(property)]
    fn next_elapse_u_sec_monotonic(&self) -> u64 {
        u64::MAX
    }

    #[zbus(property)]
    fn last_trigger_u_sec(&self) -> u64 {
        self.unit_data().timer_last_trigger()
    }

    #[zbus(property)]
    fn last_trigger_u_sec_monotonic(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn result(&self) -> String {
        "success".to_string()
    }
}

impl TimerObject {
    fn unit_data(&self) -> UnitData {
        self.ctx
            .mirror
            .read()
            .get(&self.unit_name)
            .cloned()
            .unwrap_or_default()
    }
}
