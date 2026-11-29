//! Mopidy WebSocket client library.
//!
//! Handles JSON-RPC 2.0 communication over WebSocket with reconnect logic.
//! Typed RPC method wrappers (`core.get_version`, `core.playback.get_state`) and
//! connection-state signals are provided out of the box.

pub mod methods;
pub mod state;
pub mod transport;

// Re-export for convenience in alarm-clock crate.
pub use methods::MopidyClientError;
pub use methods::PlaybackApi;
pub use methods::{PlaybackState, VersionInfo};
pub use methods::{TracklistAddReply, TracklistApi};
pub use state::MopidyConnectionState;
pub use transport::MopidyEvent;
