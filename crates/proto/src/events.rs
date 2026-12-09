//! Status events that the host and viewer processes print as JSON lines, so
//! the GUI can follow them without sharing a process (a crash in capture or
//! decode cannot take the interface down).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HostEvent {
    Listening { addr: String, encoder: String },
    /// Someone unknown asks to connect; answer with [`HostCommand::Accept`] or [`HostCommand::Reject`].
    ConnectRequest { name: String, addr: String, key: String, fingerprint: String, verification: String },
    ClientConnected { name: String, addr: String, fingerprint: String, verification: String },
    /// The owner chose "always allow this computer": remember this public key.
    Trusted { key: String, name: String },
    ClientLeft { reason: String },
    /// Once per second while a client is connected.
    Stats { fps: u32, kbps: u32, fec_permille: u32 },
    /// Chat message received from the connected client.
    Chat { from: String, text: String },
    /// Progress update for a file being sent or received.
    FileProgress { name: String, transferred: u64, total: u64, outgoing: bool, saved_to: Option<String> },
    Error { message: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ViewerEvent {
    Connecting,
    /// Reached the host; waiting for its owner to accept.
    Waiting { verification: String },
    /// The host's identity, for first-use pinning.
    HostIdentity { key: String, fingerprint: String },
    Connected,
    /// The owner said no.
    Denied,
    Stats { fps: u32, lost: u32, rtt_ms: f32 },
    /// Chat message received from the host.
    Chat { text: String },
    /// Progress update for a file being sent or received.
    FileProgress { name: String, transferred: u64, total: u64, outgoing: bool, saved_to: Option<String> },
    /// Local session recording started or stopped.
    Recording { active: bool, path: Option<String> },
    Reconnecting,
    Closed,
    Error { message: String },
}

fn default_true() -> bool {
    true
}

/// Commands the window sends to the host process, one JSON line each on stdin.
/// End of input means "stop".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HostCommand {
    Accept {
        trust: bool,
        #[serde(default = "default_true")]
        allow_input: bool,
        #[serde(default = "default_true")]
        allow_clipboard: bool,
        #[serde(default = "default_true")]
        allow_audio: bool,
    },
    Reject,
    /// Disconnect the active client without stopping the host.
    Disconnect,
    /// Send an in-session chat message to the active client.
    Chat { text: String },
    /// Send a local file to the active client.
    SendFile { path: String },
    /// Forget a trusted computer (hex public key); disconnects it if connected now.
    Untrust { key: String },
}

/// Commands the window sends to the viewer process, one JSON line each on stdin.
/// End of input means "disconnect".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ViewerCommand {
    Chat { text: String },
    SendFile { path: String },
    ToggleRecord,
}

pub fn to_line<T: Serialize>(ev: &T) -> String {
    serde_json::to_string(ev).unwrap_or_default()
}

pub fn from_line<'a, T: Deserialize<'a>>(line: &'a str) -> Option<T> {
    serde_json::from_str(line).ok()
}
