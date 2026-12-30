use serde::Deserialize;

/// A request read from one line of standard input.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
}

/// Debug operations; attachment defaults to the one currently displayed.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase", deny_unknown_fields)]
pub enum Command {
    List,
    Asset {
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
    },
    Launchers,
    Apps,
    Launch {
        launcher_id: String,
    },
    #[serde(rename = "close-app")]
    CloseApp {
        app_id: u64,
    },
    #[serde(rename = "windows-session")]
    WindowsSession,
    #[serde(rename = "return-local")]
    ReturnLocal {
        expected_revision: u64,
    },
    Attach {
        window_id: u64,
    },
    /// Retain an APP alongside the other live APP views on this connection.
    #[serde(rename = "open-view")]
    OpenView {
        connection: u64,
        window_id: u64,
    },
    #[serde(rename = "select-view")]
    SelectView {
        connection: u64,
        attachment: u64,
    },
    #[serde(rename = "close-view")]
    CloseView {
        connection: u64,
        attachment: u64,
    },
    #[serde(rename = "list-displays")]
    Displays,
    Desktop {
        display_id: u64,
    },
    Detach,
    Microphone {
        enabled: bool,
    },
    #[serde(rename = "push-clipboard")]
    PushClipboard,
    #[serde(rename = "pull-clipboard")]
    PullClipboard,
    #[serde(rename = "cancel-exchange")]
    CancelExchange {
        operation: u64,
    },
    Focus,
    Resize {
        size: [u32; 2],
    },
    /// Apply local physical client dimensions and monitor DPI to the attached APP.
    Viewport {
        size: [u32; 2],
        dpi: u32,
    },
    Keyframe,
    State,
    Inputreset,
    /// Release owned input; observe the server result and cleanup events for completion.
    Release,
    /// Open a text service for one authorized family surface; requires an input lease.
    #[serde(rename = "text-open")]
    TextOpen {
        window_id: u64,
    },
    /// Read the current editor context for an already opened generation.
    #[serde(rename = "text-snapshot")]
    TextSnapshot {
        generation: u64,
    },
    /// Apply an explicitly sequenced native composition or Unicode insertion.
    #[serde(rename = "text-apply")]
    TextApply {
        generation: u64,
        operation: anyremote_text::Operation,
    },
    /// Cancel/close this generation; never automatically retry committed text.
    #[serde(rename = "text-close")]
    TextClose {
        generation: u64,
    },
    Disconnect,
    Reconnect,
    Quit,
    /// The exact WM_KEY*/WM_SYSKEY* fields, retaining event-time metadata.
    Key {
        message: u32,
        virtual_key: u16,
        lparam: i64,
    },
    /// Coordinates in the currently displayed image's physical pixels.
    Pointer {
        point: [i32; 2],
    },
    Button {
        point: [i32; 2],
        button: Button,
        down: bool,
    },
    /// A real initial button DOWN that may activate the visible target.
    #[serde(rename = "begin-click")]
    BeginClick {
        point: [i32; 2],
        button: Button,
    },
    Wheel {
        point: [i32; 2],
        delta: i16,
        #[serde(default)]
        horizontal: bool,
    },
    /// Change only the local viewer client size.
    View {
        size: [u32; 2],
    },
    /// On-demand decoded pixel oracle, not an input acknowledgment.
    Sample {
        points: Vec<[u32; 2]>,
    },
    #[serde(rename = "sample-presented")]
    SamplePresented {
        points: Vec<[u32; 2]>,
    },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl From<Button> for anyremote_input::Button {
    fn from(value: Button) -> Self {
        match value {
            Button::Left => Self::Left,
            Button::Right => Self::Right,
            Button::Middle => Self::Middle,
            Button::X1 => Self::X1,
            Button::X2 => Self::X2,
        }
    }
}

/// Parse one bounded JSON line. Zero IDs are reserved for native viewer events.
pub fn parse(line: &str) -> anyhow::Result<Request> {
    anyhow::ensure!(line.len() <= 64 * 1024, "command exceeds 64 KiB");
    let request: Request = serde_json::from_str(line)?;
    anyhow::ensure!(request.id != 0, "request id must be nonzero");
    Ok(request)
}
