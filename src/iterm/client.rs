//! Talking to iTerm2 over JXA (`osascript -l JavaScript`).
//!
//! Dynamic inputs are passed via the `IMUX_PAYLOAD` environment variable as
//! JSON so scripts stay static and never suffer from AppleScript/shell quoting
//! issues.

use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

const BUNDLE_ID: &str = "com.googlecode.iterm2";

/// A handle to the local iTerm2 application.
#[derive(Debug, Default, Clone)]
pub struct Client;

impl Client {
    pub fn new() -> Client {
        Client
    }

    /// Whether iTerm2 is currently running, without launching it.
    pub fn is_running(&self) -> Result<bool> {
        let v = run_jxa(IS_RUNNING_JS, &Value::Null)?;
        Ok(v.as_bool().unwrap_or(false))
    }

    /// Full tree of iTerm2 windows, tabs, and sessions.
    pub fn ls(&self) -> Result<Value> {
        run_jxa(LS_JS, &Value::Null)
    }

    /// Names (or clears the name of) a tab by its iTerm2 `tab.id`.
    /// Uses iTerm2's native API (`iterm2.set_title`, equivalent to *Session →
    /// Edit Tab Title*) so the title sticks across split panes and shell
    /// updates, and clears any fallback `user.imux_tab_name` variable.
    pub fn set_tab_name(&self, tab_id: &str, name: &str) -> Result<()> {
        let mut api = super::api::ApiClient::connect()?;
        api.set_tab_title(tab_id, name)?;
        let _ = run_jxa(CLEAR_USER_TAB_NAME_JS, &json!({ "tab_id": tab_id }));
        Ok(())
    }

    /// Executes a restore specification in iTerm2 and returns the created
    /// session IDs. Also applies native tab titles via iTerm2's API socket
    /// when enabled.
    pub fn restore(&self, spec: &Value) -> Result<Vec<String>> {
        let has_api = super::api::socket_path().is_some();
        let mut spec = spec.clone();
        if let Some(obj) = spec.as_object_mut() {
            obj.insert("fallback_user_var".to_string(), json!(!has_api));
        }

        let out = run_jxa(RESTORE_JS, &spec)?;
        let ids: Vec<String> = out
            .get("session_ids")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("unexpected restore reply from iTerm2: {out}"))?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();

        let tab_titles: Vec<(String, String)> = out
            .get("tab_titles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let id = item.get("tab_id")?.as_str()?;
                let title = item.get("title")?.as_str()?;
                (!id.is_empty() && !title.is_empty()).then(|| (id.to_string(), title.to_string()))
            })
            .collect();

        if !tab_titles.is_empty() {
            match super::api::ApiClient::connect() {
                Ok(mut api) => {
                    for (tab_id, title) in &tab_titles {
                        if let Err(e) = api.set_tab_title(tab_id, title) {
                            eprintln!("imux: could not set title {title:?} on tab {tab_id}: {e:#}");
                        }
                    }
                }
                Err(e) => {
                    // Preserve tab names in `user.imux_tab_name` if we hadn't already,
                    // so the next `imux save` still remembers them.
                    if has_api {
                        for (tab_id, title) in &tab_titles {
                            let _ = run_jxa(SET_USER_TAB_NAME_JS, &json!({ "tab_id": tab_id, "name": title }));
                        }
                    }
                    eprintln!("imux: could not lock tab titles ({e:#})");
                }
            }
        }

        Ok(ids)
    }

    /// Closes sessions by their unique IDs (used to close the blank bootstrap
    /// window/tab opened when imux launches iTerm2 itself).
    pub fn close_sessions(&self, session_ids: &[String]) -> Result<()> {
        if session_ids.is_empty() {
            return Ok(());
        }
        run_jxa(CLOSE_SESSIONS_JS, &json!({ "ids": session_ids }))?;
        Ok(())
    }

    /// Launches iTerm2 and waits until it is running with a window ready,
    /// returning the bootstrap session IDs that were opened automatically.
    pub fn launch_iterm2(&self) -> Result<Vec<String>> {
        let status = Command::new("open")
            .args(["-b", BUNDLE_ID])
            .status()
            .context("starting iTerm2 via `open -b com.googlecode.iterm2`")?;
        if !status.success() {
            bail!("failed to launch iTerm2 (is iTerm.app installed?)");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.is_running().unwrap_or(false)
                && let Ok(raw) = self.ls()
                && let Ok(state) = super::ls::parse(&raw)
                && !state.windows.is_empty()
            {
                let bootstrap: Vec<String> = state
                    .windows
                    .into_iter()
                    .flat_map(|w| w.tabs)
                    .flat_map(|t| t.sessions)
                    .map(|s| s.id)
                    .collect();
                return Ok(bootstrap);
            }
            if Instant::now() > deadline {
                bail!("started iTerm2, but it did not answer Automation within 10s");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn run_jxa(script: &str, payload: &Value) -> Result<Value> {
    if !cfg!(target_os = "macos") {
        bail!("imux requires macOS and iTerm2");
    }
    let payload_str = serde_json::to_string(payload)?;
    let out = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", script])
        .env("IMUX_PAYLOAD", &payload_str)
        .output()
        .context("running osascript")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.contains("-1743") || err.contains("Not authorized to send Apple events") {
            bail!(
                "macOS denied Automation permission for iTerm2 ({err}). \
                 Grant access in System Settings → Privacy & Security → Automation."
            );
        }
        bail!("iTerm2 scripting error: {err}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&stdout).with_context(|| format!("parsing iTerm2 reply: {stdout}"))
}

const IS_RUNNING_JS: &str = r#"
const app = Application("iTerm2");
JSON.stringify(Boolean(app.running()));
"#;

const LS_JS: &str = r#"
const app = Application("iTerm2");
if (!app.running()) {
  JSON.stringify({ pid: null, windows: [] });
} else {
  const wins = app.windows();
  let appPid = null;
  const outWins = [];
  for (let wi = 0; wi < wins.length; wi++) {
    const w = wins[wi];
    let isHotkey = false;
    try { isHotkey = Boolean(w.isHotkeyWindow()); } catch (e) {}
    let curTabIdx = null;
    try { curTabIdx = w.currentTab().index(); } catch (e) {}
    const tabIndices = w.tabs.index();
    const tabTitles = w.tabs.title();
    const curSids = w.tabs.currentSession.id();
    const allIds = w.tabs.sessions.id();
    const allNames = w.tabs.sessions.name();
    const allTtys = w.tabs.sessions.tty();
    const allCols = w.tabs.sessions.columns();
    const allRows = w.tabs.sessions.rows();
    const allProfiles = w.tabs.sessions.profileName();
    const tabObjs = w.tabs();

    const outTabs = [];
    for (let ti = 0; ti < tabIndices.length; ti++) {
      const sObjs = tabObjs[ti].sessions();
      const s0 = sObjs.length > 0 ? sObjs[0] : null;
      let tabId = "";
      let titleOverride = null;
      let imuxTabName = null;
      if (s0) {
        if (appPid === null) {
          try {
            const p = s0.variable({ named: "iterm2.pid" });
            if (p !== null && p !== undefined) appPid = parseInt(String(p), 10);
          } catch (e) {}
        }
        try {
          const tid = s0.variable({ named: "tab.id" });
          if (tid !== null && tid !== undefined) tabId = String(tid);
        } catch (e) {}
        try {
          const to = s0.variable({ named: "tab.titleOverride" });
          if (to !== null && to !== undefined && String(to).length > 0) titleOverride = String(to);
        } catch (e) {}
        try {
          const nm = s0.variable({ named: "user.imux_tab_name" });
          if (nm !== null && nm !== undefined && String(nm).length > 0) imuxTabName = String(nm);
        } catch (e) {}
      }
      // If s0 didn't carry user.imux_tab_name (e.g. pane 0 was newly split),
      // check remaining sessions in the tab.
      if (imuxTabName === null && sObjs.length > 1) {
        for (let si = 1; si < sObjs.length; si++) {
          try {
            const nm = sObjs[si].variable({ named: "user.imux_tab_name" });
            if (nm !== null && nm !== undefined && String(nm).length > 0) {
              imuxTabName = String(nm);
              break;
            }
          } catch (e) {}
        }
      }

      const sessions = [];
      for (let si = 0; si < allIds[ti].length; si++) {
        sessions.push({
          id: String(allIds[ti][si] || ""),
          name: String(allNames[ti][si] || ""),
          tty: String(allTtys[ti][si] || ""),
          cols: Number(allCols[ti][si] || 0),
          rows: Number(allRows[ti][si] || 0),
          profile: String(allProfiles[ti][si] || ""),
        });
      }
      outTabs.push({
        id: tabId,
        index: Number(tabIndices[ti]),
        title: String(tabTitles[ti] || ""),
        title_override: titleOverride,
        imux_tab_name: imuxTabName,
        active_session_id: String(curSids[ti] || ""),
        sessions,
      });
    }
    outWins.push({
      id: Number(w.id()),
      index: Number(w.index()),
      frontmost: Boolean(w.frontmost()),
      is_hotkey_window: isHotkey,
      active_tab_index: curTabIdx === null ? null : Number(curTabIdx),
      tabs: outTabs,
    });
  }
  JSON.stringify({ pid: appPid, windows: outWins });
}
"#;

const CLEAR_USER_TAB_NAME_JS: &str = r#"
ObjC.import("Foundation");
const payload = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey("IMUX_PAYLOAD")));
const app = Application("iTerm2");
const wins = app.windows();
for (let wi = 0; wi < wins.length; wi++) {
  const tabs = wins[wi].tabs();
  for (let ti = 0; ti < tabs.length; ti++) {
    const sessions = tabs[ti].sessions();
    if (sessions.length === 0) continue;
    let tid = "";
    try { tid = String(sessions[0].variable({ named: "tab.id" })); } catch (e) {}
    if (tid === payload.tab_id) {
      for (let si = 0; si < sessions.length; si++) {
        try {
          sessions[si].setVariable({ named: "user.imux_tab_name", to: "" });
        } catch (e) {}
      }
      break;
    }
  }
}
JSON.stringify(true);
"#;

const SET_USER_TAB_NAME_JS: &str = r#"
ObjC.import("Foundation");
const payload = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey("IMUX_PAYLOAD")));
const app = Application("iTerm2");
const wins = app.windows();
for (let wi = 0; wi < wins.length; wi++) {
  const tabs = wins[wi].tabs();
  for (let ti = 0; ti < tabs.length; ti++) {
    const sessions = tabs[ti].sessions();
    if (sessions.length === 0) continue;
    let tid = "";
    try { tid = String(sessions[0].variable({ named: "tab.id" })); } catch (e) {}
    if (tid === payload.tab_id) {
      for (let si = 0; si < sessions.length; si++) {
        try {
          sessions[si].setVariable({ named: "user.imux_tab_name", to: payload.name });
          sessions[si].name = payload.name;
        } catch (e) {}
      }
      break;
    }
  }
}
JSON.stringify(true);
"#;

const CLOSE_SESSIONS_JS: &str = r#"
ObjC.import("Foundation");
const payload = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey("IMUX_PAYLOAD")));
const wanted = new Set(payload.ids || []);
const app = Application("iTerm2");
if (app.running()) {
  const wins = app.windows();
  for (let wi = 0; wi < wins.length; wi++) {
    const tabs = wins[wi].tabs();
    for (let ti = 0; ti < tabs.length; ti++) {
      const sessions = tabs[ti].sessions();
      for (let si = 0; si < sessions.length; si++) {
        try {
          const sid = String(sessions[si].id());
          if (wanted.has(sid)) {
            sessions[si].close();
          }
        } catch (e) {}
      }
    }
  }
}
JSON.stringify(true);
"#;

const RESTORE_JS: &str = r#"
ObjC.import("Foundation");
const spec = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey("IMUX_PAYLOAD")));
const app = Application("iTerm2");

function createWindow(profile, command) {
  const opts = command ? { command } : {};
  if (profile) {
    try { return app.createWindowWithProfile(profile, opts); } catch (e) {}
  }
  return app.createWindowWithDefaultProfile(opts);
}

function createTab(win, profile, command) {
  if (profile) {
    try {
      const opts = { withProfile: profile };
      if (command) opts.command = command;
      return win.createTab(opts);
    } catch (e) {}
  }
  const opts = command ? { command } : {};
  return win.createTabWithDefaultProfile(opts);
}

function splitSession(base, vertical, profile, command) {
  if (profile) {
    try {
      const opts = { withProfile: profile };
      if (command) opts.command = command;
      return vertical ? base.splitVertically(opts) : base.splitHorizontally(opts);
    } catch (e) {}
  }
  const opts = command ? { command } : {};
  return vertical
    ? base.splitVerticallyWithDefaultProfile(opts)
    : base.splitHorizontallyWithDefaultProfile(opts);
}

function findTargetWindow(targetWinId) {
  const wins = app.windows();
  if (wins.length === 0) return null;
  if (targetWinId !== null && targetWinId !== undefined) {
    for (let i = 0; i < wins.length; i++) {
      try {
        if (Number(wins[i].id()) === Number(targetWinId)) return wins[i];
      } catch (e) {}
    }
  }
  try {
    const cur = app.currentWindow();
    if (cur) return cur;
  } catch (e) {}
  return wins[0];
}

const createdIds = [];
const tabTitles = [];
for (let oi = 0; oi < spec.os_windows.length; oi++) {
  const o = spec.os_windows[oi];
  let win = o.into_target ? findTargetWindow(spec.target_window_id) : null;
  const createdTabs = [];
  const focusSessions = [];

  for (let ti = 0; ti < o.tabs.length; ti++) {
    const tabSpec = o.tabs[ti];
    const tabSessions = [];
    let tab = null;
    let baseCols = 0;
    let baseRows = 0;

    for (let pi = 0; pi < tabSpec.panes.length; pi++) {
      const p = tabSpec.panes[pi];
      let sess = null;
      if (p.place.kind === "first") {
        if (win === null) {
          win = createWindow(p.profile, p.command);
          tab = win.currentTab();
          sess = tab.currentSession();
        } else {
          tab = createTab(win, p.profile, p.command);
          sess = tab.currentSession();
        }
        try {
          baseCols = Number(sess.columns());
          baseRows = Number(sess.rows());
        } catch (e) {}
      } else {
        const base = tabSessions[p.place.of];
        sess = splitSession(base, p.place.vertical, p.profile, p.command);
      }

      if (tabSpec.title && spec.fallback_user_var) {
        try { sess.setVariable({ named: "user.imux_tab_name", to: tabSpec.title }); } catch (e) {}
        try { sess.name = tabSpec.title; } catch (e) {}
      }
      tabSessions.push(sess);
      try { createdIds.push(String(sess.id())); } catch (e) {}
    }

    // Resize split panes proportionally to the new tab's actual grid size.
    if (tabSessions.length > 1 && baseCols > 0 && baseRows > 0) {
      for (let pi = 0; pi < tabSpec.panes.length; pi++) {
        const p = tabSpec.panes[pi];
        const sess = tabSessions[pi];
        if (p.width_frac < 0.995) {
          const targetCols = Math.max(10, Math.round(baseCols * p.width_frac));
          try { sess.columns = targetCols; } catch (e) {}
        }
        if (p.height_frac < 0.995) {
          const targetRows = Math.max(4, Math.round(baseRows * p.height_frac));
          try { sess.rows = targetRows; } catch (e) {}
        }
      }
    }

    if (tabSpec.title && tabSessions.length > 0) {
      try {
        const tid = String(tabSessions[0].variable({ named: "tab.id" }));
        if (tid) tabTitles.push({ tab_id: tid, title: tabSpec.title });
      } catch (e) {}
    }

    createdTabs.push(tab);
    const focusSess = tabSessions[tabSpec.focus] || tabSessions[0];
    focusSessions.push(focusSess);
    if (focusSess) {
      try { focusSess.select(); } catch (e) {}
    }
  }

  // Activate the snapshot's active tab and its focused pane last.
  const activeTab = createdTabs[o.active_tab];
  const activeFocus = focusSessions[o.active_tab];
  if (activeTab) {
    try { activeTab.select(); } catch (e) {}
  }
  if (activeFocus) {
    try { activeFocus.select(); } catch (e) {}
  }
}

JSON.stringify({ session_ids: createdIds, tab_titles: tabTitles });
"#;
