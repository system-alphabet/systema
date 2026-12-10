//! Per-unit `Target` interface (bridge).
//!
//! systemd's Target interface has no members of its own; the marker still has
//! to exist so clients can see the unit's type through introspection.

use zbus::interface;

pub struct TargetObject;

#[interface(name = "org.freedesktop.systemd1.Target")]
impl TargetObject {}
