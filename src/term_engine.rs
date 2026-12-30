use std::collections::VecDeque;
use std::ffi::CString;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use vte::{Params, Parser, Perform};

pub const DEFAULT_BG: u32 = 0x101215;
pub const DEFAULT_FG: u32 = 0xE6E8EC;

pub const FLAG_BOLD: u16 = 1 << 0;
pub const FLAG_DIM: u16 = 1 << 1;
pub const FLAG_ITALIC: u16 = 1 << 2;
pub const FLAG_UNDERLINE: u16 = 1 << 3;
pub const FLAG_INVERSE: u16 = 1 << 4;

/// Exact 16-color Apple dark palette matching `ui_redesign::default_apple_theme`.
pub const PALETTE_16: [u32; 16] = [
    0x2C3038, // 0 black
    0xFF6961, // 1 red
    0x32D74B, // 2 green
    0xFFD60A, // 3 yellow
    0x64D2FF, // 4 blue
    0xBF5AF2, // 5 magenta
    0x5AC8FA, // 6 cyan
    0xD1D5DB, // 7 white
    0x545B66, // 8 bright black
    0xFF8982, // 9 bright red
    0x5DE372, // 10 bright green
    0xFFE14D, // 11 bright yellow
    0x8EE0FF, // 12 bright blue
    0xD48CF8, // 13 bright magenta
    0x8CE0FF, // 14 bright cyan
    0xFFFFFF, // 15 bright white
];

/// Zero-copy FFI-safe cell (16 bytes) read directly by CoreText/CGContext in `macos_native.m`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: u32,
    pub fg: u32,
    pub bg: u32,
    pub flags: u16,
    pub _pad: u16,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ' as u32,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            flags: 0,
            _pad: 0,
        }
    }
}

pub fn xterm_256_color(idx: u8) -> u32 {
    if idx < 16 {
        return PALETTE_16[idx as usize];
    }
    if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let cvt = |v: u8| if v == 0 { 0u32 } else { 55 + (v as u32) * 40 };
        return (cvt(r) << 16) | (cvt(g) << 8) | cvt(b);
    }
    let gray = 8u32 + ((idx - 232) as u32) * 10;
    (gray << 16) | (gray << 8) | gray
}

#[derive(Clone, Debug)]
pub struct ImagePlacement {
    pub id: u64,
    /// Absolute row index in primary history (`scrollback.len() + row`).
    pub abs_row: isize,
    pub col: usize,
    pub cols: usize,
    pub rows: usize,
    pub file_path: Option<String>,
    pub inline_bytes: Option<Arc<Vec<u8>>>,
}

#[derive(Clone, Copy, Debug)]
struct SavedCursor {
    row: usize,
    col: usize,
    fg: u32,
    bg: u32,
    flags: u16,
}

const MAX_IMAGE_PLACEMENTS: usize = 48;
const MAX_INLINE_IMAGE_BYTES: usize = 4 * 1024 * 1024;

pub struct TermGrid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub max_scrollback: usize,
    pub scroll_offset: usize,
    pub cur_row: usize,
    pub cur_col: usize,
    pub cursor_visible: bool,
    pub app_cursor_keys: bool,
    pub bracketed_paste: bool,
    pub alt_screen: bool,
    pub sync_output: bool,
    sync_started_at: Option<std::time::Instant>,
    sync_snapshot: Vec<Cell>,
    pub title: String,
    pub cwd_hint: Option<String>,
    pub read_only: bool,
    pub dirty: bool,
    /// Selection in viewport coordinates: ((row, col), (row, col))
    pub selection: Option<((usize, usize), (usize, usize))>,

    // Internal SGR & terminal state
    fg: u32,
    bg: u32,
    flags: u16,
    scroll_top: usize,
    scroll_bottom: usize,
    wrap_pending: bool,
    auto_wrap: bool,
    insert_mode: bool,
    last_char: char,
    saved_cursor: SavedCursor,
    alt_saved_cells: Vec<Cell>,
    alt_saved_cursor: SavedCursor,
    // Pending responses to write back to PTY (e.g. DSR CSI 6n)
    pub pending_responses: Vec<u8>,
    // Kitty Graphics Protocol image placements (bounded LRU)
    pub images: Vec<ImagePlacement>,
    next_image_id: u64,
    kitty_chunk_params: String,
    kitty_chunk_payload: Vec<u8>,
}

impl TermGrid {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(2);
        Self {
            cols,
            rows,
            cells: vec![Cell::default(); cols * rows],
            scrollback: VecDeque::new(),
            max_scrollback,
            scroll_offset: 0,
            cur_row: 0,
            cur_col: 0,
            cursor_visible: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            alt_screen: false,
            sync_output: false,
            sync_started_at: None,
            sync_snapshot: Vec::new(),
            title: String::new(),
            cwd_hint: None,
            read_only: false,
            dirty: true,
            selection: None,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            flags: 0,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            wrap_pending: false,
            auto_wrap: true,
            insert_mode: false,
            last_char: ' ',
            saved_cursor: SavedCursor {
                row: 0,
                col: 0,
                fg: DEFAULT_FG,
                bg: DEFAULT_BG,
                flags: 0,
            },
            alt_saved_cells: Vec::new(),
            alt_saved_cursor: SavedCursor {
                row: 0,
                col: 0,
                fg: DEFAULT_FG,
                bg: DEFAULT_BG,
                flags: 0,
            },
            pending_responses: Vec::new(),
            images: Vec::new(),
            next_image_id: 1,
            kitty_chunk_params: String::new(),
            kitty_chunk_payload: Vec::new(),
        }
    }

    pub fn blank_cell(&self) -> Cell {
        Cell {
            ch: ' ' as u32,
            fg: self.fg,
            bg: self.bg,
            flags: 0,
            _pad: 0,
        }
    }

    pub fn reset(&mut self) {
        self.alt_screen = false;
        self.sync_output = false;
        self.sync_started_at = None;
        self.sync_snapshot.clear();
        self.alt_saved_cells.clear();
        self.scrollback.clear();
        self.scroll_offset = 0;
        self.fg = DEFAULT_FG;
        self.bg = DEFAULT_BG;
        self.flags = 0;
        self.cur_row = 0;
        self.cur_col = 0;
        self.cursor_visible = true;
        self.app_cursor_keys = false;
        self.bracketed_paste = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.wrap_pending = false;
        self.auto_wrap = true;
        self.insert_mode = false;
        self.last_char = ' ';
        self.selection = None;
        self.cells.fill(Cell::default());
        self.images.clear();
        self.kitty_chunk_params.clear();
        self.kitty_chunk_payload.clear();
        self.dirty = true;
    }

    /// Returns images currently intersecting the visible viewport, with viewport-relative `(row_f, col)`.
    pub fn visible_images(&self) -> Vec<(u64, isize, usize, usize, usize, Option<String>, Option<Arc<Vec<u8>>>)> {
        if self.alt_screen || self.images.is_empty() {
            return Vec::new();
        }
        let vp_top = (self.scrollback.len() as isize) - (self.scroll_offset as isize);
        let vp_bot = vp_top + (self.rows as isize);
        let mut out = Vec::new();
        for img in &self.images {
            let img_bot = img.abs_row + (img.rows as isize);
            if img_bot > vp_top && img.abs_row < vp_bot {
                out.push((
                    img.id,
                    img.abs_row - vp_top,
                    img.col,
                    img.cols,
                    img.rows,
                    img.file_path.clone(),
                    img.inline_bytes.clone(),
                ));
            }
        }
        out
    }

    pub fn handle_kitty_apc(&mut self, raw: &[u8]) {
        // Strip leading 'G'
        let body = match raw.strip_prefix(b"G") {
            Some(b) => b,
            None => return,
        };
        let (hdr_bytes, payload_bytes) = match body.iter().position(|&b| b == b';') {
            Some(pos) => (&body[..pos], &body[pos + 1..]),
            None => (body, &[][..]),
        };
        let hdr_str = std::str::from_utf8(hdr_bytes).unwrap_or("");

        let mut action = 'T';
        let mut transmission = 'd';
        let mut cols: usize = 0;
        let mut rows: usize = 0;
        let mut more = false;
        let mut quiet: u8 = 0;
        let mut move_cursor = true;

        let effective_hdr = if !self.kitty_chunk_params.is_empty() && hdr_str.trim().is_empty() {
            self.kitty_chunk_params.clone()
        } else {
            if !hdr_str.is_empty() && self.kitty_chunk_params.is_empty() {
                hdr_str.to_string()
            } else if !self.kitty_chunk_params.is_empty() {
                // Continuation chunk may only contain m=0 or m=1
                for kv in hdr_str.split(',') {
                    if let Some((k, v)) = kv.split_once('=') {
                        if k == "m" && v == "1" {
                            more = true;
                        }
                    }
                }
                self.kitty_chunk_params.clone()
            } else {
                String::new()
            }
        };

        for kv in effective_hdr.split(',') {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "a" => action = v.chars().next().unwrap_or('T'),
                    "t" => transmission = v.chars().next().unwrap_or('d'),
                    "c" => cols = v.parse().unwrap_or(0),
                    "r" => rows = v.parse().unwrap_or(0),
                    "m" => {
                        if hdr_str == effective_hdr {
                            more = v == "1";
                        }
                    }
                    "q" => quiet = v.parse().unwrap_or(0),
                    "C" => move_cursor = v != "1",
                    _ => {}
                }
            }
        }

        if action == 'd' {
            self.images.clear();
            self.kitty_chunk_params.clear();
            self.kitty_chunk_payload.clear();
            self.dirty = true;
            return;
        }

        if self.kitty_chunk_params.is_empty() && more {
            self.kitty_chunk_params = hdr_str.to_string();
        }
        if self.kitty_chunk_payload.len() + payload_bytes.len() <= MAX_INLINE_IMAGE_BYTES * 2 {
            self.kitty_chunk_payload.extend_from_slice(payload_bytes);
        }
        if more {
            return;
        }

        let b64 = std::mem::take(&mut self.kitty_chunk_payload);
        self.kitty_chunk_params.clear();
        let decoded = decode_base64(&b64);
        if decoded.is_empty() || decoded.len() > MAX_INLINE_IMAGE_BYTES {
            return;
        }

        let (file_path, inline_bytes) = if transmission == 'f' || transmission == 't' {
            match String::from_utf8(decoded) {
                Ok(p) if !p.is_empty() => (Some(p), None),
                _ => return,
            }
        } else {
            (None, Some(Arc::new(decoded)))
        };

        let img_cols = if cols > 0 { cols.min(self.cols) } else { 16.min(self.cols) };
        let img_rows = if rows > 0 { rows.min(self.rows) } else { 4.min(self.rows) };
        let abs_row = self.scrollback.len() as isize + self.cur_row as isize;
        let col = self.cur_col;

        let id = self.next_image_id;
        self.next_image_id = self.next_image_id.wrapping_add(1).max(1);

        if self.images.len() >= MAX_IMAGE_PLACEMENTS {
            self.images.remove(0);
        }
        self.images.push(ImagePlacement {
            id,
            abs_row,
            col,
            cols: img_cols,
            rows: img_rows,
            file_path,
            inline_bytes,
        });

        if move_cursor {
            self.cur_col = (self.cur_col + img_cols).min(self.cols.saturating_sub(1));
        }
        if quiet == 0 {
            let ok = format!("\x1b_Gi={};OK\x1b\\", id);
            self.pending_responses.extend_from_slice(ok.as_bytes());
        }
        self.dirty = true;
    }

    /// Extracts up to `max_lines` of recent scrollback + visible screen lines for session save.
    pub fn recent_lines(&self, max_lines: usize) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        for line in &self.scrollback {
            let s: String = line
                .iter()
                .map(|c| char::from_u32(c.ch).unwrap_or(' '))
                .collect();
            all.push(s.trim_end().to_string());
        }
        for r in 0..self.rows {
            let start = r * self.cols;
            let s: String = self.cells[start..start + self.cols]
                .iter()
                .map(|c| char::from_u32(c.ch).unwrap_or(' '))
                .collect();
            all.push(s.trim_end().to_string());
        }
        while all.last().is_some_and(|l| l.is_empty()) {
            all.pop();
        }
        if all.len() > max_lines {
            all.drain(..all.len() - max_lines);
        }
        all
    }

    /// Preloads saved session history into scrollback + top of screen in subtle dimmed style.
    pub fn preload_history(&mut self, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        let dim_fg: u32 = 0x8A919C;
        for line in lines {
            let mut row: Vec<Cell> = line
                .chars()
                .take(self.cols)
                .map(|ch| Cell {
                    ch: ch as u32,
                    fg: dim_fg,
                    bg: DEFAULT_BG,
                    flags: 0,
                    _pad: 0,
                })
                .collect();
            while row.len() < self.cols {
                row.push(Cell::default());
            }
            if self.scrollback.len() >= self.max_scrollback && self.max_scrollback > 0 {
                self.scrollback.pop_front();
            }
            self.scrollback.push_back(row);
        }
        // Show the last few lines right above the new shell prompt so context is immediately visible
        let preview = lines.len().min(self.rows.saturating_sub(3)).min(12);
        let start_idx = lines.len().saturating_sub(preview);
        for (r, line) in lines[start_idx..].iter().enumerate() {
            for (c, ch) in line.chars().take(self.cols).enumerate() {
                self.cells[r * self.cols + c] = Cell {
                    ch: ch as u32,
                    fg: dim_fg,
                    bg: DEFAULT_BG,
                    flags: 0,
                    _pad: 0,
                };
            }
        }
        self.cur_row = preview.min(self.rows.saturating_sub(1));
        self.cur_col = 0;
        self.dirty = true;
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(2);
        let new_rows = new_rows.max(2);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        let mut next = vec![Cell::default(); new_cols * new_rows];
        let copy_rows = self.rows.min(new_rows);
        let copy_cols = self.cols.min(new_cols);
        for r in 0..copy_rows {
            for c in 0..copy_cols {
                next[r * new_cols + c] = self.cells[r * self.cols + c];
            }
        }
        self.cols = new_cols;
        self.rows = new_rows;
        self.cells = next;
        self.sync_output = false;
        self.sync_started_at = None;
        self.sync_snapshot.clear();
        self.cur_row = self.cur_row.min(new_rows - 1);
        self.cur_col = self.cur_col.min(new_cols - 1);
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.wrap_pending = false;
        self.selection = None;
        self.dirty = true;
    }

    pub fn scroll_view(&mut self, delta_lines: isize) {
        if self.alt_screen {
            self.scroll_offset = 0;
            return;
        }
        let max_off = self.scrollback.len();
        let next = (self.scroll_offset as isize + delta_lines).clamp(0, max_off as isize) as usize;
        if next != self.scroll_offset {
            self.scroll_offset = next;
            self.dirty = true;
        }
    }

    /// Fills `out` with the exact `rows * cols` cells visible at `scroll_offset`.
    pub fn snapshot_viewport(&self, out: &mut Vec<Cell>) {
        out.clear();
        let total = self.rows * self.cols;
        out.reserve(total);
        // During DEC Mode 2026 Synchronized Output (up to 120ms safety cap), serve the last
        // completed atomic frame so half-cleared/half-written TUI updates never flicker.
        if self.sync_output
            && self.sync_snapshot.len() == total
            && self
                .sync_started_at
                .is_some_and(|t| t.elapsed().as_millis() < 120)
        {
            out.extend_from_slice(&self.sync_snapshot);
            return;
        }
        if self.scroll_offset == 0 || self.alt_screen {
            out.extend_from_slice(&self.cells);
            return;
        }
        let sb_len = self.scrollback.len();
        let off = self.scroll_offset.min(sb_len);
        for r in 0..self.rows {
            if r < off {
                let sb_idx = sb_len - off + r;
                if let Some(line) = self.scrollback.get(sb_idx) {
                    let take = line.len().min(self.cols);
                    out.extend_from_slice(&line[..take]);
                    for _ in take..self.cols {
                        out.push(Cell::default());
                    }
                } else {
                    for _ in 0..self.cols {
                        out.push(Cell::default());
                    }
                }
            } else {
                let live_r = r - off;
                let start = live_r * self.cols;
                out.extend_from_slice(&self.cells[start..start + self.cols]);
            }
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let ((r0, c0), (r1, c1)) = self.selection?;
        let (sr, sc, er, ec) = if (r0, c0) <= (r1, c1) {
            (r0, c0, r1, c1)
        } else {
            (r1, c1, r0, c0)
        };
        let mut view = Vec::new();
        self.snapshot_viewport(&mut view);
        let mut out = String::new();
        for r in sr..=er.min(self.rows.saturating_sub(1)) {
            let start_c = if r == sr { sc } else { 0 };
            let end_c = if r == er {
                ec.min(self.cols.saturating_sub(1))
            } else {
                self.cols.saturating_sub(1)
            };
            let mut line = String::new();
            for c in start_c..=end_c {
                let ch = char::from_u32(view[r * self.cols + c].ch).unwrap_or(' ');
                line.push(ch);
            }
            out.push_str(line.trim_end());
            if r < er {
                out.push('\n');
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn scroll_up_region(&mut self, top: usize, bottom: usize, n: usize) {
        if top > bottom || bottom >= self.rows || n == 0 {
            return;
        }
        let n = n.min(bottom - top + 1);
        // Save scrolled-off lines to scrollback only for full-screen primary buffer
        if !self.alt_screen && top == 0 && bottom == self.rows - 1 && self.max_scrollback > 0 {
            for r in 0..n {
                let start = r * self.cols;
                let line = self.cells[start..start + self.cols].to_vec();
                if self.scrollback.len() >= self.max_scrollback {
                    self.scrollback.pop_front();
                    for img in &mut self.images {
                        img.abs_row -= 1;
                    }
                    self.images.retain(|img| img.abs_row + (img.rows as isize) > 0);
                }
                self.scrollback.push_back(line);
            }
        }
        for r in top..=(bottom - n) {
            let dst = r * self.cols;
            let src = (r + n) * self.cols;
            self.cells.copy_within(src..src + self.cols, dst);
        }
        let blank = self.blank_cell();
        for r in (bottom + 1 - n)..=bottom {
            let start = r * self.cols;
            self.cells[start..start + self.cols].fill(blank);
        }
    }

    fn scroll_down_region(&mut self, top: usize, bottom: usize, n: usize) {
        if top > bottom || bottom >= self.rows || n == 0 {
            return;
        }
        let n = n.min(bottom - top + 1);
        for r in (top + n..=bottom).rev() {
            let dst = r * self.cols;
            let src = (r - n) * self.cols;
            self.cells.copy_within(src..src + self.cols, dst);
        }
        let blank = self.blank_cell();
        for r in top..(top + n) {
            let start = r * self.cols;
            self.cells[start..start + self.cols].fill(blank);
        }
    }

    fn line_feed(&mut self) {
        self.wrap_pending = false;
        if self.cur_row == self.scroll_bottom {
            self.scroll_up_region(self.scroll_top, self.scroll_bottom, 1);
        } else if self.cur_row + 1 < self.rows {
            self.cur_row += 1;
        }
    }

    fn enter_alt_screen(&mut self) {
        if self.alt_screen {
            return;
        }
        self.alt_saved_cells = self.cells.clone();
        self.alt_saved_cursor = SavedCursor {
            row: self.cur_row,
            col: self.cur_col,
            fg: self.fg,
            bg: self.bg,
            flags: self.flags,
        };
        self.alt_screen = true;
        self.scroll_offset = 0;
        self.selection = None;
        self.cells.fill(Cell::default());
        self.cur_row = 0;
        self.cur_col = 0;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
    }

    fn leave_alt_screen(&mut self) {
        if !self.alt_screen {
            return;
        }
        self.alt_screen = false;
        if self.alt_saved_cells.len() == self.cells.len() {
            self.cells = std::mem::take(&mut self.alt_saved_cells);
        } else {
            self.cells.fill(Cell::default());
            self.alt_saved_cells.clear();
        }
        let s = self.alt_saved_cursor;
        self.cur_row = s.row.min(self.rows.saturating_sub(1));
        self.cur_col = s.col.min(self.cols.saturating_sub(1));
        self.fg = s.fg;
        self.bg = s.bg;
        self.flags = s.flags;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.selection = None;
    }

    fn apply_sgr(&mut self, params: &Params) {
        let mut iter = params.iter();
        let mut any = false;
        while let Some(sub) = iter.next() {
            any = true;
            let code = sub.first().copied().unwrap_or(0);
            match code {
                0 => {
                    self.fg = DEFAULT_FG;
                    self.bg = DEFAULT_BG;
                    self.flags = 0;
                }
                1 => self.flags |= FLAG_BOLD,
                2 => self.flags |= FLAG_DIM,
                3 => self.flags |= FLAG_ITALIC,
                4 => self.flags |= FLAG_UNDERLINE,
                7 => self.flags |= FLAG_INVERSE,
                22 => self.flags &= !(FLAG_BOLD | FLAG_DIM),
                23 => self.flags &= !FLAG_ITALIC,
                24 => self.flags &= !FLAG_UNDERLINE,
                27 => self.flags &= !FLAG_INVERSE,
                30..=37 => self.fg = PALETTE_16[(code - 30) as usize],
                38 => {
                    let mode = sub.get(1).copied().or_else(|| iter.next().and_then(|s| s.first().copied()));
                    match mode {
                        Some(5) => {
                            if let Some(idx) = sub.get(2).copied().or_else(|| iter.next().and_then(|s| s.first().copied())) {
                                self.fg = xterm_256_color(idx.min(255) as u8);
                            }
                        }
                        Some(2) => {
                            let r = sub.get(2).copied().or_else(|| iter.next().and_then(|s| s.first().copied())).unwrap_or(0).min(255) as u32;
                            let g = sub.get(3).copied().or_else(|| iter.next().and_then(|s| s.first().copied())).unwrap_or(0).min(255) as u32;
                            let b = sub.get(4).copied().or_else(|| iter.next().and_then(|s| s.first().copied())).unwrap_or(0).min(255) as u32;
                            self.fg = (r << 16) | (g << 8) | b;
                        }
                        _ => {}
                    }
                }
                39 => self.fg = DEFAULT_FG,
                40..=47 => self.bg = PALETTE_16[(code - 40) as usize],
                48 => {
                    let mode = sub.get(1).copied().or_else(|| iter.next().and_then(|s| s.first().copied()));
                    match mode {
                        Some(5) => {
                            if let Some(idx) = sub.get(2).copied().or_else(|| iter.next().and_then(|s| s.first().copied())) {
                                self.bg = xterm_256_color(idx.min(255) as u8);
                            }
                        }
                        Some(2) => {
                            let r = sub.get(2).copied().or_else(|| iter.next().and_then(|s| s.first().copied())).unwrap_or(0).min(255) as u32;
                            let g = sub.get(3).copied().or_else(|| iter.next().and_then(|s| s.first().copied())).unwrap_or(0).min(255) as u32;
                            let b = sub.get(4).copied().or_else(|| iter.next().and_then(|s| s.first().copied())).unwrap_or(0).min(255) as u32;
                            self.bg = (r << 16) | (g << 8) | b;
                        }
                        _ => {}
                    }
                }
                49 => self.bg = DEFAULT_BG,
                90..=97 => self.fg = PALETTE_16[(code - 90 + 8) as usize],
                100..=107 => self.bg = PALETTE_16[(code - 100 + 8) as usize],
                _ => {}
            }
        }
        if !any {
            self.fg = DEFAULT_FG;
            self.bg = DEFAULT_BG;
            self.flags = 0;
        }
    }
}

fn is_zero_width_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x0300..=0x036F   // Combining Diacritical Marks
        | 0x1AB0..=0x1AFF // Combining Diacritical Marks Extended
        | 0x1DC0..=0x1DFF // Combining Diacritical Marks Supplement
        | 0x200B..=0x200F // Zero-width space / joiners / directional marks
        | 0x202A..=0x202E // Bidi embeddings
        | 0x2060..=0x206F // Word joiner / invisible operators
        | 0x20D0..=0x20FF // Combining Marks for Symbols
        | 0xFE00..=0xFE0F // Variation Selectors
        | 0xFE20..=0xFE2F // Combining Half Marks
        | 0xFEFF          // BOM / ZWNBSP
        | 0xE0100..=0xE01EF // Variation Selectors Supplement
    )
}

fn is_wide_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x1100..=0x115F
        | 0x2329..=0x232A
        | 0x2E80..=0x303E
        | 0x3040..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F680..=0x1F6FF
        | 0x1F900..=0x1F9FF
        | 0x1FA70..=0x1FAFF
        | 0x20000..=0x2FFFD
        | 0x30000..=0x3FFFD
    )
}

impl Perform for TermGrid {
    fn print(&mut self, c: char) {
        if is_zero_width_char(c) {
            return;
        }
        self.last_char = c;
        let wide = is_wide_char(c);
        if self.wrap_pending {
            if self.auto_wrap {
                self.cur_col = 0;
                self.line_feed();
            } else {
                self.wrap_pending = false;
            }
        }
        if wide && self.cur_col + 1 >= self.cols {
            if self.auto_wrap {
                self.cur_col = 0;
                self.line_feed();
            } else {
                return;
            }
        }
        let idx = self.cur_row * self.cols + self.cur_col;
        if self.insert_mode {
            let shift = if wide { 2 } else { 1 };
            let row_start = self.cur_row * self.cols;
            for c in (self.cur_col + shift..self.cols).rev() {
                self.cells[row_start + c] = self.cells[row_start + c - shift];
            }
        }
        if idx < self.cells.len() {
            self.cells[idx] = Cell {
                ch: c as u32,
                fg: self.fg,
                bg: self.bg,
                flags: self.flags,
                _pad: 0,
            };
        }
        if wide {
            let trail = idx + 1;
            if trail < self.cells.len() {
                self.cells[trail] = Cell {
                    ch: ' ' as u32,
                    fg: self.fg,
                    bg: self.bg,
                    flags: self.flags,
                    _pad: 0,
                };
            }
            if self.cur_col + 2 >= self.cols {
                self.cur_col = self.cols - 1;
                self.wrap_pending = self.auto_wrap;
            } else {
                self.cur_col += 2;
            }
        } else if self.cur_col + 1 >= self.cols {
            self.wrap_pending = self.auto_wrap;
        } else {
            self.cur_col += 1;
        }
        self.dirty = true;
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x08 => {
                self.wrap_pending = false;
                self.cur_col = self.cur_col.saturating_sub(1);
            }
            0x09 => {
                self.wrap_pending = false;
                let next_tab = ((self.cur_col / 8) + 1) * 8;
                self.cur_col = next_tab.min(self.cols.saturating_sub(1));
            }
            0x0A..=0x0C => self.line_feed(),
            0x0D => {
                self.wrap_pending = false;
                self.cur_col = 0;
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() < 2 {
            return;
        }
        match params[0] {
            b"0" | b"2" => {
                if let Ok(t) = std::str::from_utf8(params[1]) {
                    self.title = t.to_string();
                }
            }
            b"7" => {
                if let Ok(uri) = std::str::from_utf8(params[1]) {
                    if let Some(rest) = uri.strip_prefix("file://") {
                        if let Some(idx) = rest.find('/') {
                            self.cwd_hint = Some(rest[idx..].to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        let p = |i: usize, def: usize| -> usize {
            params
                .iter()
                .nth(i)
                .and_then(|s| s.first().copied())
                .map(|v| if v == 0 { def } else { v as usize })
                .unwrap_or(def)
        };
        let p0 = |i: usize| -> usize {
            params
                .iter()
                .nth(i)
                .and_then(|s| s.first().copied())
                .map(|v| v as usize)
                .unwrap_or(0)
        };

        let is_priv = intermediates == b"?";
        let is_plain = intermediates.is_empty();
        // DECRQM: CSI ? <mode> $ p -> report DEC private mode status (e.g. 2026 Synchronized Output)
        if intermediates == b"?$" && action == 'p' {
            let mode = p0(0);
            let status = match mode {
                2026 => if self.sync_output { 1 } else { 2 },
                1049 | 47 | 1047 => if self.alt_screen { 1 } else { 2 },
                2004 => if self.bracketed_paste { 1 } else { 2 },
                25 => if self.cursor_visible { 1 } else { 2 },
                7 => if self.auto_wrap { 1 } else { 2 },
                1 => if self.app_cursor_keys { 1 } else { 2 },
                _ => 0,
            };
            let resp = format!("\x1b[?{mode};{status}$y");
            self.pending_responses.extend_from_slice(resp.as_bytes());
            return;
        }

        match action {
            'A' if is_plain => {
                self.wrap_pending = false;
                self.cur_row = self.cur_row.saturating_sub(p(0, 1));
            }
            'B' | 'e' if is_plain => {
                self.wrap_pending = false;
                self.cur_row = (self.cur_row + p(0, 1)).min(self.rows - 1);
            }
            'C' | 'a' if is_plain => {
                self.wrap_pending = false;
                self.cur_col = (self.cur_col + p(0, 1)).min(self.cols - 1);
            }
            'D' if is_plain => {
                self.wrap_pending = false;
                self.cur_col = self.cur_col.saturating_sub(p(0, 1));
            }
            'E' if is_plain => {
                self.wrap_pending = false;
                self.cur_row = (self.cur_row + p(0, 1)).min(self.rows - 1);
                self.cur_col = 0;
            }
            'F' if is_plain => {
                self.wrap_pending = false;
                self.cur_row = self.cur_row.saturating_sub(p(0, 1));
                self.cur_col = 0;
            }
            'G' | '`' if is_plain => {
                self.wrap_pending = false;
                self.cur_col = p(0, 1).saturating_sub(1).min(self.cols - 1);
            }
            'H' | 'f' if is_plain => {
                self.wrap_pending = false;
                self.cur_row = p(0, 1).saturating_sub(1).min(self.rows - 1);
                self.cur_col = p(1, 1).saturating_sub(1).min(self.cols - 1);
            }
            'd' if is_plain => {
                self.wrap_pending = false;
                self.cur_row = p(0, 1).saturating_sub(1).min(self.rows - 1);
            }
            'I' if is_plain => {
                // CHT: Cursor Forward Tabulation n stops
                self.wrap_pending = false;
                let n = p(0, 1);
                let next_tab = ((self.cur_col / 8) + n) * 8;
                self.cur_col = next_tab.min(self.cols - 1);
            }
            'Z' if is_plain => {
                // CBT: Cursor Backward Tabulation n stops
                self.wrap_pending = false;
                let n = p(0, 1);
                let col = if self.cur_col % 8 == 0 {
                    self.cur_col.saturating_sub(n * 8)
                } else {
                    (self.cur_col / 8).saturating_sub(n - 1) * 8
                };
                self.cur_col = col;
            }
            'b' if is_plain => {
                // REP: Repeat preceding graphic character n times
                let n = p(0, 1).min(self.cols * self.rows);
                let ch = self.last_char;
                for _ in 0..n {
                    self.print(ch);
                }
            }
            'J' if is_plain || is_priv => {
                self.wrap_pending = false;
                let blank = self.blank_cell();
                match p0(0) {
                    0 => {
                        let start = self.cur_row * self.cols + self.cur_col;
                        self.cells[start..].fill(blank);
                    }
                    1 => {
                        let end = (self.cur_row * self.cols + self.cur_col + 1).min(self.cells.len());
                        self.cells[..end].fill(blank);
                    }
                    2 => self.cells.fill(blank),
                    3 => {
                        self.cells.fill(blank);
                        self.scrollback.clear();
                        self.scroll_offset = 0;
                    }
                    _ => {}
                }
            }
            'K' if is_plain || is_priv => {
                self.wrap_pending = false;
                let blank = self.blank_cell();
                let row_start = self.cur_row * self.cols;
                let row_end = row_start + self.cols;
                match p0(0) {
                    0 => self.cells[row_start + self.cur_col..row_end].fill(blank),
                    1 => self.cells[row_start..=row_start + self.cur_col].fill(blank),
                    2 => self.cells[row_start..row_end].fill(blank),
                    _ => {}
                }
            }
            'L' if is_plain => {
                self.wrap_pending = false;
                self.cur_col = 0;
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    self.scroll_down_region(self.cur_row, self.scroll_bottom, p(0, 1));
                }
            }
            'M' if is_plain => {
                self.wrap_pending = false;
                self.cur_col = 0;
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    self.scroll_up_region(self.cur_row, self.scroll_bottom, p(0, 1));
                }
            }
            'P' if is_plain => {
                self.wrap_pending = false;
                let n = p(0, 1).min(self.cols - self.cur_col);
                let row_start = self.cur_row * self.cols;
                let blank = self.blank_cell();
                for c in self.cur_col..(self.cols - n) {
                    self.cells[row_start + c] = self.cells[row_start + c + n];
                }
                for c in (self.cols - n)..self.cols {
                    self.cells[row_start + c] = blank;
                }
            }
            '@' if is_plain => {
                self.wrap_pending = false;
                let n = p(0, 1).min(self.cols - self.cur_col);
                let row_start = self.cur_row * self.cols;
                let blank = self.blank_cell();
                for c in (self.cur_col + n..self.cols).rev() {
                    self.cells[row_start + c] = self.cells[row_start + c - n];
                }
                for c in self.cur_col..(self.cur_col + n) {
                    self.cells[row_start + c] = blank;
                }
            }
            'X' if is_plain => {
                self.wrap_pending = false;
                let n = p(0, 1).min(self.cols - self.cur_col);
                let start = self.cur_row * self.cols + self.cur_col;
                let blank = self.blank_cell();
                self.cells[start..start + n].fill(blank);
            }
            'S' if is_plain => {
                self.wrap_pending = false;
                self.scroll_up_region(self.scroll_top, self.scroll_bottom, p(0, 1));
            }
            'T' if is_plain => {
                self.wrap_pending = false;
                self.scroll_down_region(self.scroll_top, self.scroll_bottom, p(0, 1));
            }
            'r' if is_plain => {
                let top = p(0, 1).saturating_sub(1).min(self.rows - 1);
                let bottom = p(1, self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bottom {
                    self.scroll_top = top;
                    self.scroll_bottom = bottom;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cur_row = 0;
                self.cur_col = 0;
                self.wrap_pending = false;
            }
            'm' if is_plain => self.apply_sgr(params),
            'c' if is_plain && p0(0) == 0 => {
                self.pending_responses.extend_from_slice(b"\x1b[?62;22c");
            }
            'n' if is_plain => {
                if p0(0) == 6 {
                    let resp = format!("\x1b[{};{}R", self.cur_row + 1, self.cur_col + 1);
                    self.pending_responses.extend_from_slice(resp.as_bytes());
                } else if p0(0) == 5 {
                    self.pending_responses.extend_from_slice(b"\x1b[0n");
                }
            }
            'h' if is_plain => {
                for sub in params.iter() {
                    if sub.first().copied().unwrap_or(0) == 4 {
                        self.insert_mode = true; // IRM: Insert Mode
                    }
                }
            }
            'l' if is_plain => {
                for sub in params.iter() {
                    if sub.first().copied().unwrap_or(0) == 4 {
                        self.insert_mode = false; // IRM: Replace Mode
                    }
                }
            }
            'h' if is_priv => {
                for sub in params.iter() {
                    match sub.first().copied().unwrap_or(0) {
                        1 => self.app_cursor_keys = true,
                        7 => self.auto_wrap = true,
                        25 => self.cursor_visible = true,
                        47 | 1047 | 1049 => self.enter_alt_screen(),
                        2004 => self.bracketed_paste = true,
                        2026 => {
                            if !self.sync_output {
                                self.sync_snapshot = self.cells.clone();
                                self.sync_output = true;
                                self.sync_started_at = Some(std::time::Instant::now());
                            }
                        }
                        _ => {}
                    }
                }
            }
            'l' if is_priv => {
                for sub in params.iter() {
                    match sub.first().copied().unwrap_or(0) {
                        1 => self.app_cursor_keys = false,
                        7 => {
                            self.auto_wrap = false;
                            self.wrap_pending = false;
                        }
                        25 => self.cursor_visible = false,
                        47 | 1047 | 1049 => self.leave_alt_screen(),
                        2004 => self.bracketed_paste = false,
                        2026 => {
                            self.sync_output = false;
                            self.sync_started_at = None;
                            self.sync_snapshot.clear();
                        }
                        _ => {}
                    }
                }
            }
            's' if is_plain => {
                self.saved_cursor = SavedCursor {
                    row: self.cur_row,
                    col: self.cur_col,
                    fg: self.fg,
                    bg: self.bg,
                    flags: self.flags,
                };
            }
            'u' if is_plain => {
                let s = self.saved_cursor;
                self.wrap_pending = false;
                self.cur_row = s.row.min(self.rows - 1);
                self.cur_col = s.col.min(self.cols - 1);
                self.fg = s.fg;
                self.bg = s.bg;
                self.flags = s.flags;
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, byte: u8) {
        match byte {
            b'7' => {
                self.saved_cursor = SavedCursor {
                    row: self.cur_row,
                    col: self.cur_col,
                    fg: self.fg,
                    bg: self.bg,
                    flags: self.flags,
                };
            }
            b'8' => {
                let s = self.saved_cursor;
                self.wrap_pending = false;
                self.cur_row = s.row.min(self.rows - 1);
                self.cur_col = s.col.min(self.cols - 1);
                self.fg = s.fg;
                self.bg = s.bg;
                self.flags = s.flags;
            }
            b'D' => self.line_feed(),
            b'E' => {
                self.cur_col = 0;
                self.line_feed();
            }
            b'M' => {
                self.wrap_pending = false;
                if self.cur_row == self.scroll_top {
                    self.scroll_down_region(self.scroll_top, self.scroll_bottom, 1);
                } else {
                    self.cur_row = self.cur_row.saturating_sub(1);
                }
            }
            b'c' => self.reset(),
            _ => {}
        }
        self.dirty = true;
    }
}

pub struct PtySession {
    pub grid: Arc<Mutex<TermGrid>>,
    pub master_fd: RawFd,
    pub child_pid: libc::pid_t,
    alive: Arc<AtomicBool>,
}

impl PtySession {
    pub fn spawn(
        shell: &str,
        cwd: Option<&str>,
        cols: usize,
        rows: usize,
        max_scrollback: usize,
        on_dirty: impl Fn() + Send + 'static,
        on_exit: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: rows.max(2) as u16,
            ws_col: cols.max(2) as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws as *const libc::winsize as *mut libc::winsize,
            )
        };
        if rc != 0 {
            return Err("openpty failed".to_string());
        }

        let shell_c = CString::new(shell).unwrap_or_else(|_| CString::new("/bin/zsh").unwrap());
        let login_name = format!(
            "-{}",
            shell.rsplit('/').next().unwrap_or("zsh")
        );
        let argv0 = CString::new(login_name).unwrap();
        let cwd_c = cwd.and_then(|s| CString::new(s).ok());

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            return Err("fork failed".to_string());
        }
        if pid == 0 {
            unsafe {
                libc::close(master);
                libc::setsid();
                libc::ioctl(slave, libc::TIOCSCTTY as libc::c_ulong, 0);
                libc::dup2(slave, 0);
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }
                if let Some(ref c) = cwd_c {
                    libc::chdir(c.as_ptr());
                }
                libc::setenv(c"TERM".as_ptr(), c"xterm-256color".as_ptr(), 1);
                libc::setenv(c"COLORTERM".as_ptr(), c"truecolor".as_ptr(), 1);
                if libc::getenv(c"LANG".as_ptr()).is_null() {
                    libc::setenv(c"LANG".as_ptr(), c"en_US.UTF-8".as_ptr(), 1);
                }
                let argv = [argv0.as_ptr(), std::ptr::null()];
                libc::execv(shell_c.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave);
            let flags = libc::fcntl(master, libc::F_GETFD);
            libc::fcntl(master, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }

        let grid = Arc::new(Mutex::new(TermGrid::new(cols, rows, max_scrollback)));
        let alive = Arc::new(AtomicBool::new(true));

        let grid_t = Arc::clone(&grid);
        let alive_t = Arc::clone(&alive);
        thread::spawn(move || {
            let mut parser = Parser::new();
            let mut apc = KittyApcScanner::new();
            let mut buf = [0u8; 8192];
            while alive_t.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd {
                    fd: master,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let pr = unsafe { libc::poll(&mut pfd, 1, 150) };
                if pr < 0 {
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == libc::EINTR {
                        continue;
                    }
                    break;
                }
                if pr == 0 {
                    continue;
                }
                if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                    let n = unsafe {
                        libc::read(master, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                    };
                    if n <= 0 {
                        break;
                    }
                    let (resp, in_sync) = {
                        let mut g = grid_t.lock().unwrap();
                        feed_pty_bytes(&mut parser, &mut apc, &mut g, &buf[..n as usize]);
                        (std::mem::take(&mut g.pending_responses), g.sync_output)
                    };
                    if !resp.is_empty() {
                        unsafe {
                            libc::write(master, resp.as_ptr().cast::<libc::c_void>(), resp.len());
                        }
                    }
                    if !in_sync {
                        on_dirty();
                    }
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                    break;
                }
            }
            alive_t.store(false, Ordering::Relaxed);
            on_exit();
        });

        Ok(Self {
            grid,
            master_fd: master,
            child_pid: pid,
            alive,
        })
    }

    pub fn write_bytes(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        {
            let mut g = self.grid.lock().unwrap();
            if g.read_only {
                return;
            }
            if g.scroll_offset > 0 {
                g.scroll_offset = 0;
                g.dirty = true;
            }
        }
        unsafe {
            libc::write(
                self.master_fd,
                data.as_ptr().cast::<libc::c_void>(),
                data.len(),
            );
        }
    }

    pub fn resize(&self, cols: usize, rows: usize) {
        let cols = cols.max(2);
        let rows = rows.max(2);
        {
            let mut g = self.grid.lock().unwrap();
            if g.cols == cols && g.rows == rows {
                return;
            }
            g.resize(cols, rows);
        }
        let ws = libc::winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ as libc::c_ulong, &ws);
        }
    }

    pub fn cwd(&self) -> Option<String> {
        let fg_pid = unsafe { libc::tcgetpgrp(self.master_fd) };
        if fg_pid > 0 {
            if let Some(c) = crate::platform::process_cwd(fg_pid) {
                return Some(c);
            }
        }
        crate::platform::process_cwd(self.child_pid).or_else(|| {
            self.grid.lock().unwrap().cwd_hint.clone()
        })
    }

    pub fn tty_name(&self) -> Option<String> {
        crate::platform::pty_slave_name(self.master_fd)
    }

    pub fn foreground_pid(&self) -> Option<i32> {
        let fg_pid = unsafe { libc::tcgetpgrp(self.master_fd) };
        if fg_pid > 0 && fg_pid != self.child_pid {
            Some(fg_pid)
        } else {
            None
        }
    }

    pub fn foreground_command(&self) -> Option<Vec<String>> {
        let fg_pid = self.foreground_pid()?;
        crate::platform::process_command(fg_pid)
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        unsafe {
            libc::kill(-self.child_pid, libc::SIGHUP);
            libc::kill(self.child_pid, libc::SIGHUP);
            libc::close(self.master_fd);
            let mut status: libc::c_int = 0;
            libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
        }
    }
}

pub struct KittyApcScanner {
    state: u8, // 0=normal, 1=saw ESC, 2=in APC, 3=in APC saw ESC
    buf: Vec<u8>,
}

impl KittyApcScanner {
    pub fn new() -> Self {
        Self {
            state: 0,
            buf: Vec::new(),
        }
    }
}

pub fn feed_pty_bytes(
    parser: &mut Parser,
    apc: &mut KittyApcScanner,
    grid: &mut TermGrid,
    bytes: &[u8],
) {
    for &b in bytes {
        match apc.state {
            0 => {
                if b == 0x1b {
                    apc.state = 1;
                } else {
                    parser.advance(grid, b);
                }
            }
            1 => {
                if b == b'_' {
                    apc.state = 2;
                    apc.buf.clear();
                } else {
                    apc.state = 0;
                    parser.advance(grid, 0x1b);
                    if b == 0x1b {
                        apc.state = 1;
                    } else {
                        parser.advance(grid, b);
                    }
                }
            }
            2 => {
                if b == 0x1b {
                    apc.state = 3;
                } else if b == 0x07 {
                    // BEL terminator fallback
                    let payload = std::mem::take(&mut apc.buf);
                    apc.state = 0;
                    grid.handle_kitty_apc(&payload);
                } else if apc.buf.len() < MAX_INLINE_IMAGE_BYTES * 2 {
                    apc.buf.push(b);
                }
            }
            3 => {
                if b == b'\\' {
                    let payload = std::mem::take(&mut apc.buf);
                    apc.state = 0;
                    grid.handle_kitty_apc(&payload);
                } else {
                    if apc.buf.len() + 2 < MAX_INLINE_IMAGE_BYTES * 2 {
                        apc.buf.push(0x1b);
                        apc.buf.push(b);
                    }
                    apc.state = 2;
                }
            }
            _ => apc.state = 0,
        }
    }
}

fn decode_base64(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for &b in input {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => continue,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_handles_text_colors_and_scrollback() {
        let mut g = TermGrid::new(10, 3, 50);
        let mut p = Parser::new();
        for &b in b"\x1b[38;2;255;0;128mHi\x1b[0m\r\n2\r\n3\r\n4" {
            p.advance(&mut g, b);
        }
        assert_eq!(g.scrollback.len(), 1);
        assert_eq!(g.scrollback[0][0].ch, 'H' as u32);
        assert_eq!(g.scrollback[0][0].fg, 0xFF0080);
        assert_eq!(g.cells[2 * 10].ch, '4' as u32);
    }

    #[test]
    fn grid_alt_screen_restores_primary() {
        let mut g = TermGrid::new(8, 2, 10);
        let mut p = Parser::new();
        for &b in b"MAIN" {
            p.advance(&mut g, b);
        }
        for &b in b"\x1b[?1049hALT\x1b[?1049l" {
            p.advance(&mut g, b);
        }
        assert_eq!(g.cells[0].ch, 'M' as u32);
        assert_eq!(g.cells[3].ch, 'N' as u32);
    }

    #[test]
    fn grid_supports_irm_and_cbt_cht() {
        let mut g = TermGrid::new(20, 2, 10);
        let mut p = Parser::new();
        // Write "AC", move left 1, enable IRM (\x1b[4h), write "B", disable IRM (\x1b[4l) -> "ABC"
        for &b in b"AC\x1b[D\x1b[4hB\x1b[4l" {
            p.advance(&mut g, b);
        }
        assert_eq!(g.cells[0].ch, 'A' as u32);
        assert_eq!(g.cells[1].ch, 'B' as u32);
        assert_eq!(g.cells[2].ch, 'C' as u32);

        // CHT forward 1 tab stop -> col 8; CBT back 1 tab stop -> col 0
        for &b in b"\x1b[IX\x1b[2ZY" {
            p.advance(&mut g, b);
        }
        assert_eq!(g.cells[8].ch, 'X' as u32);
        assert_eq!(g.cells[0].ch, 'Y' as u32);
    }

    #[test]
    fn kitty_graphics_file_and_delete() {
        let mut g = TermGrid::new(40, 10, 50);
        let mut p = Parser::new();
        let mut apc = KittyApcScanner::new();
        // base64("/tmp/a.jpg") = "L3RtcC9hLmpwZw=="
        feed_pty_bytes(
            &mut p,
            &mut apc,
            &mut g,
            b"\x1b_Ga=T,t=f,f=100,c=16,r=4,q=2;L3RtcC9hLmpwZw==\x1b\\Hello",
        );
        assert_eq!(g.images.len(), 1);
        assert_eq!(g.images[0].file_path.as_deref(), Some("/tmp/a.jpg"));
        assert_eq!(g.images[0].cols, 16);
        assert_eq!(g.images[0].rows, 4);
        assert_eq!(g.cells[16].ch, 'H' as u32);

        feed_pty_bytes(&mut p, &mut apc, &mut g, b"\x1b_Ga=d\x1b\\");
        assert!(g.images.is_empty());
    }
}
