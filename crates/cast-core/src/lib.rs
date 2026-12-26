//! Framework-independent models for discovery and casting.

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

mod media;
pub use media::{MediaSource, PlaybackState, StopOutcome, StreamKind};
#[doc(hidden)]
pub use media::{parse_media_url, valid_media_mime};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    GoogleCast,
    Dlna,
    AirPlay,
    Miracast,
    #[serde(rename = "webrtc")]
    WebRtc,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Web,
    Media,
    Mirror,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Support {
    Supported,
    Experimental,
    Unknown,
    Unsupported,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Capability {
    pub mode: Mode,
    pub support: Support,
    pub audio: Option<bool>,
    /// Why it is unsupported, when there is something to tell the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<UnsupportedReason>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnsupportedReason {
    /// The receiver has a screen, but opens it only through Apple FairPlay.
    FairPlay,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Endpoint {
    pub protocol: Protocol,
    pub id: String,
    pub address: SocketAddr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_url: Option<String>,
    pub capabilities: Vec<Capability>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub endpoints: Vec<Endpoint>,
}

/// Name the library announces to receivers (shown by TVs and by macOS in its prompts).
pub const SENDER_NAME: &str = "Tabloza UnyCast";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum ErrorCode {
    DiscoveryDenied,
    NetworkUnreachable,
    Timeout,
    UnsupportedMode,
    InvalidEndpoint,
    InvalidSource,
    SessionConflict,
    ReceiverRejected,
    /// The receiver wants a one-time PIN pairing (AirPlay): run the pairing, then retry with
    /// the saved credentials.
    PairingRequired,
    /// The receiver is protected by a password chosen by its owner (AirPlay): ask for it and
    /// pass it at every session.
    PasswordRequired,
    Internal,
}

#[derive(Debug, Serialize)]
pub struct CastError {
    pub code: ErrorCode,
    pub message: &'static str,
}

impl std::fmt::Display for CastError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for CastError {}
