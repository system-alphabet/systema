//! D-Bus server for the System Wrapper systemd bridge.
//!
//! Implements `org.freedesktop.systemd1` exactly like System A's in-process
//! D-Bus layer did, but reading all state from the local [`UnitMirror`]
//! (populated via the control-port bus) and translating every mutation to a
//! `manager.*` control RPC.  The bridge never touches System A's allocator.

pub mod activator;
pub mod automount_obj;
pub mod device_obj;
pub mod introspect;
pub mod job_obj;
pub mod log_control;
pub mod manager;
pub mod mount_obj;
pub mod path_obj;
pub mod properties;
pub mod scope_obj;
pub mod service_obj;
pub mod slice_obj;
pub mod socket_obj;
pub mod target_obj;
pub mod timer_obj;
pub mod unit_obj;

use std::sync::Arc;
use std::time::Duration;

use once_cell::sync::OnceCell;
use tracing::{debug, info, warn};
use zbus::connection::Builder;

/// Budget for connecting to the bus — the system bus by default, the
/// `--bus-address` target when the launcher passes one.
///
/// At boot the system bus (`dbus.service`) is on-demand: the socket exists
/// (bound by the socket-activation layer) but no daemon accepts yet.  zbus's
/// `connect()` succeeds against the listening backlog and then blocks in the
/// SASL handshake forever — with no timeout a missing bus would stall the
/// reconnect loop in `main`, so the bridge would never claim
/// `org.freedesktop.systemd1`.
const BUS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Budget for *waiting* for the bus socket to appear at all.
///
/// Early boot may launch the bridge before `dbus.service`: the system bus
/// socket does not exist yet, so connecting fails immediately with ENOENT
/// and the whole bridge session would be torn down and re-primed once per
/// second until the bus arrives.  Retrying the connect inside this function
/// instead keeps the control session and the primed mirror stable.
const BUS_WAIT_TOTAL: Duration = Duration::from_secs(30);
const BUS_WAIT_STEP: Duration = Duration::from_millis(500);

use systema_sysw_common::ControlClient;

use crate::mirror::MirrorHandle;

/// The well-known D-Bus bus name we claim.
pub const BUS_NAME: &str = "org.freedesktop.systemd1";

/// Everything a bridge object needs to serve a call without allocator
/// access: the mirror plus the control-port client for mutations.
pub struct BridgeContext {
    pub mirror: MirrorHandle,
    pub client: Arc<ControlClient>,
    pub conn: Arc<OnceCell<zbus::Connection>>,
    /// The bus to serve on: `--bus-address` when the launcher passes one,
    /// zbus's system-bus default otherwise (plan 备注 11).
    pub bus_address: Option<zbus::Address>,
    /// How enable/disable/mask/... reach the unit-file set.
    pub install_fallback: crate::service_install::ServiceInstallFallback,
}

impl BridgeContext {
    pub fn new(
        mirror: MirrorHandle,
        client: Arc<ControlClient>,
        bus_address: Option<zbus::Address>,
        install_fallback: crate::service_install::ServiceInstallFallback,
    ) -> Arc<Self> {
        Arc::new(Self {
            mirror,
            client,
            conn: Arc::new(OnceCell::new()),
            bus_address,
            install_fallback,
        })
    }
}

/// The builder for this bridge's bus — the explicit `--bus-address` if one
/// was given, zbus's system-bus default otherwise (the system domain never
/// passes one, so its behavior is unchanged byte-for-byte).
fn bus_builder(ctx: &BridgeContext) -> zbus::Result<Builder<'static>> {
    match &ctx.bus_address {
        Some(addr) => Ok(Builder::address(addr.clone())),
        None => Ok(Builder::system()),
    }
}

/// The D-Bus connection, if the server has finished booting.
pub(super) fn connection(ctx: &BridgeContext) -> Option<&zbus::Connection> {
    ctx.conn.get()
}

/// Register the per-unit D-Bus object (and its type-specific interface) for
/// `unit_name` on the connection's object server.  Idempotent: re-registering
/// an already registered interface is a no-op, and the wiring is re-attempted
/// so type interfaces can be added once a snapshot (with `kind`) arrives.
pub async fn register_unit_object(
    conn: &zbus::Connection,
    ctx: &Arc<BridgeContext>,
    unit_name: &str,
) {
    let kind = ctx
        .mirror
        .read()
        .get(unit_name)
        .map(|unit| unit.kind().to_string())
        .unwrap_or_default();
    let path = manager::unit_object_path(unit_name);

    let unit = unit_obj::UnitObject {
        ctx: ctx.clone(),
        unit_name: unit_name.to_string(),
    };
    if let Err(e) = conn.object_server().at(path.clone(), unit).await {
        warn!("Failed to register Unit interface for {}: {}", unit_name, e);
    }

    match kind.as_str() {
        "service" => {
            let obj = service_obj::ServiceObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Service interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "socket" => {
            let obj = socket_obj::SocketObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Socket interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "slice" => {
            let obj = slice_obj::SliceObject {
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Slice interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "scope" => {
            let obj = scope_obj::ScopeObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Scope interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "mount" => {
            let obj = mount_obj::MountObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Mount interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "automount" => {
            let obj = automount_obj::AutomountObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Automount interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "device" => {
            let obj = device_obj::DeviceObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Device interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "target" => {
            let obj = target_obj::TargetObject;
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Target interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "timer" => {
            let obj = timer_obj::TimerObject {
                ctx: ctx.clone(),
                unit_name: unit_name.to_string(),
            };
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!(
                    "Failed to register Timer interface for {}: {}",
                    unit_name, e
                );
            }
        }
        "path" => {
            let obj = path_obj::PathObject;
            if let Err(e) = conn.object_server().at(path.clone(), obj).await {
                warn!("Failed to register Path interface for {}: {}", unit_name, e);
            }
        }
        _ => {}
    }

    // Replace zbus's built-in Properties with our empty-GetAll-accepting
    // implementation (systemd extension), after all other interfaces are up.
    let custom_props = properties::Properties {
        ctx: ctx.clone(),
        unit_name: unit_name.to_string(),
    };
    if let Err(e) = conn
        .object_server()
        .remove::<zbus::fdo::Properties, _>(path.clone())
        .await
    {
        warn!(
            "Failed to remove default Properties for {}: {}",
            unit_name, e
        );
    }
    if let Err(e) = conn.object_server().at(path, custom_props).await {
        warn!(
            "Failed to register custom Properties for {}: {}",
            unit_name, e
        );
    }

    info!("Registered D-Bus unit object for {}", unit_name);
}

/// Retry the bus connect inside one bridge session until the bus socket
/// exists (bounded by [`BUS_WAIT_TOTAL`]) — early boot may start the bridge
/// before `dbus.service`, and failing here would tear down the control
/// session and re-prime the mirror once per second.
async fn probe_bus(ctx: &Arc<BridgeContext>) -> zbus::Result<zbus::Connection> {
    let deadline = std::time::Instant::now() + BUS_WAIT_TOTAL;
    loop {
        let fut = bus_builder(ctx)?.build();
        let connected = match tokio::time::timeout(BUS_CONNECT_TIMEOUT, fut).await {
            Ok(res) => res,
            Err(_) => Err(zbus::Error::Handshake(
                sysa::l10n::t_("timed out connecting to the bus").to_string(),
            )),
        };
        match connected {
            Ok(conn) => return Ok(conn),
            Err(e) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(e);
                }
                debug!("bus not ready yet ({e}); keep waiting ({remaining:.1?} left)");
                tokio::time::sleep(BUS_WAIT_STEP).await;
            }
        }
    }
}

/// Build the D-Bus connection: claim `org.freedesktop.systemd1`, serve the
/// Manager and its custom Properties interface, then register per-unit
/// objects for every unit currently in the mirror.
pub async fn run_dbus(ctx: &Arc<BridgeContext>) -> zbus::Result<zbus::Connection> {
    // Safety check: verify no other process already owns our bus name, so we
    // never conflict with a real systemd init.
    {
        let probe = probe_bus(ctx).await?;
        let has_owner: bool = probe
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(BUS_NAME,),
            )
            .await?
            .body()
            .deserialize()?;
        if has_owner {
            warn!(
                "D-Bus name '{BUS_NAME}' is already owned by another process. Refusing to run to avoid conflicting with an existing init system."
            );
            drop(probe);
            // Emit the refusal as a real failure instead of silently falling
            // through and colliding with the existing owner anyway.
            return Err(zbus::Error::Handshake(format!(
                "D-Bus name '{BUS_NAME}' is already owned"
            )));
        }
    }

    let manager = manager::ManagerInterface::new(ctx.clone());

    let conn = tokio::time::timeout(
        BUS_CONNECT_TIMEOUT,
        bus_builder(ctx)?
            .name(BUS_NAME)
            .serve_at("/org/freedesktop/systemd1", manager)
            .build(),
    )
    .await
    .map_err(|_| {
        zbus::Error::Handshake(sysa::l10n::t_("timed out connecting to the bus").to_string())
    })??;

    // systemd serves `org.freedesktop.LogControl1` on its own path; clients
    // (`systemctl log-level`, tests) look it up there, not on the manager.
    if let Err(e) = conn
        .object_server()
        .at(log_control::LOG_CONTROL_PATH, log_control::LogControl1)
        .await
    {
        warn!("Failed to register org.freedesktop.LogControl1: {}", e);
    }

    // Replace zbus's built-in org.freedesktop.DBus.Properties on the manager
    // with our systemd-flavoured custom implementation.
    if let Err(e) = conn
        .object_server()
        .remove::<zbus::fdo::Properties, _>("/org/freedesktop/systemd1")
        .await
    {
        warn!(
            "Failed to remove default Properties interface from manager: {}",
            e
        );
    }
    let props = properties::ManagerProperties { ctx: ctx.clone() };
    match conn
        .object_server()
        .at("/org/freedesktop/systemd1", props)
        .await
    {
        Ok(_) => {}
        Err(e) => {
            warn!("Failed to register custom Properties on manager: {}", e);
        }
    }

    // `systemctl status` computes a unit's object path client-side and calls
    // `Properties.GetAll` without a prior `GetUnit`.  Units that have no
    // object yet (template instances such as `modprobe@ntfs.service`, or units
    // that appeared after startup) would otherwise get `UnknownObject`; the
    // fallback materializes them on demand and answers the property calls.
    //
    // zbus installs its built-in `Properties` (plus `Peer`/`Introspectable`)
    // on every node, and `at_fallback` refuses a name that already exists, so
    // the prefix node must exist with the built-in `Properties` removed
    // first.  The marker interface only materialises that node; it must stay,
    // because removing it prunes the node and the fallback with it.
    let unit_prefix = "/org/freedesktop/systemd1/unit";
    let props_name =
        zbus::names::InterfaceName::from_static_str_unchecked("org.freedesktop.DBus.Properties");
    if let Err(e) = conn
        .object_server()
        .at(unit_prefix, properties::UnitPathMarker)
        .await
    {
        warn!("Failed to create unit path node: {}", e);
    }
    if let Err(e) = conn
        .object_server()
        .remove_named(unit_prefix, props_name)
        .await
    {
        warn!(
            "Failed to remove default Properties from the unit path node: {}",
            e
        );
    }
    let fallback = properties::FallbackProperties { ctx: ctx.clone() };
    match conn
        .object_server()
        .at_fallback(unit_prefix, fallback)
        .await
    {
        Ok(None) => {}
        Ok(Some(_)) => warn!("Unit Properties fallback is already registered"),
        Err(e) => warn!("Failed to register unit Properties fallback: {}", e),
    }

    let _ = ctx.conn.set(conn.clone());
    info!("System Wrapper D-Bus server running");

    // Register per-unit objects for all units already mirrored.
    let initial: Vec<String> = {
        let mirror = ctx.mirror.read();
        mirror.names()
    };
    for unit_name in initial {
        register_unit_object(&conn, ctx, &unit_name).await;
    }

    let initial_jobs: Vec<u64> = {
        let mirror = ctx.mirror.read();
        mirror.running_jobs().iter().map(|job| job.job_id).collect()
    };
    for job_id in initial_jobs {
        register_job_object(&conn, ctx, job_id).await;
    }

    Ok(conn)
}

/// Register the `org.freedesktop.systemd1.Job` object for a running job.
pub async fn register_job_object(conn: &zbus::Connection, ctx: &Arc<BridgeContext>, job_id: u64) {
    let path = manager::job_object_path(job_id);
    let job = job_obj::JobObject {
        ctx: ctx.clone(),
        job_id,
    };
    if let Err(error) = conn.object_server().at(path.clone(), job).await {
        // The object can already exist after a duplicate JobNew event.
        debug!("Failed to register Job object {path}: {error}");
    }
}

/// Remove a completed job's D-Bus object.
pub async fn unregister_job_object(conn: &zbus::Connection, job_id: u64) {
    let path = manager::job_object_path(job_id);
    if let Err(error) = conn
        .object_server()
        .remove::<job_obj::JobObject, _>(path.clone())
        .await
    {
        debug!("Failed to remove Job object {path}: {error}");
    }
}

/// Best-effort helper: resolve a possibly-alias unit name to its canonical
/// mirror name.  When the name is unknown to the mirror, ask System A for the
/// (alias-resolved) view and upsert it, falling back to the input name
/// unchanged if the server cannot resolve it.
pub async fn resolve_canonical(ctx: &BridgeContext, name: &str) -> String {
    if let Some(unit) = ctx.mirror.read().get(name) {
        return unit.name().to_string();
    }
    match systema_sysw_common::calls::unit_view(&ctx.client, name).await {
        Ok(view) => {
            let resolved = sysa::unit::projection::UnitData::from_view(&view)
                .map(|unit| unit.name().to_string())
                .unwrap_or_else(|| name.to_string());
            ctx.mirror.write().upsert(view);
            resolved
        }
        Err(_) => name.to_string(),
    }
}

/// Ensure a per-unit D-Bus object is registered, registering it if needed.
/// Units appear in the mirror either via the initial seed, the `unit.new`
/// events, or after an RPC loaded them; this closes the small window between
/// the RPC reply and the event loop.
pub async fn ensure_unit_object(ctx: &Arc<BridgeContext>, name: &str) {
    let Some(conn) = connection(ctx) else {
        return;
    };
    let canonical = resolve_canonical(ctx, name).await;
    register_unit_object(conn, ctx, &canonical).await;
}

/// Convenience: borrow a decoded unit view from the mirror.
pub fn unit_of(ctx: &BridgeContext, name: &str) -> Option<sysa::unit::projection::UnitData> {
    ctx.mirror.read().get(name).cloned()
}
