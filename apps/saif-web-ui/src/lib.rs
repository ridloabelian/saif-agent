//! Pure-Rust WASM dashboard frontend (`wasm32-unknown-unknown`) sharing
//! `saif-rpc-contract` wire types with `saif-web` and `saif-tui`.

use saif_rpc_contract::{
    default_command_catalog, CronJobView, DashboardTab, GatewayEvent, KanbanCardView,
    PromptSubmitParams, RpcRequest, SkillSummaryView, StatusSnapshot,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// Pure-Rust terminal cell grid supporting the VT100/ANSI CSI subset emitted by
/// `ratatui`/`crossterm` (`saif --tui`) and generating Hermes-compatible
/// `\x1b[RESIZE:<cols>;<rows>]` frames.
///
/// Supported: printable text with deferred last-column wrap, `\r` `\n` `\x08` `\t` (8-col
/// tab stops), CSI cursor moves (`H`/`f`/`A`/`B`/`C`/`D`/`E`/`F`/`G`/`d`), erase
/// (`J`/`K` modes 0/1/2), save/restore cursor (`s`/`u`/`ESC 7`/`ESC 8`), and silent
/// consumption of SGR (`m`), DEC private modes (`?...h`/`l`), charset selects and
/// OSC/DCS strings terminated by BEL or ST. Sequences split across feeds are buffered.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalScreenBuffer {
    pub cols: u16,
    pub rows: u16,
    pub cursor_col: u16,
    pub cursor_row: u16,
    pub cells: Vec<Vec<char>>,
    #[serde(default, skip_serializing)]
    wrap_pending: bool,
    #[serde(default, skip_serializing)]
    pending: String,
    #[serde(default, skip_serializing)]
    saved_cursor: (u16, u16),
}

impl Default for TerminalScreenBuffer {
    fn default() -> Self {
        Self::new(80, 24)
    }
}

/// Upper bound for an unterminated escape sequence held across `feed_text` calls.
const MAX_PENDING_ESCAPE: usize = 512;

impl TerminalScreenBuffer {
    pub fn new(cols: u16, rows: u16) -> Self {
        let c = cols.max(1);
        let r = rows.max(1);
        Self {
            cols: c,
            rows: r,
            cursor_col: 0,
            cursor_row: 0,
            cells: vec![vec![' '; usize::from(c)]; usize::from(r)],
            wrap_pending: false,
            pending: String::new(),
            saved_cursor: (0, 0),
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> String {
        let c = cols.max(1);
        let r = rows.max(1);
        let mut next = vec![vec![' '; usize::from(c)]; usize::from(r)];
        for (ri, row) in next.iter_mut().enumerate() {
            if let Some(old_row) = self.cells.get(ri) {
                let copy_len = row.len().min(old_row.len());
                row[..copy_len].copy_from_slice(&old_row[..copy_len]);
            }
        }
        self.cols = c;
        self.rows = r;
        self.cursor_col = self.cursor_col.min(c - 1);
        self.cursor_row = self.cursor_row.min(r - 1);
        self.saved_cursor = (
            self.saved_cursor.0.min(r - 1),
            self.saved_cursor.1.min(c - 1),
        );
        self.wrap_pending = false;
        self.cells = next;
        format!("\x1b[RESIZE:{c};{r}]")
    }

    pub fn clear(&mut self) {
        for row in &mut self.cells {
            row.fill(' ');
        }
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.wrap_pending = false;
    }

    pub fn feed_text(&mut self, raw: &str) {
        let mut input: Vec<char> = self.pending.chars().collect();
        self.pending.clear();
        input.extend(raw.chars());

        let mut i = 0;
        while i < input.len() {
            let ch = input[i];
            if ch == '\x1b' {
                match self.consume_escape(&input[i..]) {
                    Some(used) => i += used,
                    None if input.len() - i > MAX_PENDING_ESCAPE => i += 1,
                    None => {
                        self.pending = input[i..].iter().collect();
                        return;
                    }
                }
                continue;
            }
            i += 1;
            match ch {
                '\n' => {
                    self.wrap_pending = false;
                    self.newline();
                }
                '\r' => {
                    self.wrap_pending = false;
                    self.cursor_col = 0;
                }
                '\x08' => {
                    self.wrap_pending = false;
                    self.cursor_col = self.cursor_col.saturating_sub(1);
                }
                '\t' => {
                    self.wrap_pending = false;
                    let next_stop = (self.cursor_col / 8 + 1).saturating_mul(8);
                    self.cursor_col = next_stop.min(self.cols - 1);
                }
                c if c.is_control() => {}
                c => self.put_char(c),
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.wrap_pending {
            self.wrap_pending = false;
            self.newline();
        }
        let r = usize::from(self.cursor_row);
        let c = usize::from(self.cursor_col);
        if r < self.cells.len() && c < self.cells[r].len() {
            self.cells[r][c] = ch;
        }
        if self.cursor_col + 1 >= self.cols {
            self.wrap_pending = true;
        } else {
            self.cursor_col += 1;
        }
    }

    /// Parses one escape sequence starting at `seq[0] == ESC`.
    /// Returns the number of chars consumed, or `None` when the sequence is incomplete.
    fn consume_escape(&mut self, seq: &[char]) -> Option<usize> {
        let kind = *seq.get(1)?;
        match kind {
            '[' => {
                let mut j = 2;
                while j < seq.len() && ('\u{30}'..='\u{3f}').contains(&seq[j]) {
                    j += 1;
                }
                while j < seq.len() && ('\u{20}'..='\u{2f}').contains(&seq[j]) {
                    j += 1;
                }
                let final_byte = *seq.get(j)?;
                if ('\u{40}'..='\u{7e}').contains(&final_byte) {
                    self.apply_csi(&seq[2..j], final_byte);
                    Some(j + 1)
                } else {
                    // Malformed CSI: drop the introducer plus bytes seen so far.
                    Some(j)
                }
            }
            ']' | 'P' | 'X' | '^' | '_' => {
                let mut j = 2;
                loop {
                    let c = *seq.get(j)?;
                    if c == '\x07' {
                        return Some(j + 1);
                    }
                    if c == '\x1b' {
                        let next = *seq.get(j + 1)?;
                        return Some(if next == '\\' { j + 2 } else { j });
                    }
                    j += 1;
                }
            }
            '(' | ')' | '*' | '+' | '#' | '%' => {
                seq.get(2)?;
                Some(3)
            }
            '7' => {
                self.saved_cursor = (self.cursor_row, self.cursor_col);
                Some(2)
            }
            '8' => {
                self.restore_cursor();
                Some(2)
            }
            'D' => {
                self.wrap_pending = false;
                self.newline_keep_col();
                Some(2)
            }
            'E' => {
                self.wrap_pending = false;
                self.newline();
                Some(2)
            }
            'M' => {
                self.wrap_pending = false;
                self.cursor_row = self.cursor_row.saturating_sub(1);
                Some(2)
            }
            _ => Some(2),
        }
    }

    fn restore_cursor(&mut self) {
        self.wrap_pending = false;
        self.cursor_row = self.saved_cursor.0.min(self.rows - 1);
        self.cursor_col = self.saved_cursor.1.min(self.cols - 1);
    }

    fn apply_csi(&mut self, params: &[char], final_byte: char) {
        let raw: String = params.iter().collect();
        // DEC private modes (`?25l`, `?1049h`, `?2004h`, ...) and intermediates (`ESC [ 2 SP q`).
        if raw.starts_with(['?', '>', '<', '='])
            || raw.chars().any(|c| ('\u{20}'..='\u{2f}').contains(&c))
        {
            return;
        }
        let nums: Vec<Option<u16>> = raw.split(';').map(|p| p.parse::<u16>().ok()).collect();
        let arg = |idx: usize| nums.get(idx).copied().flatten();
        // Movement counts and 1-based coordinates treat 0/missing as 1.
        let count = |idx: usize| arg(idx).filter(|&v| v != 0).unwrap_or(1);
        let mode = arg(0).unwrap_or(0);

        match final_byte {
            'H' | 'f' => {
                self.wrap_pending = false;
                self.cursor_row = (count(0) - 1).min(self.rows - 1);
                self.cursor_col = (count(1) - 1).min(self.cols - 1);
            }
            'A' | 'F' => {
                self.wrap_pending = false;
                self.cursor_row = self.cursor_row.saturating_sub(count(0));
                if final_byte == 'F' {
                    self.cursor_col = 0;
                }
            }
            'B' | 'E' => {
                self.wrap_pending = false;
                self.cursor_row = self.cursor_row.saturating_add(count(0)).min(self.rows - 1);
                if final_byte == 'E' {
                    self.cursor_col = 0;
                }
            }
            'C' => {
                self.wrap_pending = false;
                self.cursor_col = self.cursor_col.saturating_add(count(0)).min(self.cols - 1);
            }
            'D' => {
                self.wrap_pending = false;
                self.cursor_col = self.cursor_col.saturating_sub(count(0));
            }
            'G' | '`' => {
                self.wrap_pending = false;
                self.cursor_col = (count(0) - 1).min(self.cols - 1);
            }
            'd' => {
                self.wrap_pending = false;
                self.cursor_row = (count(0) - 1).min(self.rows - 1);
            }
            'J' => self.erase_screen(mode),
            'K' => self.erase_line(mode),
            's' => self.saved_cursor = (self.cursor_row, self.cursor_col),
            'u' => self.restore_cursor(),
            // `m` (SGR colours/attributes) and every other final byte are consumed silently.
            _ => {}
        }
    }

    fn erase_screen(&mut self, mode: u16) {
        let row = usize::from(self.cursor_row);
        let col = usize::from(self.cursor_col);
        match mode {
            0 => {
                if let Some(line) = self.cells.get_mut(row) {
                    let start = col.min(line.len());
                    line[start..].fill(' ');
                }
                for line in self.cells.iter_mut().skip(row + 1) {
                    line.fill(' ');
                }
            }
            1 => {
                for line in self.cells.iter_mut().take(row) {
                    line.fill(' ');
                }
                if let Some(line) = self.cells.get_mut(row) {
                    let end = (col + 1).min(line.len());
                    line[..end].fill(' ');
                }
            }
            // 2J / 3J: wipe the whole viewport and home the cursor.
            _ => self.clear(),
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let row = usize::from(self.cursor_row);
        let col = usize::from(self.cursor_col);
        let Some(line) = self.cells.get_mut(row) else {
            return;
        };
        match mode {
            0 => {
                let start = col.min(line.len());
                line[start..].fill(' ');
            }
            1 => {
                let end = (col + 1).min(line.len());
                line[..end].fill(' ');
            }
            _ => line.fill(' '),
        }
    }

    fn newline(&mut self) {
        self.cursor_col = 0;
        self.newline_keep_col();
    }

    fn newline_keep_col(&mut self) {
        if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        } else if !self.cells.is_empty() {
            self.cells.remove(0);
            self.cells.push(vec![' '; usize::from(self.cols)]);
        }
    }

    pub fn render_lines(&self) -> Vec<String> {
        self.cells
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DashboardUiState {
    pub connected: bool,
    pub active_tab: DashboardTab,
    pub active_session_id: Option<String>,
    pub profile: String,
    pub skin_name: String,
    pub transcript: Vec<String>,
    /// True while the last transcript entry is an in-progress assistant message.
    #[serde(default)]
    pub streaming: bool,
    pub status: Option<StatusSnapshot>,
    pub terminal: TerminalScreenBuffer,
    pub kanban_cards: Vec<KanbanCardView>,
    pub cron_jobs: Vec<CronJobView>,
    pub skills: Vec<SkillSummaryView>,
}

impl DashboardUiState {
    pub fn apply_event(&mut self, event_json: &str) -> Result<(), String> {
        let ev: GatewayEvent =
            serde_json::from_str(event_json).map_err(|e| format!("invalid event: {e}"))?;
        match ev {
            GatewayEvent::GatewayReady {
                profile, skin_name, ..
            } => {
                self.connected = true;
                self.profile = profile;
                self.skin_name = skin_name;
            }
            GatewayEvent::MessageDelta { delta, .. } => {
                match self.transcript.last_mut() {
                    Some(last) if self.streaming => last.push_str(&delta),
                    _ => self.transcript.push(delta),
                }
                self.streaming = true;
            }
            GatewayEvent::MessageComplete { content, .. } => {
                match self.transcript.last_mut() {
                    Some(last) if self.streaming => *last = content,
                    _ => self.transcript.push(content),
                }
                self.streaming = false;
            }
            GatewayEvent::ToolStart { name, .. } => {
                self.streaming = false;
                self.transcript.push(format!("[tool start: {name}]"));
            }
            GatewayEvent::ToolComplete { name, ok, .. } => {
                self.streaming = false;
                self.transcript.push(format!(
                    "[tool {}: {}]",
                    name,
                    if ok { "ok" } else { "err" }
                ));
            }
            GatewayEvent::RequestCancel { .. } => {
                self.streaming = false;
            }
            GatewayEvent::ThinkingDelta { .. } => {}
        }
        Ok(())
    }

    pub fn build_prompt_rpc(&self, id: u64, prompt: &str) -> String {
        let req = RpcRequest::new(
            id,
            "prompt.submit",
            serde_json::to_value(PromptSubmitParams {
                session_id: self
                    .active_session_id
                    .clone()
                    .unwrap_or_else(|| "default-web".to_string()),
                prompt: prompt.to_string(),
                steer: false,
            })
            .unwrap_or(serde_json::Value::Null),
        );
        serde_json::to_string(&req).unwrap_or_default()
    }

    pub fn kanban_by_status(&self) -> BTreeMap<String, Vec<KanbanCardView>> {
        let mut grouped: BTreeMap<String, Vec<KanbanCardView>> = BTreeMap::new();
        for card in &self.kanban_cards {
            grouped
                .entry(card.status.clone())
                .or_default()
                .push(card.clone());
        }
        grouped
    }

    pub fn slash_commands_json(&self) -> String {
        serde_json::to_string(&default_command_catalog()).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn render_html(&self) -> String {
        let term = self.terminal.render_lines().join("\n");
        let transcript = self.transcript.join("\n---\n");
        format!(
            "<div data-profile=\"{}\" data-tab=\"{:?}\" data-connected=\"{}\">\
             <pre class=\"transcript\">{}</pre>\
             <pre class=\"terminal\">{}</pre>\
             <div class=\"counts\">kanban={} cron={} skills={}</div>\
             </div>",
            self.profile,
            self.active_tab,
            self.connected,
            transcript,
            term,
            self.kanban_cards.len(),
            self.cron_jobs.len(),
            self.skills.len()
        )
    }
}

#[derive(Default)]
pub struct WasmRuntime {
    pub ui: DashboardUiState,
    pub last_output: Vec<u8>,
}

impl WasmRuntime {
    pub fn feed_pty_str(&mut self, text: &str) -> usize {
        self.ui.terminal.feed_text(text);
        let rendered = self.ui.terminal.render_lines().join("\n");
        self.last_output = rendered.into_bytes();
        self.last_output.len()
    }

    pub fn resize_terminal(&mut self, cols: u16, rows: u16) -> usize {
        let frame = self.ui.terminal.resize(cols, rows);
        self.last_output = frame.into_bytes();
        self.last_output.len()
    }

    pub fn apply_event_json(&mut self, json_str: &str) -> usize {
        if let Err(err) = self.ui.apply_event(json_str) {
            self.last_output = err.into_bytes();
            return 0;
        }
        self.last_output = self.ui.transcript.join("\n").into_bytes();
        self.last_output.len()
    }
}

fn runtime_cell() -> &'static Mutex<WasmRuntime> {
    static RT: OnceLock<Mutex<WasmRuntime>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(WasmRuntime::default()))
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn saif_wasm_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// # Safety
/// `ptr` must have been allocated by `saif_wasm_alloc` with identical `cap` and not yet freed.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub unsafe extern "C" fn saif_wasm_dealloc(ptr: *mut u8, cap: usize) {
    if !ptr.is_null() && cap > 0 {
        drop(unsafe { Vec::from_raw_parts(ptr, 0, cap) });
    }
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn saif_ui_init() -> u32 {
    if let Ok(mut rt) = runtime_cell().lock() {
        *rt = WasmRuntime::default();
        return 1;
    }
    0
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn saif_ui_resize_pack(cols: u16, rows: u16) -> u32 {
    (u32::from(cols) << 16) | u32::from(rows)
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn saif_ui_resize(cols: u16, rows: u16) -> usize {
    let Ok(mut rt) = runtime_cell().lock() else {
        return 0;
    };
    rt.resize_terminal(cols, rows)
}

/// # Safety
/// `ptr` must point to `len` valid readable bytes in WASM linear memory.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub unsafe extern "C" fn saif_ui_feed_pty(ptr: *const u8, len: usize) -> usize {
    if ptr.is_null() {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf8_lossy(slice);
    let Ok(mut rt) = runtime_cell().lock() else {
        return 0;
    };
    rt.feed_pty_str(&text)
}

/// # Safety
/// `ptr` must point to `len` valid readable bytes in WASM linear memory.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub unsafe extern "C" fn saif_ui_apply_event(ptr: *const u8, len: usize) -> usize {
    if ptr.is_null() {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf8_lossy(slice);
    let Ok(mut rt) = runtime_cell().lock() else {
        return 0;
    };
    rt.apply_event_json(&text)
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn saif_ui_output_ptr() -> *const u8 {
    let Ok(rt) = runtime_cell().lock() else {
        return std::ptr::null();
    };
    rt.last_output.as_ptr()
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn saif_ui_output_len() -> usize {
    let Ok(rt) = runtime_cell().lock() else {
        return 0;
    };
    rt.last_output.len()
}

/// Touch runtime cell on non-wasm targets so host tests/clippy keep zero dead-code warnings.
pub fn init_host_runtime() -> usize {
    runtime_cell()
        .lock()
        .map(|rt| rt.ui.terminal.cols as usize)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_ui_terminal_buffer_and_tabs_work() {
        let mut buf = TerminalScreenBuffer::new(20, 4);
        buf.feed_text("hello\r\nworld");
        assert_eq!(buf.render_lines()[0], "hello");
        assert_eq!(buf.render_lines()[1], "world");
        assert_eq!(buf.resize(120, 40), "\x1b[RESIZE:120;40]");
        buf.feed_text("\x1b[2Jfresh");
        assert_eq!(buf.render_lines()[0], "fresh");

        let mut rt = WasmRuntime::default();
        let len = rt.feed_pty_str("prompt> ls\r\nCargo.toml");
        assert!(len > 0);
        let out_str = String::from_utf8(rt.last_output.clone()).unwrap();
        assert!(out_str.contains("prompt> ls"));
        assert!(out_str.contains("Cargo.toml"));

        let rlen = rt.resize_terminal(100, 30);
        assert_eq!(&rt.last_output[..rlen], b"\x1b[RESIZE:100;30]");

        let ev_len =
            rt.apply_event_json(r#"{"type":"message_delta","session_id":"s1","delta":"hi wasm"}"#);
        assert!(ev_len > 0);
        assert!(String::from_utf8_lossy(&rt.last_output).contains("hi wasm"));
        assert!(init_host_runtime() >= 80);

        let mut ui = DashboardUiState {
            active_tab: DashboardTab::Kanban,
            profile: "default".into(),
            ..DashboardUiState::default()
        };
        ui.kanban_cards.push(KanbanCardView {
            id: "1".into(),
            title: "WASM grid".into(),
            status: "ready".into(),
            assignee: None,
            priority: 0,
        });
        assert_eq!(ui.kanban_by_status()["ready"].len(), 1);
        assert!(ui.render_html().contains("kanban=1"));
    }

    fn buf_with(rows: &[&str], cols: u16) -> TerminalScreenBuffer {
        let mut b = TerminalScreenBuffer::new(cols, rows.len() as u16);
        for (i, text) in rows.iter().enumerate() {
            for (j, ch) in text.chars().enumerate() {
                b.cells[i][j] = ch;
            }
        }
        b
    }

    #[test]
    fn csi_cursor_position_h_and_f_are_one_based_and_clamped() {
        let mut b = TerminalScreenBuffer::new(10, 5);
        b.feed_text("\x1b[3;4HX");
        assert_eq!(b.cells[2][3], 'X');
        b.feed_text("\x1b[1;1fY");
        assert_eq!(b.cells[0][0], 'Y');
        // Missing / zero params default to 1.
        b.feed_text("\x1b[HZ");
        assert_eq!(b.cells[0][0], 'Z');
        b.feed_text("\x1b[0;0HW");
        assert_eq!(b.cells[0][0], 'W');
        // Out-of-range jumps clamp to the last row/col.
        b.feed_text("\x1b[99;99HQ");
        assert_eq!(b.cells[4][9], 'Q');
        assert_eq!((b.cursor_row, b.cursor_col), (4, 9));
        b.feed_text("\x1b[;5HR");
        assert_eq!(b.cells[0][4], 'R');
    }

    #[test]
    fn csi_relative_cursor_moves_and_column_absolute() {
        let mut b = TerminalScreenBuffer::new(10, 5);
        b.feed_text("\x1b[3;3H");
        b.feed_text("\x1b[2A");
        assert_eq!((b.cursor_row, b.cursor_col), (0, 2));
        b.feed_text("\x1b[A"); // saturates at the top
        assert_eq!(b.cursor_row, 0);
        b.feed_text("\x1b[2B\x1b[3C");
        assert_eq!((b.cursor_row, b.cursor_col), (2, 5));
        b.feed_text("\x1b[100C\x1b[100B");
        assert_eq!((b.cursor_row, b.cursor_col), (4, 9));
        b.feed_text("\x1b[2D");
        assert_eq!(b.cursor_col, 7);
        b.feed_text("\x1b[200D");
        assert_eq!(b.cursor_col, 0);
        b.feed_text("\x1b[6G");
        assert_eq!(b.cursor_col, 5);
        b.feed_text("\x1b[0G");
        assert_eq!(b.cursor_col, 0);
        b.feed_text("\x1b[99G");
        assert_eq!(b.cursor_col, 9);
    }

    #[test]
    fn csi_erase_screen_modes() {
        let rows = ["aaaaa", "bbbbb", "ccccc"];
        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[J");
        assert_eq!(b.render_lines(), vec!["aaaaa", "bb", ""]);

        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[0J");
        assert_eq!(b.render_lines(), vec!["aaaaa", "bb", ""]);

        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[1J");
        assert_eq!(b.render_lines(), vec!["", "   bb", "ccccc"]);

        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[2J");
        assert_eq!(b.render_lines(), vec!["", "", ""]);
        assert_eq!((b.cursor_row, b.cursor_col), (0, 0));
    }

    #[test]
    fn csi_erase_line_modes() {
        let rows = ["abcde", "fghij"];
        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[K");
        assert_eq!(b.render_lines(), vec!["abcde", "fg"]);

        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[0K");
        assert_eq!(b.render_lines(), vec!["abcde", "fg"]);

        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[1K");
        assert_eq!(b.render_lines(), vec!["abcde", "   ij"]);

        let mut b = buf_with(&rows, 5);
        b.feed_text("\x1b[2;3H\x1b[2K");
        assert_eq!(b.render_lines(), vec!["abcde", ""]);
        assert_eq!((b.cursor_row, b.cursor_col), (1, 2));
    }

    #[test]
    fn tab_advances_to_next_eight_column_stop() {
        let mut b = TerminalScreenBuffer::new(20, 2);
        b.feed_text("a\tb");
        assert_eq!(b.cells[0][8], 'b');
        b.feed_text("\t\tc");
        assert_eq!(b.cells[0][19], 'c'); // clamps to the final column
        let mut b = TerminalScreenBuffer::new(20, 2);
        b.feed_text("12345678\tX");
        assert_eq!(b.cells[0][16], 'X');
    }

    #[test]
    fn dec_private_modes_sgr_and_osc_are_silently_consumed() {
        let mut b = TerminalScreenBuffer::new(20, 3);
        b.feed_text("\x1b[?1049h\x1b[?25l\x1b[?2004hhi\x1b[?25h\x1b[?1049l");
        assert_eq!(b.render_lines()[0], "hi");
        b.feed_text("\x1b[1;38;5;196m!\x1b[0m");
        assert_eq!(b.render_lines()[0], "hi!");
        b.feed_text("\x1b]0;window title\x07ok");
        assert_eq!(b.render_lines()[0], "hi!ok");
        b.feed_text("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\");
        assert_eq!(b.render_lines()[0], "hi!oklink");
        b.feed_text("\x1b(B\x1b[2 q.");
        assert_eq!(b.render_lines()[0], "hi!oklink.");
    }

    #[test]
    fn escape_sequences_split_across_feeds_are_buffered() {
        let mut b = TerminalScreenBuffer::new(10, 4);
        b.feed_text("\x1b[2");
        b.feed_text(";3");
        b.feed_text("HZ");
        assert_eq!(b.cells[1][2], 'Z');
        b.feed_text("\x1b]0;ti");
        b.feed_text("tle\x07Y");
        assert_eq!(b.cells[1][3], 'Y');
        b.feed_text("\x1b");
        b.feed_text("[1;1HQ");
        assert_eq!(b.cells[0][0], 'Q');
    }

    #[test]
    fn last_column_write_defers_wrap_so_bottom_right_cell_does_not_scroll() {
        let mut b = TerminalScreenBuffer::new(4, 2);
        b.feed_text("top\x1b[2;1HABCD");
        assert_eq!(b.render_lines(), vec!["top", "ABCD"]);
        // Next printable char wraps (and scrolls) only now.
        b.feed_text("E");
        assert_eq!(b.render_lines(), vec!["ABCD", "E"]);
    }

    #[test]
    fn ratatui_style_frame_repaint_overwrites_in_place() {
        let mut b = TerminalScreenBuffer::new(12, 3);
        b.feed_text("\x1b[?1049h\x1b[2J\x1b[1;1H\x1b[1mSaif\x1b[0m\x1b[2;1Hold line\x1b[K");
        b.feed_text("\x1b[2;1H\x1b[2Knew\x1b[3;5Hfoot");
        assert_eq!(b.render_lines(), vec!["Saif", "new", "    foot"]);
        b.feed_text("\x1b7\x1b[1;1H\x1b[1;1H>\x1b8Z");
        assert_eq!(b.cells[0][0], '>');
        assert_eq!(b.cells[2][8], 'Z');
    }

    #[test]
    fn message_deltas_stream_into_one_entry_between_tool_events() {
        let mut ui = DashboardUiState::default();
        for ev in [
            r#"{"type":"message_delta","session_id":"s","delta":"Let me "}"#,
            r#"{"type":"message_delta","session_id":"s","delta":"check."}"#,
            r#"{"type":"tool_start","session_id":"s","name":"ls","arguments":{}}"#,
            r#"{"type":"tool_complete","session_id":"s","name":"ls","ok":true,"preview":"x"}"#,
            r#"{"type":"message_delta","session_id":"s","delta":"Done"}"#,
            r#"{"type":"message_complete","session_id":"s","content":"Done."}"#,
        ] {
            ui.apply_event(ev).unwrap();
        }
        assert_eq!(
            ui.transcript,
            vec![
                "Let me check.",
                "[tool start: ls]",
                "[tool ls: ok]",
                "Done."
            ]
        );
        assert!(ui.apply_event("not json").is_err());
    }
}
