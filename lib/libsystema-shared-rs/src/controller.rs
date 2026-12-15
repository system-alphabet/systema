//! The unit status model and the controller trait every worker implements.
//!
//! Both live on the worker-facing side of the split: `UnitStatus` is the
//! model every `status` reply and state update carries, and `UnitController`
//! is the ops table the IPC loop dispatches to.  The protobuf conversion
//! helpers come with the model, so a worker never needs the server crate.

use std::collections::HashMap;

use anyhow::Context;

use crate::error_code::{ErrorCode, SysError};

/// Decode a `UnitConfig` from its protobuf-encoded bytes.
pub fn decode_unit_config(bytes: &[u8]) -> anyhow::Result<crate::proto::UnitConfig> {
    use prost::Message;
    crate::proto::UnitConfig::decode(bytes)
        .context(SysError::new(ErrorCode::UnitConfigDecodeFailed))
}

/// Standardised runtime status of a unit, returned by `status()`.
#[derive(Debug, Clone, Default)]
pub struct UnitStatus {
    pub unit_name: String,
    pub active_state: String,
    pub sub_state: String,
    pub main_pid: u32,
    pub invocation_id: String,
    pub extensions: HashMap<String, String>,
}

impl UnitStatus {
    /// Build a UnitStatus from a protobuf `UnitStatus` message.
    pub fn from_proto(proto: crate::proto::UnitStatus) -> Self {
        UnitStatus {
            unit_name: proto.unit_name,
            active_state: proto.active_state,
            sub_state: proto.sub_state,
            main_pid: proto.main_pid,
            invocation_id: proto.invocation_id,
            extensions: proto.extensions,
        }
    }

    /// Convert into a protobuf `UnitStatus` message.
    ///
    /// The extended runtime fields (load state, pids, metrics, ...) are
    /// populated by System A's control plane and stay at their defaults for
    /// worker-reported status.
    pub fn into_proto(self) -> crate::proto::UnitStatus {
        crate::proto::UnitStatus {
            unit_name: self.unit_name,
            active_state: self.active_state,
            sub_state: self.sub_state,
            main_pid: self.main_pid,
            invocation_id: self.invocation_id,
            extensions: self.extensions,
            ..Default::default()
        }
    }

    /// Serialize to protobuf bytes.
    pub fn encode_to_vec(&self) -> Vec<u8> {
        use prost::Message;
        let proto = self.clone().into_proto();
        let mut buf = bytes::BytesMut::new();
        if proto.encode(&mut buf).is_ok() {
            buf.to_vec()
        } else {
            Vec::new()
        }
    }

    /// Deserialize from protobuf bytes.
    pub fn decode_from(bytes: &[u8]) -> Option<Self> {
        use prost::Message;
        let proto = crate::proto::UnitStatus::decode(bytes).ok()?;
        Some(Self::from_proto(proto))
    }
}

/// Trait that every unit worker implements.
///
/// System A and its D-Bus layer call these methods generically — they have
/// no knowledge of concrete unit types.  The IPC layer routes each call to
/// the worker that manages the target unit.
#[async_trait::async_trait]
pub trait UnitController: Send + Sync {
    /// Query the current runtime state of a unit.
    async fn status(&self, unit_name: &str) -> anyhow::Result<UnitStatus>;

    /// Start a unit with the given serialised configuration.
    ///
    /// `invocation_id` is a UUID v4 string that identifies this activation.
    /// Workers set `INVOCATION_ID` on the child process when applicable.
    async fn start(
        &self,
        unit_name: &str,
        config: &[u8],
        invocation_id: &str,
    ) -> anyhow::Result<()>;

    /// Stop a unit.
    async fn stop(&self, unit_name: &str) -> anyhow::Result<()>;

    /// Restart (stop then start) a unit.
    async fn restart(
        &self,
        unit_name: &str,
        config: &[u8],
        invocation_id: &str,
    ) -> anyhow::Result<()>;

    /// Reload a unit's configuration without restarting.
    async fn reload(&self, unit_name: &str, config: &[u8]) -> anyhow::Result<()>;

    /// Return the runtime state of all managed units for state synchronization.
    ///
    /// The default implementation returns an empty list.
    async fn sync_state(&self) -> Vec<UnitStatus> {
        Vec::new()
    }

    /// Send `signal` to the processes of `unit_name` (D-Bus `KillUnit`).
    ///
    /// `whom` is systemd's selector (`"main"`, `"control"`, `"all"`,
    /// `"main-control"`) and `subgroup` narrows the target to one cgroup
    /// subpath (`KillUnitSubgroup`); both empty/`"all"` cover the whole unit.
    ///
    /// The default implementation refuses: a worker that cannot resolve live
    /// pids must not guess, and System A turns the refusal into a D-Bus
    /// failure instead of pretending the signal was delivered.
    async fn signal(
        &self,
        unit_name: &str,
        whom: &str,
        signal: i32,
        subgroup: &str,
    ) -> anyhow::Result<()> {
        let _ = (unit_name, whom, signal, subgroup);
        anyhow::bail!("signalling units is not supported by this worker")
    }
}
