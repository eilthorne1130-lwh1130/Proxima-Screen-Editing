//! Versioned line-delimited JSON protocol between the daemon, CLI and QML UI.
//!
//! Every line is one JSON object. Requests carry a monotonically increasing
//! `id` chosen by the client; replies carry the same `id`. The UI additionally
//! receives unsolicited [`ServerMessage::Session`] and [`ServerMessage::Closed`]
//! events. All coordinates and widths in stroke/crop messages are in **image
//! pixels**; QML converts from logical screen coordinates using the displayed
//! image rectangle.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum accepted JSON line length (including newline).
pub const MAX_IPC_LINE: usize = 1024 * 1024;
/// Maximum number of simultaneous client connections accepted by the daemon.
pub const MAX_CLIENTS: usize = 24;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    Ui,
    Cli,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        id: u64,
        role: ClientRole,
        #[serde(default)]
        token: Option<String>,
        version: u32,
        #[serde(default)]
        pid: Option<u32>,
    },
    Status {
        id: u64,
    },
    Quit {
        id: u64,
    },
    /// Diagnostic/fallback capture of the focused output via grim. Not bound
    /// to any shortcut by the project.
    Capture {
        id: u64,
    },
    Stroke {
        id: u64,
        stroke: StrokeSpec,
    },
    SetCrop {
        id: u64,
        rect: RectSpec,
    },
    Undo {
        id: u64,
    },
    Redo {
        id: u64,
    },
    Copy {
        id: u64,
    },
    Save {
        id: u64,
    },
    Cancel {
        id: u64,
    },
    Sync {
        id: u64,
    },
    /// Sent by the UI once the frozen image is visible; used for latency logs.
    Shown {
        #[serde(default)]
        elapsed_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    HelloOk {
        id: u64,
        version: u32,
        role: ClientRole,
    },
    Ack {
        id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ApiError>,
    },
    /// Delivered to an authenticated UI connection when a capture opens.
    Session { session: SessionView },
    /// Ends the active session. `path` is set for saves, `backend` for copies.
    Closed {
        reason: CloseReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

impl ServerMessage {
    pub fn ack_ok(id: u64, result: Option<Value>) -> Self {
        ServerMessage::Ack {
            id,
            ok: true,
            result,
            error: None,
        }
    }

    pub fn ack_err(id: u64, code: impl Into<String>, message: impl Into<String>) -> Self {
        ServerMessage::Ack {
            id,
            ok: false,
            result: None,
            error: Some(ApiError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A screenshot tool saved the PNG into the watched directory; Save replaces it.
    ScreenshotFile,
    /// Captured into the clipboard only; Save creates a new file.
    Clipboard,
    /// Manual diagnostic capture via grim; Save creates a new file.
    Manual,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    Saved,
    Copied,
    Cancelled,
    Shutdown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RectSpec {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct PointSpec {
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StrokeSpec {
    /// `#RRGGBB`, lowercase or uppercase.
    pub color: String,
    /// Width in image pixels.
    pub width: f32,
    pub points: Vec<PointSpec>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct LimitsView {
    pub max_strokes: usize,
    pub max_points_per_stroke: usize,
    pub max_total_points: usize,
    pub max_stroke_width: f32,
}

/// Initial state of an editing session. Stroke history starts empty; crop is
/// the full image. QML keeps a local mirror of the state and prefers the
/// backend's reply on export.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionView {
    pub session_id: u64,
    /// `file://` URL of the session-private snapshot (`source.png`).
    pub image_url: String,
    pub image_width: u32,
    pub image_height: u32,
    /// Connector name of the focused output at capture time, if known.
    pub output_name: Option<String>,
    pub source_kind: SourceKind,
    /// Basename of the screenshot file or the localised word for clipboard.
    pub source_label: String,
    pub crop: RectSpec,
    pub limits: LimitsView,
    /// Monet-style palette derived natively from the session screenshot image.
    /// Optional for backward compatibility: older senders omit it and the UI
    /// falls back to its built-in neutral palette.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<proxima_core::ThemePalette>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusInfo {
    pub version: u32,
    pub daemon_pid: u32,
    pub watcher_connected: bool,
    /// Screenshot directory currently watched for new PNG files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_dir: Option<String>,
    pub ui_connected: bool,
    pub ui_pid: Option<u32>,
    pub session_active: bool,
    pub session_id: Option<u64>,
    pub source_kind: Option<SourceKind>,
    pub source_label: Option<String>,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
    pub strokes: Option<usize>,
    pub crop: Option<RectSpec>,
    pub can_undo: Option<bool>,
    pub can_redo: Option<bool>,
    pub last_show_ms: Option<u64>,
}

/// Result payload for successful stroke/crop/undo/redo requests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActionAck {
    pub can_undo: bool,
    pub can_redo: bool,
    pub strokes: usize,
    pub crop: RectSpec,
}

/// Result payload for successful Copy/Save requests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportAck {
    pub path: Option<String>,
    pub backend: Option<String>,
    pub message: String,
}

/// Result payload for a `Sync` request (lets the UI repair drift after an error).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncState {
    pub crop: RectSpec,
    pub strokes: Vec<StrokeSpec>,
    pub can_undo: bool,
    pub can_redo: bool,
}

/// Encode a message as one JSON line (including trailing newline).
pub fn encode_line<T: Serialize>(message: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    Ok(bytes)
}
