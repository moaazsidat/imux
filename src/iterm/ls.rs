//! The iTerm2 state returned by our JXA `ls` query. Every field defaults, so
//! partial or evolving output does not break parsing; the full JSON is also
//! kept verbatim in each snapshot.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub pid: Option<u32>,
    pub windows: Vec<Window>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    pub id: i64,
    pub index: i64,
    pub frontmost: bool,
    pub is_hotkey_window: bool,
    pub active_tab_index: Option<i64>,
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Tab {
    /// iTerm2's `tab.id` variable (numeric string like `"2"`).
    pub id: String,
    pub index: i64,
    pub title: String,
    /// iTerm2's `tab.titleOverride`: non-empty when the user (or `imux tab name`)
    /// explicitly gave the tab a custom title.
    pub title_override: Option<String>,
    /// `user.imux_tab_name` recorded by `imux tab name`.
    pub imux_tab_name: Option<String>,
    pub active_session_id: String,
    pub sessions: Vec<Session>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub tty: String,
    pub cols: u32,
    pub rows: u32,
    pub profile: String,
}

pub fn parse(raw: &Value) -> serde_json::Result<State> {
    State::deserialize(raw)
}

/// Extracts the session UUID from `$ITERM_SESSION_ID` (e.g. `w0t0p0:UUID` -> `UUID`).
pub fn current_session_id() -> Option<String> {
    let val = std::env::var("ITERM_SESSION_ID").ok()?;
    parse_session_id_env(&val)
}

pub fn parse_session_id_env(val: &str) -> Option<String> {
    let id = val.rsplit_once(':').map(|(_, id)| id).unwrap_or(val).trim();
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iterm_session_id_env() {
        assert_eq!(
            parse_session_id_env("w0t0p0:9A509C6A-CD5A-4DBE-9E07-67BDBBA401F9").as_deref(),
            Some("9A509C6A-CD5A-4DBE-9E07-67BDBBA401F9")
        );
        assert_eq!(parse_session_id_env("bare-uuid").as_deref(), Some("bare-uuid"));
        assert_eq!(parse_session_id_env("w0t0p0:"), None);
        assert_eq!(parse_session_id_env(""), None);
    }
}
