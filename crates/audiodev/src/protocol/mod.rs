//! Sans-IO protocol adapters.
//!
//! Each adapter implements [`ProtocolSession`], turning raw transport bytes into
//! [`DeviceState`] updates and [`DeviceCommand`]s into [`OutgoingPacket`]s.

pub mod apple_aap;
pub mod bose_bmap;
pub mod bt_dac;
pub mod gaia_v3;
pub mod generic;
pub mod sennheiser_nautilus;
pub mod surface;

use crate::markdown::{render_device_markdown, ProtocolDoc};
use crate::schema::{DeviceCommand, DeviceState, FeedOutcome, OutgoingPacket, ProtocolId};
use anyhow::Result;

/// One live, sans-IO protocol state machine.
pub trait ProtocolSession: Send + Sync {
    fn protocol(&self) -> ProtocolId;

    /// Initial handshake / status query packets to send once the transport opens.
    fn initial_packets(&mut self) -> Vec<OutgoingPacket>;

    /// Refresh queries to send on a periodic poll (empty for push-only protocols like AAP).
    fn refresh_packets(&mut self) -> Vec<OutgoingPacket> {
        Vec::new()
    }

    /// Feed raw bytes received from the transport.
    fn feed_bytes(&mut self, bytes: &[u8]) -> FeedOutcome;

    /// Current unified device state snapshot.
    fn state(&self) -> DeviceState;

    /// Encode a user command into outgoing packets (and apply optimistic local updates
    /// where the device does not echo changes).
    fn build_command(&mut self, cmd: &DeviceCommand) -> Result<Vec<OutgoingPacket>>;

    /// Decoded diagnostic lines captured during the session (`--dump`).
    fn dump_lines(&self) -> Vec<String>;

    /// Markdown description of the live device state and its capabilities.
    fn describe_markdown(&self) -> String {
        render_device_markdown(&self.state())
    }
}

/// Static protocol documentation catalog across all built-in adapters.
pub fn protocol_docs() -> Vec<ProtocolDoc> {
    vec![
        bose_bmap::protocol_doc(),
        apple_aap::protocol_doc(),
        gaia_v3::protocol_doc(),
        sennheiser_nautilus::protocol_doc(),
        bt_dac::qudelix_doc(),
        bt_dac::fiio_doc(),
        surface::protocol_doc(),
        generic::protocol_doc(),
    ]
}
