use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use paneo_config::ConfigFile;
use paneo_core::PaneoState;
use paneo_core::snapshot::SessionDiagnostic;
use paneo_protocol::{
    Action, ClientId, CursorState, KeyEvent, MouseEvent, PaneId, RenderFrame, SessionId, Size,
};
use serde::{Deserialize, Serialize};

use crate::pty::PtyHandle;

const MAX_RECORDED_EVENTS: usize = 20_000;
const MAX_PTY_BYTES: usize = 8 * 1024 * 1024;
static REPORT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentInfo {
    pub os: String,
    pub arch: String,
    pub term: Option<String>,
    pub colorterm: Option<String>,
    pub term_program: Option<String>,
    pub desktop: Option<String>,
    pub session_type: Option<String>,
    pub wayland: bool,
    pub x11: bool,
    pub hyprland: bool,
    pub shell: Option<String>,
    pub lang: Option<String>,
}

impl EnvironmentInfo {
    pub fn collect() -> Self {
        let non_empty = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            term: non_empty("TERM"),
            colorterm: non_empty("COLORTERM"),
            term_program: non_empty("TERM_PROGRAM"),
            desktop: non_empty("XDG_CURRENT_DESKTOP"),
            session_type: non_empty("XDG_SESSION_TYPE"),
            wayland: std::env::var_os("WAYLAND_DISPLAY").is_some(),
            x11: std::env::var_os("DISPLAY").is_some(),
            hyprland: std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
            shell: non_empty("SHELL"),
            lang: non_empty("LANG"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportMeta {
    pub format_version: u32,
    pub paneo_version: String,
    pub session_id: SessionId,
    pub session_name: String,
    pub started_at_unix_ms: u64,
    pub ended_at_unix_ms: u64,
    pub duration_ms: u64,
    pub include_pty_output: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub env: EnvironmentInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordEvent {
    pub t_ms: u64,
    #[serde(flatten)]
    pub kind: RecordEventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RecordEventKind {
    ClientAttach {
        client_id: ClientId,
        size: Size,
    },
    ClientDisconnect {
        client_id: ClientId,
    },
    ClientResize {
        client_id: ClientId,
        size: Size,
    },
    ClientFocus {
        client_id: ClientId,
        focused: bool,
    },
    Key {
        client_id: ClientId,
        key: KeyEvent,
    },
    Paste {
        client_id: ClientId,
        len: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Mouse {
        client_id: ClientId,
        mouse: MouseEvent,
    },
    Action {
        client_id: ClientId,
        action: Action,
    },
    PtyWrite {
        pane_id: PaneId,
        len: usize,
        hex: String,
    },
    PtyResize {
        pane_id: PaneId,
        requested: Size,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actual_pty_winsize: Option<Size>,
    },
    PtyOutput {
        pane_id: PaneId,
        len: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes_b64: Option<String>,
    },
    PtyExited {
        pane_id: PaneId,
    },
    Render {
        client_id: ClientId,
        cols: u16,
        rows: u16,
        full: bool,
        dirty_rows: usize,
        cursor: CursorState,
    },
    Note {
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReport {
    pub meta: ReportMeta,
    pub config: ConfigFile,
    pub initial_state: SessionDiagnostic,
    pub events: Vec<RecordEvent>,
    pub final_state: Option<SessionDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedReportInfo {
    pub path: PathBuf,
    pub session_name: String,
    pub duration_ms: u64,
    pub event_count: usize,
    pub bytes_written: usize,
    pub truncated: bool,
    pub include_pty_output: bool,
}

#[derive(Debug, Clone)]
pub struct SavedRecordingEntry {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_secs: u64,
}

pub(crate) struct ActiveRecorder {
    pub session_id: SessionId,
    pub session_name: String,
    pub output_path: PathBuf,
    pub include_pty_output: bool,
    started_at: Instant,
    started_at_unix_ms: u64,
    notes: Vec<String>,
    env: EnvironmentInfo,
    config: ConfigFile,
    initial_state: SessionDiagnostic,
    events: Vec<RecordEvent>,
    pty_bytes_recorded: usize,
    truncated: bool,
}

impl ActiveRecorder {
    pub fn start(
        state: &PaneoState,
        ptys: &HashMap<PaneId, PtyHandle>,
        session_id: SessionId,
        output_path: Option<PathBuf>,
        note: Option<String>,
        include_pty_output: bool,
    ) -> Result<Self> {
        let initial_state =
            capture_enriched_diagnostic(state, ptys, session_id, include_pty_output)
                .with_context(|| format!("session {session_id} not found"))?;
        let session_name = initial_state.session_name.clone();
        let started_at_unix_ms = unix_now_ms();
        let output_path = output_path.unwrap_or_else(|| {
            default_report_path(&session_name, started_at_unix_ms)
        });

        let mut notes = Vec::new();
        if let Some(n) = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            notes.push(n);
        }

        Ok(Self {
            session_id,
            session_name,
            output_path,
            include_pty_output,
            started_at: Instant::now(),
            started_at_unix_ms,
            notes,
            env: EnvironmentInfo::collect(),
            config: state.config.file.clone(),
            initial_state,
            events: Vec::new(),
            pty_bytes_recorded: 0,
            truncated: false,
        })
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    pub fn add_note(&mut self, text: String) {
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.notes.push(trimmed.clone());
        self.push_event(RecordEventKind::Note { text: trimmed });
    }

    pub fn record_client_attach(&mut self, client_id: ClientId, size: Size) {
        self.push_event(RecordEventKind::ClientAttach { client_id, size });
    }

    pub fn record_client_disconnect(&mut self, client_id: ClientId) {
        self.push_event(RecordEventKind::ClientDisconnect { client_id });
    }

    pub fn record_client_resize(&mut self, client_id: ClientId, size: Size) {
        self.push_event(RecordEventKind::ClientResize { client_id, size });
    }

    pub fn record_client_focus(&mut self, client_id: ClientId, focused: bool) {
        self.push_event(RecordEventKind::ClientFocus { client_id, focused });
    }

    pub fn record_key(&mut self, client_id: ClientId, key: KeyEvent) {
        self.push_event(RecordEventKind::Key { client_id, key });
    }

    pub fn record_paste(&mut self, client_id: ClientId, text: &str) {
        let captured = if self.include_pty_output {
            Some(text.to_string())
        } else {
            None
        };
        self.push_event(RecordEventKind::Paste {
            client_id,
            len: text.len(),
            text: captured,
        });
    }

    pub fn record_mouse(&mut self, client_id: ClientId, mouse: MouseEvent) {
        self.push_event(RecordEventKind::Mouse { client_id, mouse });
    }

    pub fn record_action(&mut self, client_id: ClientId, action: Action) {
        self.push_event(RecordEventKind::Action { client_id, action });
    }

    pub fn record_pty_write(&mut self, pane_id: PaneId, bytes: &[u8]) {
        let hex = if self.include_pty_output || bytes.len() <= 16 {
            encode_hex(bytes)
        } else {
            format!("<{} bytes redacted>", bytes.len())
        };
        self.push_event(RecordEventKind::PtyWrite {
            pane_id,
            len: bytes.len(),
            hex,
        });
    }

    pub fn record_pty_resize(
        &mut self,
        pane_id: PaneId,
        requested: Size,
        actual_pty_winsize: Option<Size>,
    ) {
        self.push_event(RecordEventKind::PtyResize {
            pane_id,
            requested,
            actual_pty_winsize,
        });
    }

    pub fn record_pty_output(&mut self, pane_id: PaneId, bytes: &[u8]) {
        let bytes_b64 = if self.include_pty_output {
            if self.pty_bytes_recorded.saturating_add(bytes.len()) <= MAX_PTY_BYTES {
                self.pty_bytes_recorded += bytes.len();
                Some(base64_encode(bytes))
            } else {
                self.truncated = true;
                None
            }
        } else {
            None
        };
        self.push_event(RecordEventKind::PtyOutput {
            pane_id,
            len: bytes.len(),
            bytes_b64,
        });
    }

    pub fn record_pty_exited(&mut self, pane_id: PaneId) {
        self.push_event(RecordEventKind::PtyExited { pane_id });
    }

    pub fn record_render(&mut self, client_id: ClientId, frame: &RenderFrame) {
        self.push_event(RecordEventKind::Render {
            client_id,
            cols: frame.cols,
            rows: frame.rows,
            full: frame.full,
            dirty_rows: frame.dirty_rows.len(),
            cursor: frame.cursor,
        });
    }

    fn push_event(&mut self, kind: RecordEventKind) {
        if self.events.len() >= MAX_RECORDED_EVENTS {
            self.truncated = true;
            return;
        }
        self.events.push(RecordEvent {
            t_ms: self.elapsed_ms(),
            kind,
        });
    }

    pub fn finish(
        mut self,
        state: &PaneoState,
        ptys: &HashMap<PaneId, PtyHandle>,
        closing_note: Option<String>,
    ) -> Result<SavedReportInfo> {
        if let Some(n) = closing_note
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            self.add_note(n);
        }

        let ended_at_unix_ms = unix_now_ms();
        let duration_ms = self.elapsed_ms();
        let final_state =
            capture_enriched_diagnostic(state, ptys, self.session_id, self.include_pty_output);
        let event_count = self.events.len();

        let report = SessionReport {
            meta: ReportMeta {
                format_version: 1,
                paneo_version: env!("CARGO_PKG_VERSION").to_string(),
                session_id: self.session_id,
                session_name: self.session_name.clone(),
                started_at_unix_ms: self.started_at_unix_ms,
                ended_at_unix_ms,
                duration_ms,
                include_pty_output: self.include_pty_output,
                truncated: self.truncated,
                notes: self.notes,
                env: self.env,
            },
            config: self.config,
            initial_state: self.initial_state,
            events: self.events,
            final_state,
        };

        if let Some(parent) = self
            .output_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            if !parent.exists() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .with_context(|| {
                        format!("failed to create recordings directory {}", parent.display())
                    })?;
            }
            if parent == default_recordings_dir() {
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let json =
            serde_json::to_vec_pretty(&report).context("failed to serialize session report")?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.output_path)
            .with_context(|| format!("failed to create {}", self.output_path.display()))?;
        file.write_all(&json)
            .with_context(|| format!("failed to write {}", self.output_path.display()))?;
        let _ = std::fs::set_permissions(&self.output_path, std::fs::Permissions::from_mode(0o600));

        Ok(SavedReportInfo {
            path: self.output_path,
            session_name: self.session_name,
            duration_ms,
            event_count,
            bytes_written: json.len(),
            truncated: self.truncated,
            include_pty_output: self.include_pty_output,
        })
    }
}

pub(crate) fn capture_enriched_diagnostic(
    state: &PaneoState,
    ptys: &HashMap<PaneId, PtyHandle>,
    session_id: SessionId,
    include_screen_text: bool,
) -> Option<SessionDiagnostic> {
    let mut diag = state.capture_session_diagnostic(session_id, include_screen_text)?;
    for pane in &mut diag.panes {
        pane.pty_winsize = ptys.get(&pane.id).and_then(PtyHandle::winsize);
    }
    Some(diag)
}

pub fn default_recordings_dir() -> PathBuf {
    if let Some(state_dir) = dirs::state_dir().or_else(dirs::data_local_dir) {
        return state_dir.join("paneo").join("recordings");
    }
    let uid = unsafe { libc::geteuid() };
    std::env::temp_dir().join(format!("paneo-recordings-{uid}"))
}

fn default_report_path(session_name: &str, started_at_unix_ms: u64) -> PathBuf {
    let safe_name: String = session_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(24)
        .collect();
    let slug = if safe_name.is_empty() {
        "session".to_string()
    } else {
        safe_name
    };
    let seq = REPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    default_recordings_dir().join(format!("paneo-report-{slug}-{started_at_unix_ms}-{seq}.json"))
}

pub fn list_saved_recordings() -> Vec<SavedRecordingEntry> {
    let dir = default_recordings_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let modified_secs = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            entries.push(SavedRecordingEntry {
                path,
                size_bytes: meta.len(),
                modified_secs,
            });
        }
    }
    entries.sort_by_key(|a| std::cmp::Reverse(a.modified_secs));
    entries
}

pub fn load_report(path: &Path) -> Result<SessionReport> {
    let raw =
        std::fs::read(path).with_context(|| format!("failed to read report {}", path.display()))?;
    serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse paneo session report {}", path.display()))
}

pub fn format_report_summary(report: &SessionReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "paneo bug report (v{}, format v{})",
        report.meta.paneo_version, report.meta.format_version
    );
    let _ = writeln!(
        out,
        "session: {} (id {}) | duration: {:.2}s | events: {}{}",
        report.meta.session_name,
        report.meta.session_id,
        report.meta.duration_ms as f64 / 1000.0,
        report.events.len(),
        if report.meta.truncated {
            " [TRUNCATED]"
        } else {
            ""
        }
    );
    let _ = writeln!(
        out,
        "env: {}/{} | TERM={} | desktop={} | wayland={} | hyprland={}",
        report.meta.env.os,
        report.meta.env.arch,
        report.meta.env.term.as_deref().unwrap_or("-"),
        report.meta.env.desktop.as_deref().unwrap_or("-"),
        report.meta.env.wayland,
        report.meta.env.hyprland
    );
    if !report.meta.notes.is_empty() {
        let _ = writeln!(out, "notes:");
        for note in &report.meta.notes {
            let _ = writeln!(out, "  - {note}");
        }
    }

    let dump_state = |buf: &mut String, heading: &str, diag: &SessionDiagnostic| {
        let _ = writeln!(buf, "\n{heading}:");
        for c in &diag.clients {
            let _ = writeln!(
                buf,
                "  client {}: {}x{} (tab {}, focused={}, mode={})",
                c.id, c.size.cols, c.size.rows, c.active_tab, c.focused, c.mode
            );
        }
        for p in &diag.panes {
            let pty_str = p
                .pty_winsize
                .map(|s| format!("{}x{}", s.cols, s.rows))
                .unwrap_or_else(|| "unknown".to_string());
            let mismatch = if p.pty_winsize.is_some_and(|s| s != p.vt_size) {
                " [SIZE MISMATCH!]"
            } else {
                ""
            };
            let _ = writeln!(
                buf,
                "  pane {}: vt={}x{} pty={}{} cursor=({},{},vis={}) alt={} wrap={} mouse={} sgr={} paste={} hist={} off={}",
                p.id,
                p.vt_size.cols,
                p.vt_size.rows,
                pty_str,
                mismatch,
                p.cursor.x,
                p.cursor.y,
                p.cursor.visible,
                p.modes.alt_screen,
                p.modes.line_wrap,
                p.modes.mouse_mode,
                p.modes.mouse_sgr,
                p.modes.bracketed_paste,
                p.history_lines,
                p.display_offset,
            );
        }
    };

    dump_state(&mut out, "initial state", &report.initial_state);
    if let Some(final_state) = &report.final_state {
        dump_state(&mut out, "final state", final_state);
    }

    let _ = writeln!(out, "\ntimeline (showing up to 60 non-render events):");
    let mut shown = 0usize;
    for ev in &report.events {
        if matches!(ev.kind, RecordEventKind::Render { .. }) {
            continue;
        }
        let desc = match &ev.kind {
            RecordEventKind::ClientAttach { client_id, size } => {
                format!("client {client_id} attach {}x{}", size.cols, size.rows)
            }
            RecordEventKind::ClientDisconnect { client_id } => {
                format!("client {client_id} disconnect")
            }
            RecordEventKind::ClientResize { client_id, size } => {
                format!("client {client_id} resize -> {}x{}", size.cols, size.rows)
            }
            RecordEventKind::ClientFocus { client_id, focused } => {
                format!("client {client_id} focus={focused}")
            }
            RecordEventKind::Key { client_id, key } => {
                format!("client {client_id} key {:?}", key.code)
            }
            RecordEventKind::Paste { client_id, len, .. } => {
                format!("client {client_id} paste ({len} bytes)")
            }
            RecordEventKind::Mouse { client_id, mouse } => {
                format!(
                    "client {client_id} mouse {:?} @ ({},{})",
                    mouse.kind, mouse.col, mouse.row
                )
            }
            RecordEventKind::Action { client_id, action } => {
                format!("client {client_id} action {:?}", action)
            }
            RecordEventKind::PtyWrite { pane_id, len, hex } => {
                let preview: String = hex.chars().take(24).collect();
                format!("pty {pane_id} <- write {len}B ({preview})")
            }
            RecordEventKind::PtyResize {
                pane_id,
                requested,
                actual_pty_winsize,
            } => {
                format!(
                    "pty {pane_id} resize req={}x{} actual={}",
                    requested.cols,
                    requested.rows,
                    actual_pty_winsize
                        .map(|s| format!("{}x{}", s.cols, s.rows))
                        .unwrap_or_else(|| "?".to_string())
                )
            }
            RecordEventKind::PtyOutput { pane_id, len, .. } => {
                format!("pty {pane_id} -> output {len}B")
            }
            RecordEventKind::PtyExited { pane_id } => format!("pty {pane_id} exited"),
            RecordEventKind::Note { text } => format!("NOTE: {text}"),
            RecordEventKind::Render { .. } => unreachable!(),
        };
        let _ = writeln!(out, "  +{:6}ms  {desc}", ev.t_ms);
        shown += 1;
        if shown >= 60 {
            let remaining = report
                .events
                .iter()
                .filter(|e| !matches!(e.kind, RecordEventKind::Render { .. }))
                .count()
                .saturating_sub(shown);
            if remaining > 0 {
                let _ = writeln!(out, "  ... ({remaining} more events in JSON file)");
            }
            break;
        }
    }

    out
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use paneo_config::Config;

    #[test]
    fn default_report_paths_use_ms_precision_and_never_collide_and_dirs_are_0700() {
        let p1 = default_report_path("work", 1_700_000_000_123);
        let p2 = default_report_path("work", 1_700_000_000_123);
        assert_ne!(p1, p2, "same-ms default report filenames must be unique");
        let name1 = p1.file_name().unwrap().to_string_lossy();
        assert!(
            name1.contains("1700000000123"),
            "filename should contain millisecond timestamp: {name1}"
        );

        let root = std::env::temp_dir().join(format!(
            "paneo-rec-dir-test-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let nested_dir = root.join("recordings");
        let out_file = nested_dir.join("report.json");

        let mut state = PaneoState::new(Config::default());
        let (sid, _) = state.create_session(
            Some("rec".into()),
            Size { cols: 80, rows: 24 },
            None,
        );
        let ptys = HashMap::new();
        let rec = ActiveRecorder::start(&state, &ptys, sid, Some(out_file.clone()), None, false)
            .expect("start recorder");
        rec.finish(&state, &ptys, None).expect("finish recorder");

        let dir_mode = std::fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "newly created recordings dir must be 0700");
        assert_eq!(file_mode, 0o600, "saved report file must be 0600");

        let _ = std::fs::remove_dir_all(&root);
    }
}
