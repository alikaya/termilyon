use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, c_char, c_void};
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::ipc::{IpcCommand, IpcSplitDir};
use crate::term_engine::{Cell, PtySession};

// FFI to src/macos_native.m
unsafe extern "C" {
    fn tm_run_app();
    fn tm_set_font(family_utf8: *const c_char, size: f64);
    fn tm_font_metrics(out_w: *mut f64, out_h: *mut f64);
    fn tm_create_window(win_id: u32, w: f64, h: f64, center_at_cursor: bool);
    fn tm_close_window(win_id: u32);
    fn tm_set_window_title_and_icon(
        win_id: u32,
        title_ptr: *const u8,
        title_len: usize,
        icon_ptr: *const u8,
        icon_len: usize,
        tint_rgb: u32,
    );
    fn tm_present_window(win_id: u32);
    fn tm_set_cursor(kind: i32);
    fn tm_window_titlebar_inset(win_id: u32) -> f64;
    fn tm_invalidate_window(win_id: u32);
    fn tm_dispatch_ipc();
    fn tm_set_anim_active(active: bool);
    fn tm_draw_rect(cg_ctx: *mut c_void, x: f64, y: f64, w: f64, h: f64, rgba: u32);
    fn tm_draw_faded_divider(
        cg_ctx: *mut c_void,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        rgba: u32,
        fade_start_px: f64,
        fade_end_px: f64,
    );
    fn tm_draw_rounded_rect(
        cg_ctx: *mut c_void,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        radius: f64,
        fill_rgba: u32,
        stroke_rgba: u32,
        stroke_w: f64,
    );
    fn tm_measure_ui_text(utf8: *const u8, len: usize, bold: bool) -> f64;
    fn tm_draw_ui_text(
        cg_ctx: *mut c_void,
        utf8: *const u8,
        len: usize,
        x: f64,
        y: f64,
        max_w: f64,
        font_size: f64,
        bold: bool,
        rgba: u32,
    );
    fn tm_draw_cells(
        cg_ctx: *mut c_void,
        cells: *const Cell,
        cols: usize,
        rows: usize,
        ox: f64,
        oy: f64,
        cw: f64,
        ch: f64,
        cur_row: i32,
        cur_col: i32,
        cur_vis: bool,
        focused: bool,
        text_alpha: f64,
        sel_r0: i32,
        sel_c0: i32,
        sel_r1: i32,
        sel_c1: i32,
    );
    fn tm_draw_image(
        cg_ctx: *mut c_void,
        img_id: u64,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        clip_x: f64,
        clip_y: f64,
        clip_w: f64,
        clip_h: f64,
        path_ptr: *const u8,
        path_len: usize,
        data_ptr: *const u8,
        data_len: usize,
    );
    fn tm_show_context_menu(
        win_id: u32,
        pane_id: u32,
        x: f64,
        y: f64,
        has_sel: bool,
        in_split: bool,
        read_only: bool,
        multi_tab: bool,
    );
    fn tm_show_tab_context_menu(
        win_id: u32,
        tab_idx: u32,
        pane_id: u32,
        x: f64,
        y: f64,
        is_group: bool,
        has_pane: bool,
        multi_tab: bool,
    );
    fn tm_show_info_alert(win_id: u32, title: *const c_char, body: *const c_char);
    fn tm_begin_inline_rename(
        win_id: u32,
        tab_idx: u32,
        pane_id: u32,
        is_pane: bool,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        current_title: *const c_char,
    );
    fn tm_clipboard_set(utf8: *const u8, len: usize);
    fn tm_clipboard_get(out_buf: *mut u8, cap: usize) -> usize;
    fn tm_update_drag_preview();
    fn tm_hide_drag_preview();
    fn tm_hit_test_other_window(
        src_win_id: u32,
        out_win_id: *mut u32,
        out_x: *mut f64,
        out_y: *mut f64,
    ) -> bool;
    fn tm_keychain_set(
        label_ptr: *const u8,
        label_len: usize,
        secret_ptr: *const u8,
        secret_len: usize,
    ) -> bool;
    fn tm_keychain_get(
        label_ptr: *const u8,
        label_len: usize,
        out_buf: *mut u8,
        cap: usize,
    ) -> usize;
    fn tm_keychain_delete(label_ptr: *const u8, label_len: usize) -> bool;
    fn tm_keychain_list(out_buf: *mut u8, cap: usize) -> usize;
    fn tm_show_manager_panel(
        win_id: u32,
        mode: i32,
        items_ptr: *const u8,
        items_len: usize,
    );
    fn tm_show_session_manager_panel(
        win_id: u32,
        payload_ptr: *const u8,
        payload_len: usize,
    );
}

const TAB_BAR_H: f64 = 32.0;
const PANE_PAD_X: f64 = 20.0;
const PANE_PAD_TOP: f64 = 12.0;
const PANE_PAD_BOTTOM: f64 = 20.0;
const BG_RGBA: u32 = 0x101215FF;

#[derive(Debug, Deserialize)]
struct RawConfig {
    scrollback_lines: Option<i32>,
    font: Option<String>,
    font_size: Option<i32>,
    shell: Option<String>,
    tab_title: Option<String>,
    session_autorun: Option<Vec<String>>,
    session_autosave: Option<bool>,
}

struct AppConfig {
    scrollback_lines: usize,
    font_family: String,
    font_size: f64,
    shell: String,
    tab_title: String,
    session_autorun: Vec<String>,
    session_autosave: bool,
}

impl AppConfig {
    fn load() -> Self {
        let mut cfg = Self {
            scrollback_lines: 2_500,
            font_family: "Menlo".to_string(),
            font_size: 13.0,
            shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string()),
            tab_title: "Terminal".to_string(),
            session_autorun: vec![
                "agy".into(),
                "claude".into(),
                "codex".into(),
                "opencode".into(),
                "gemini".into(),
                "aider".into(),
                "amp".into(),
                "goose".into(),
                "qwen".into(),
                "kimi".into(),
                "droid".into(),
                "cursor-agent".into(),
                "cline".into(),
                "crush".into(),
                "nvim".into(),
                "vim".into(),
                "htop".into(),
                "btop".into(),
                "ssh".into(),
                "lazygit".into(),
                "tmux".into(),
            ],
            session_autosave: true,
        };
        if let Some(dirs) = ProjectDirs::from("io", "termilyon", "termilyon") {
            if let Ok(text) = fs::read_to_string(dirs.config_dir().join("config.toml")) {
                if let Ok(raw) = toml::from_str::<RawConfig>(&text) {
                    if let Some(l) = raw.scrollback_lines {
                        cfg.scrollback_lines = l.max(0) as usize;
                    }
                    if let Some(f) = raw.font {
                        let mut parts: Vec<&str> = f.split_whitespace().collect();
                        if parts.last().and_then(|s| s.parse::<f64>().ok()).is_some() {
                            parts.pop();
                        }
                        if !parts.is_empty() {
                            cfg.font_family = parts.join(" ");
                        }
                    }
                    if let Some(s) = raw.font_size {
                        cfg.font_size = (s as f64).clamp(6.0, 72.0);
                    }
                    if let Some(sh) = raw.shell {
                        cfg.shell = sh;
                    }
                    if let Some(t) = raw.tab_title {
                        cfg.tab_title = t;
                    }
                    if let Some(ar) = raw.session_autorun {
                        cfg.session_autorun = ar;
                    }
                    if let Some(asave) = raw.session_autosave {
                        cfg.session_autosave = asave;
                    }
                }
            }
        }
        cfg
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SshServer {
    name: String,
    host: String,
    #[serde(default)]
    user: String,
    #[serde(default = "default_ssh_port")]
    port: String,
}

fn default_ssh_port() -> String {
    "22".to_string()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SshStore {
    #[serde(default)]
    servers: Vec<SshServer>,
}

fn ssh_store_path() -> Option<std::path::PathBuf> {
    ProjectDirs::from("io", "termilyon", "termilyon").map(|d| d.data_local_dir().join("ssh_servers.toml"))
}

fn load_ssh_servers() -> Vec<SshServer> {
    let Some(path) = ssh_store_path() else { return Vec::new() };
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    toml::from_str::<SshStore>(&text).map(|s| s.servers).unwrap_or_default()
}

fn save_ssh_servers(servers: &[SshServer]) {
    let Some(path) = ssh_store_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = toml::to_string_pretty(&SshStore { servers: servers.to_vec() }) {
        let _ = fs::write(path, text);
    }
}

fn open_ssh_manager(win_id: u32) {
    let servers = load_ssh_servers();
    let tsv: String = servers
        .iter()
        .map(|s| format!("{}\t{}\t{}\t{}", s.name, s.host, s.user, s.port))
        .collect::<Vec<_>>()
        .join("\n");
    unsafe { tm_show_manager_panel(win_id, 0, tsv.as_ptr(), tsv.len()); }
}

fn open_password_manager(win_id: u32) {
    let mut buf = vec![0u8; 32768];
    let n = unsafe { tm_keychain_list(buf.as_mut_ptr(), buf.len()) };
    unsafe { tm_show_manager_panel(win_id, 1, buf.as_ptr(), n); }
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedSession {
    windows: Vec<SavedWindow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedWindow {
    width: f64,
    height: f64,
    active_tab: usize,
    tabs: Vec<SavedTab>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedTab {
    custom_title: Option<String>,
    #[serde(default)]
    color_rgb: Option<u32>,
    root: SavedSplitNode,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum SavedSplitNode {
    Pane {
        #[serde(default)]
        custom_name: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
        #[serde(default = "default_true")]
        auto_run: bool,
        #[serde(default)]
        history: Vec<String>,
    },
    Split {
        horizontal: bool,
        ratio: f64,
        first: Box<SavedSplitNode>,
        second: Box<SavedSplitNode>,
    },
}

impl SavedSplitNode {
    fn pane_count(&self) -> usize {
        match self {
            SavedSplitNode::Pane { .. } => 1,
            SavedSplitNode::Split { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    fn collect_preview_tiles(
        &self,
        rx: f64,
        ry: f64,
        rw: f64,
        rh: f64,
        out: &mut Vec<(f64, f64, f64, f64, String, String, bool)>,
    ) {
        match self {
            SavedSplitNode::Pane { cwd, command, auto_run, .. } => {
                let home = std::env::var("HOME").unwrap_or_default();
                let folder = match cwd.as_deref() {
                    None => "~".to_string(),
                    Some(dir) if !std::path::Path::new(dir).is_dir() => format!("{dir} (missing)"),
                    Some(dir) if !home.is_empty() && dir == home => "~".to_string(),
                    Some(dir) if !home.is_empty() && dir.starts_with(&format!("{home}/")) => {
                        format!("~{}", &dir[home.len()..])
                    }
                    Some(dir) => dir.to_string(),
                };
                let dir_exists = cwd.as_deref().is_some_and(|d| std::path::Path::new(d).is_dir());
                let cmd_str = command.clone().unwrap_or_default();
                out.push((rx, ry, rw, rh, folder, cmd_str, *auto_run && dir_exists));
            }
            SavedSplitNode::Split { horizontal, ratio, first, second } => {
                let r = ratio.clamp(0.10, 0.90);
                if *horizontal {
                    first.collect_preview_tiles(rx, ry, rw * r, rh, out);
                    second.collect_preview_tiles(rx + rw * r, ry, rw * (1.0 - r), rh, out);
                } else {
                    first.collect_preview_tiles(rx, ry, rw, rh * r, out);
                    second.collect_preview_tiles(rx, ry + rh * r, rw, rh * (1.0 - r), out);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NamedSession {
    name: String,
    active_tab: usize,
    tabs: Vec<SavedTab>,
}

impl NamedSession {
    fn summary(&self) -> String {
        let tc = self.tabs.len();
        let pc: usize = self.tabs.iter().map(|t| t.root.pane_count()).sum();
        format!(
            "{tc} tab{}, {pc} panel{}",
            if tc == 1 { "" } else { "s" },
            if pc == 1 { "" } else { "s" }
        )
    }

    fn is_trivial(&self) -> bool {
        let home = std::env::var("HOME").ok();
        match self.tabs.as_slice() {
            [SavedTab {
                custom_title: None,
                root: SavedSplitNode::Pane { cwd, command: None, .. },
                ..
            }] => cwd.is_none() || *cwd == home,
            _ => false,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct NamedSessionsFile {
    #[serde(default)]
    sessions: Vec<NamedSession>,
}

fn named_sessions_path() -> Option<std::path::PathBuf> {
    ProjectDirs::from("io", "termilyon", "termilyon")
        .map(|d| d.data_local_dir().join("sessions.toml"))
}

fn autosave_sessions_dir() -> Option<std::path::PathBuf> {
    ProjectDirs::from("io", "termilyon", "termilyon")
        .map(|d| d.data_local_dir().join("autosave"))
}

fn write_private_file(path: &std::path::Path, content: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if let Ok(mut f) = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
    {
        if f.write_all(content.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

fn load_named_sessions() -> Vec<NamedSession> {
    let Some(path) = named_sessions_path() else { return Vec::new() };
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    toml::from_str::<NamedSessionsFile>(&text)
        .map(|f| f.sessions)
        .unwrap_or_default()
}

fn save_named_sessions(sessions: &[NamedSession]) {
    let Some(path) = named_sessions_path() else { return };
    if let Ok(text) = toml::to_string_pretty(&NamedSessionsFile { sessions: sessions.to_vec() }) {
        write_private_file(&path, &text);
    }
}

fn list_closed_autosaves() -> Vec<(std::path::PathBuf, NamedSession)> {
    let Some(dir) = autosave_sessions_dir() else { return Vec::new() };
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(std::time::SystemTime, std::path::PathBuf, NamedSession)> = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        // Skip autosave owned by a still-running Termilyon process
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if let Some((pid_s, start_s)) = stem.split_once('_') {
                if let Ok(pid) = pid_s.parse::<u32>() {
                    if crate::platform::process_is_running(pid)
                        && crate::platform::process_start_time(pid).as_deref() == Some(start_s)
                    {
                        continue;
                    }
                }
            }
        }
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(sess) = toml::from_str::<NamedSession>(&text) {
                let mtime = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                found.push((mtime, path, sess));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().take(5).map(|(_, p, s)| (p, s)).collect()
}

fn write_closed_window_autosave(sess: &NamedSession) {
    if sess.is_trivial() {
        return;
    }
    let Some(dir) = autosave_sessions_dir() else { return };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("closed_{stamp}.toml"));
    if let Ok(text) = toml::to_string_pretty(sess) {
        write_private_file(&path, &text);
    }
    // Prune older closed autosaves beyond 5
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
            .flatten()
            .map(|e| {
                let m = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                (m, e.path())
            })
            .filter(|(_, p)| p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, old) in files.into_iter().skip(5) {
            let _ = fs::remove_file(old);
        }
    }
}

fn encode_sessions_preview_payload() -> String {
    let mut out = String::new();
    let sanitize = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let mut emit_entry = |id: &str, name: &str, is_auto: bool, sess: &NamedSession| {
        out.push_str(&format!(
            "S\t{}\t{}\t{}\t{}\n",
            sanitize(id),
            sanitize(name),
            sanitize(&sess.summary()),
            if is_auto { "1" } else { "0" }
        ));
        for (ti, tab) in sess.tabs.iter().enumerate() {
            let title = tab.custom_title.as_deref().unwrap_or("");
            out.push_str(&format!(
                "T\t{}\t{}\t{}\n",
                ti,
                if ti == sess.active_tab { "1" } else { "0" },
                sanitize(title)
            ));
            let mut tiles = Vec::new();
            tab.root.collect_preview_tiles(0.0, 0.0, 1.0, 1.0, &mut tiles);
            for (rx, ry, rw, rh, folder, cmd, auto_run) in tiles {
                out.push_str(&format!(
                    "P\t{:.4}\t{:.4}\t{:.4}\t{:.4}\t{}\t{}\t{}\n",
                    rx,
                    ry,
                    rw,
                    rh,
                    sanitize(&folder),
                    sanitize(&cmd),
                    if auto_run { "1" } else { "0" }
                ));
            }
        }
    };

    for sess in &load_named_sessions() {
        emit_entry(&format!("named:{}", sess.name), &sess.name, false, sess);
    }
    for (idx, (path, sess)) in list_closed_autosaves().into_iter().enumerate() {
        let label = format!("Last session #{}", idx + 1);
        emit_entry(&format!("auto:{}", path.display()), &label, true, &sess);
    }
    out
}

fn open_session_manager(win_id: u32) {
    let payload = encode_sessions_preview_payload();
    unsafe { tm_show_session_manager_panel(win_id, payload.as_ptr(), payload.len()); }
}

fn session_file_path() -> Option<std::path::PathBuf> {
    ProjectDirs::from("io", "termilyon", "termilyon")
        .map(|d| d.data_local_dir().join("macos_session.toml"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitDir {
    Horizontal, // left | right
    Vertical,   // top / bottom
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DropZone {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

enum SplitNode {
    Pane(u32),
    Split {
        split_id: u32,
        dir: SplitDir,
        ratio: f64,
        anim_from: f64,
        anim_to: f64,
        anim_start: Option<Instant>,
        anim_ms: f64,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

#[derive(Clone, Copy, Debug)]
struct DividerHandle {
    split_id: u32,
    dir: SplitDir,
    parent_rect: Rect,
    rect: Rect,
}

impl DividerHandle {
    fn hit_test(&self, px: f64, py: f64) -> bool {
        let pad = 5.0;
        px >= self.rect.x - pad
            && px <= self.rect.x + self.rect.w + pad
            && py >= self.rect.y - pad
            && py <= self.rect.y + self.rect.h + pad
    }
}

impl SplitNode {
    fn collect_panes(&self, out: &mut Vec<u32>) {
        match self {
            SplitNode::Pane(id) => out.push(*id),
            SplitNode::Split { first, second, .. } => {
                first.collect_panes(out);
                second.collect_panes(out);
            }
        }
    }

    fn pane_count(&self) -> usize {
        match self {
            SplitNode::Pane(_) => 1,
            SplitNode::Split { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    #[allow(dead_code)]
    fn contains_pane(&self, target: u32) -> bool {
        match self {
            SplitNode::Pane(id) => *id == target,
            SplitNode::Split { first, second, .. } => {
                first.contains_pane(target) || second.contains_pane(target)
            }
        }
    }

    fn current_ratio(
        ratio: f64,
        anim_from: f64,
        anim_to: f64,
        anim_start: Option<Instant>,
        anim_ms: f64,
    ) -> f64 {
        if let Some(st) = anim_start {
            let t = (st.elapsed().as_secs_f64() * 1000.0 / anim_ms).clamp(0.0, 1.0);
            let e = apple_ease(t);
            anim_from + (anim_to - anim_from) * e
        } else {
            ratio
        }
    }

    fn tick_anims(&mut self) -> bool {
        match self {
            SplitNode::Pane(_) => false,
            SplitNode::Split {
                ratio,
                anim_from,
                anim_to,
                anim_start,
                anim_ms,
                first,
                second,
                ..
            } => {
                let mut active = false;
                if let Some(st) = *anim_start {
                    let t = (st.elapsed().as_secs_f64() * 1000.0 / *anim_ms).clamp(0.0, 1.0);
                    *ratio = *anim_from + (*anim_to - *anim_from) * apple_ease(t);
                    if t >= 1.0 {
                        *ratio = *anim_to;
                        *anim_start = None;
                    } else {
                        active = true;
                    }
                }
                active |= first.tick_anims();
                active |= second.tick_anims();
                active
            }
        }
    }

    fn layout(
        &self,
        rect: Rect,
        collapsed_pane: Option<u32>,
        out_panes: &mut Vec<(u32, Rect)>,
        out_dividers: &mut Vec<DividerHandle>,
    ) {
        match self {
            SplitNode::Pane(id) => {
                if collapsed_pane != Some(*id) {
                    out_panes.push((*id, rect));
                }
            }
            SplitNode::Split {
                split_id,
                dir,
                ratio,
                anim_from,
                anim_to,
                anim_start,
                anim_ms,
                first,
                second,
            } => {
                // If one branch is purely the currently-dragged pane, collapse it smoothly!
                if let Some(cid) = collapsed_pane {
                    if matches!(first.as_ref(), SplitNode::Pane(id) if *id == cid) {
                        second.layout(rect, collapsed_pane, out_panes, out_dividers);
                        return;
                    }
                    if matches!(second.as_ref(), SplitNode::Pane(id) if *id == cid) {
                        first.layout(rect, collapsed_pane, out_panes, out_dividers);
                        return;
                    }
                }
                let r = Self::current_ratio(*ratio, *anim_from, *anim_to, *anim_start, *anim_ms)
                    .clamp(0.05, 0.95);
                match dir {
                    SplitDir::Horizontal => {
                        let w1 = (rect.w * r).round();
                        let div = Rect {
                            x: rect.x + w1,
                            y: rect.y,
                            w: 1.0,
                            h: rect.h,
                        };
                        let r1 = Rect {
                            x: rect.x,
                            y: rect.y,
                            w: w1,
                            h: rect.h,
                        };
                        let r2 = Rect {
                            x: rect.x + w1 + 1.0,
                            y: rect.y,
                            w: (rect.w - w1 - 1.0).max(1.0),
                            h: rect.h,
                        };
                        out_dividers.push(DividerHandle {
                            split_id: *split_id,
                            dir: *dir,
                            parent_rect: rect,
                            rect: div,
                        });
                        first.layout(r1, collapsed_pane, out_panes, out_dividers);
                        second.layout(r2, collapsed_pane, out_panes, out_dividers);
                    }
                    SplitDir::Vertical => {
                        let h1 = (rect.h * r).round();
                        let div = Rect {
                            x: rect.x,
                            y: rect.y + h1,
                            w: rect.w,
                            h: 1.0,
                        };
                        let r1 = Rect {
                            x: rect.x,
                            y: rect.y,
                            w: rect.w,
                            h: h1,
                        };
                        let r2 = Rect {
                            x: rect.x,
                            y: rect.y + h1 + 1.0,
                            w: rect.w,
                            h: (rect.h - h1 - 1.0).max(1.0),
                        };
                        out_dividers.push(DividerHandle {
                            split_id: *split_id,
                            dir: *dir,
                            parent_rect: rect,
                            rect: div,
                        });
                        first.layout(r1, collapsed_pane, out_panes, out_dividers);
                        second.layout(r2, collapsed_pane, out_panes, out_dividers);
                    }
                }
            }
        }
    }

    fn set_split_ratio(&mut self, target_split_id: u32, new_ratio: f64) -> bool {
        match self {
            SplitNode::Pane(_) => false,
            SplitNode::Split {
                split_id,
                ratio,
                anim_start,
                first,
                second,
                ..
            } => {
                if *split_id == target_split_id {
                    *ratio = new_ratio.clamp(0.10, 0.90);
                    *anim_start = None;
                    return true;
                }
                first.set_split_ratio(target_split_id, new_ratio)
                    || second.set_split_ratio(target_split_id, new_ratio)
            }
        }
    }

    fn split_pane(&mut self, target: u32, new_pane: u32, dir: SplitDir, new_first: bool) -> bool {
        static NEXT_SPLIT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        match self {
            SplitNode::Pane(id) if *id == target => {
                let sid = NEXT_SPLIT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let existing = SplitNode::Pane(*id);
                let added = SplitNode::Pane(new_pane);
                let (first, second) = if new_first {
                    (added, existing)
                } else {
                    (existing, added)
                };
                *self = SplitNode::Split {
                    split_id: sid,
                    dir,
                    ratio: if new_first { 0.05 } else { 0.95 },
                    anim_from: if new_first { 0.05 } else { 0.95 },
                    anim_to: 0.5,
                    anim_start: Some(Instant::now()),
                    anim_ms: 210.0,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            SplitNode::Pane(_) => false,
            SplitNode::Split { first, second, .. } => {
                first.split_pane(target, new_pane, dir, new_first)
                    || second.split_pane(target, new_pane, dir, new_first)
            }
        }
    }

    /// Removes `target` from the tree, collapsing its parent split. Returns `true` if tree is now empty.
    fn remove_pane(&mut self, target: u32) -> (bool, bool) {
        match self {
            SplitNode::Pane(id) => {
                if *id == target {
                    (true, true)
                } else {
                    (false, false)
                }
            }
            SplitNode::Split { first, second, .. } => {
                if matches!(first.as_ref(), SplitNode::Pane(id) if *id == target) {
                    let placeholder = SplitNode::Pane(0);
                    let surviving = std::mem::replace(second.as_mut(), placeholder);
                    *self = surviving;
                    return (true, false);
                }
                if matches!(second.as_ref(), SplitNode::Pane(id) if *id == target) {
                    let placeholder = SplitNode::Pane(0);
                    let surviving = std::mem::replace(first.as_mut(), placeholder);
                    *self = surviving;
                    return (true, false);
                }
                let (found1, empty1) = first.remove_pane(target);
                if found1 {
                    return (true, empty1);
                }
                second.remove_pane(target)
            }
        }
    }
}

struct TabState {
    custom_title: Option<String>,
    color_rgb: Option<u32>,
    root: SplitNode,
    focused_pane: u32,
}

struct GhostGlide {
    from: Rect,
    to: Rect,
    started_at: Instant,
}

struct TrashDropAnim {
    rect: Rect,
    started_at: Instant,
}

struct TabSlideAnim {
    from_tab: usize,
    dir: f64, // +1.0 = moving right, -1.0 = moving left
    started_at: Instant,
}

enum ClosedEntry {
    Tab {
        tab_idx: usize,
        saved: SavedTab,
    },
    Pane {
        tab_idx: usize,
        saved: SavedSplitNode,
    },
}

enum DragKind {
    Dash {
        pane_id: u32,
        start: (f64, f64),
        cur: (f64, f64),
        started: bool,
        morph_start: Option<Instant>,
    },
    Tab {
        tab_idx: usize,
        start: (f64, f64),
        cur: (f64, f64),
        started: bool,
        morph_start: Option<Instant>,
    },
    Select {
        pane_id: u32,
        anchor: (usize, usize),
    },
    Divider {
        split_id: u32,
        dir: SplitDir,
        parent_rect: Rect,
    },
}

struct WindowState {
    win_id: u32,
    width: f64,
    height: f64,
    tabs: Vec<TabState>,
    active_tab: usize,
    mouse_pos: Option<(f64, f64)>,
    drag: Option<DragKind>,
    tile_preview: Option<Rect>,
    tabbar_drop_active: bool,
    ghost_glide: Option<GhostGlide>,
    trash_hovered_at: Option<Instant>,
    trash_drop_anim: Option<TrashDropAnim>,
    tab_slide_anim: Option<TabSlideAnim>,
    // Smooth 120Hz autohide overlay tab bar slide & active selection pill glide
    tabbar_h_cur: f64,
    tabbar_h_from: f64,
    tabbar_h_to: f64,
    tabbar_h_anim: Option<Instant>,
    tabbar_peek_until: Option<Instant>,
    active_pill_x: f64,
    active_pill_w: f64,
    active_pill_from_x: f64,
    active_pill_from_w: f64,
    active_pill_to_x: f64,
    active_pill_to_w: f64,
    active_pill_anim: Option<Instant>,
    // Cached hit-test rects updated on layout/draw
    pane_rects: Vec<(u32, Rect)>,
    divider_rects: Vec<DividerHandle>,
    tab_rects: Vec<(usize, Rect, Rect)>,       // (tab_idx, tab_rect, close_rect)
    chip_rects: Vec<(usize, u32, Rect, Rect)>, // (tab_idx, pane_id, chip_rect, close_rect)
    last_title: String,
    last_icon: String,
    last_title_check: Instant,
    last_title_pane: u32,
    closed_stack: Vec<ClosedEntry>,
}

impl WindowState {
    fn trash_rect(&self) -> Rect {
        let bh = self.tabbar_h_cur;
        Rect {
            x: (self.width - 64.0 - 18.0).max(8.0),
            y: (self.height - bh - 64.0 - 18.0).max(8.0),
            w: 64.0,
            h: 64.0,
        }
    }

    fn switch_to_tab(&mut self, next_idx: usize) {
        if next_idx >= self.tabs.len() || next_idx == self.active_tab {
            return;
        }
        let dir = if next_idx > self.active_tab { 1.0 } else { -1.0 };
        self.tab_slide_anim = Some(TabSlideAnim {
            from_tab: self.active_tab,
            dir,
            started_at: Instant::now(),
        });
        self.active_tab = next_idx;
    }

    fn shows_tab_bar(&self) -> bool {
        self.tabs.len() > 1 || self.tabbar_drop_active
    }

    fn peek_tabbar(&mut self) {
        self.tabbar_peek_until = Some(Instant::now() + std::time::Duration::from_millis(1150));
        self.sync_tabbar_anim();
    }

    fn tabbar_should_be_visible(&self) -> bool {
        if !self.shows_tab_bar() {
            return false;
        }
        if self.tabbar_drop_active {
            return true;
        }
        if self.mouse_pos.is_some_and(|(_, my)| my >= self.height - TAB_BAR_H) {
            return true;
        }
        if self.tabbar_peek_until.is_some_and(|until| Instant::now() < until) {
            return true;
        }
        false
    }

    fn sync_tabbar_anim(&mut self) {
        let target = if self.tabbar_should_be_visible() { TAB_BAR_H } else { 0.0 };
        if (target - self.tabbar_h_to).abs() > 0.5 {
            self.tabbar_h_from = self.tabbar_h_cur;
            self.tabbar_h_to = target;
            self.tabbar_h_anim = Some(Instant::now());
        }
    }

    fn tick_tabbar_anims(&mut self) -> bool {
        let mut active = false;
        if let Some(until) = self.tabbar_peek_until {
            if Instant::now() >= until {
                self.tabbar_peek_until = None;
            } else {
                active = true;
            }
        }
        self.sync_tabbar_anim();
        if let Some(st) = self.tabbar_h_anim {
            let t = (st.elapsed().as_secs_f64() * 1000.0 / 210.0).clamp(0.0, 1.0);
            self.tabbar_h_cur = self.tabbar_h_from + (self.tabbar_h_to - self.tabbar_h_from) * apple_ease(t);
            if t >= 1.0 {
                self.tabbar_h_cur = self.tabbar_h_to;
                self.tabbar_h_anim = None;
            } else {
                active = true;
            }
        }
        if let Some(st) = self.active_pill_anim {
            let t = (st.elapsed().as_secs_f64() * 1000.0 / 200.0).clamp(0.0, 1.0);
            let e = apple_ease(t);
            self.active_pill_x = self.active_pill_from_x + (self.active_pill_to_x - self.active_pill_from_x) * e;
            self.active_pill_w = self.active_pill_from_w + (self.active_pill_to_w - self.active_pill_from_w) * e;
            if t >= 1.0 {
                self.active_pill_x = self.active_pill_to_x;
                self.active_pill_w = self.active_pill_to_w;
                self.active_pill_anim = None;
            } else {
                active = true;
            }
        }
        active
    }

    fn content_rect(&self) -> Rect {
        let top = unsafe { tm_window_titlebar_inset(self.win_id) };
        // Tab bar renders as an autohide overlay over the terminal renderers, so panes keep full height.
        Rect {
            x: 0.0,
            y: top,
            w: self.width.max(10.0),
            h: (self.height - top).max(10.0),
        }
    }

    fn current_tab(&self) -> Option<&TabState> {
        self.tabs.get(self.active_tab)
    }

    fn current_tab_mut(&mut self) -> Option<&mut TabState> {
        self.tabs.get_mut(self.active_tab)
    }

    fn recompute_layout(&mut self) {
        self.pane_rects.clear();
        self.divider_rects.clear();
        let collapsed = match &self.drag {
            Some(DragKind::Dash {
                pane_id,
                started: true,
                ..
            }) => Some(*pane_id),
            _ => None,
        };
        let crect = self.content_rect();
        if let Some(tab) = self.tabs.get(self.active_tab) {
            tab.root
                .layout(crect, collapsed, &mut self.pane_rects, &mut self.divider_rects);
        }
    }
}

struct AppState {
    cfg: AppConfig,
    next_win_id: u32,
    next_pane_id: u32,
    tab_counter: u32,
    windows: HashMap<u32, WindowState>,
    panes: HashMap<u32, PtySession>,
    pane_custom_names: HashMap<u32, String>,
    cell_w: f64,
    cell_h: f64,
    scratch_cells: Vec<Cell>,
}

impl AppState {
    fn new() -> Self {
        let cfg = AppConfig::load();
        let fam = CString::new(cfg.font_family.as_str()).unwrap_or_else(|_| CString::new("Menlo").unwrap());
        let mut cw = 8.0;
        let mut ch = 16.0;
        unsafe {
            tm_set_font(fam.as_ptr(), cfg.font_size);
            tm_font_metrics(&mut cw, &mut ch);
        }
        Self {
            cfg,
            next_win_id: 1,
            next_pane_id: 1,
            tab_counter: 0,
            windows: HashMap::new(),
            panes: HashMap::new(),
            pane_custom_names: HashMap::new(),
            cell_w: cw,
            cell_h: ch,
            scratch_cells: Vec::with_capacity(4096),
        }
    }

    fn spawn_pane(&mut self, win_id: u32, cwd: Option<&str>, cols: usize, rows: usize) -> u32 {
        let pid = self.next_pane_id;
        self.next_pane_id += 1;
        let on_dirty = move || unsafe {
            tm_invalidate_window(win_id);
        };
        let on_exit = move || {
            // Invalidate so exited shell updates cleanly
            unsafe {
                tm_invalidate_window(win_id);
            }
        };
        if let Ok(sess) = PtySession::spawn(
            &self.cfg.shell,
            cwd,
            cols.max(10),
            rows.max(4),
            self.cfg.scrollback_lines,
            on_dirty,
            on_exit,
        ) {
            self.panes.insert(pid, sess);
        }
        pid
    }

    /// Prepares window state and returns `(wid, w, h, center_at_cursor)` so the caller
    /// invokes `tm_create_window` AFTER releasing the `APP` borrow (avoiding re-entrant borrow!).
    fn prepare_window_with_pane(
        &mut self,
        existing_pane: Option<u32>,
        center_at_cursor: bool,
    ) -> (u32, f64, f64, bool) {
        let wid = self.next_win_id;
        self.next_win_id += 1;
        let w = 1000.0;
        let h = 700.0;
        let cols = ((w - PANE_PAD_X * 2.0) / self.cell_w).floor().max(20.0) as usize;
        let rows = ((h - PANE_PAD_TOP - PANE_PAD_BOTTOM) / self.cell_h).floor().max(8.0) as usize;

        let home = std::env::var("HOME").ok();
        let pane_id = existing_pane.unwrap_or_else(|| self.spawn_pane(wid, home.as_deref(), cols, rows));
        self.tab_counter += 1;
        let tab = TabState {
            custom_title: None,
            color_rgb: None,
            root: SplitNode::Pane(pane_id),
            focused_pane: pane_id,
        };
        let mut ws = WindowState {
            win_id: wid,
            width: w,
            height: h,
            tabs: vec![tab],
            active_tab: 0,
            mouse_pos: None,
            drag: None,
            tile_preview: None,
            tabbar_drop_active: false,
            ghost_glide: None,
            trash_hovered_at: None,
            trash_drop_anim: None,
            tab_slide_anim: None,
            tabbar_h_cur: 0.0,
            tabbar_h_from: 0.0,
            tabbar_h_to: 0.0,
            tabbar_h_anim: None,
            tabbar_peek_until: None,
            active_pill_x: 8.0,
            active_pill_w: 0.0,
            active_pill_from_x: 8.0,
            active_pill_from_w: 0.0,
            active_pill_to_x: 8.0,
            active_pill_to_w: 0.0,
            active_pill_anim: None,
            pane_rects: Vec::new(),
            divider_rects: Vec::new(),
            tab_rects: Vec::new(),
            chip_rects: Vec::new(),
            last_title: String::new(),
            last_icon: String::new(),
            last_title_check: Instant::now() - std::time::Duration::from_secs(1),
            last_title_pane: 0,
            closed_stack: Vec::new(),
        };
        ws.recompute_layout();
        self.windows.insert(wid, ws);
        self.sync_pty_sizes(wid);
        (wid, w, h, center_at_cursor)
    }

    fn sync_pty_sizes(&mut self, win_id: u32) {
        let rects: Vec<(u32, Rect)> = match self.windows.get_mut(&win_id) {
            Some(ws) => {
                ws.recompute_layout();
                // Resize panes across ALL tabs (not only the active tab) so background tabs
                // never stay stuck at stale 80x24 dimensions when switched to or resized!
                let crect = ws.content_rect();
                let mut all_panes = Vec::new();
                let mut dummy_divs = Vec::new();
                for (i, tab) in ws.tabs.iter().enumerate() {
                    if i == ws.active_tab {
                        all_panes.extend_from_slice(&ws.pane_rects);
                    } else {
                        tab.root.layout(crect, None, &mut all_panes, &mut dummy_divs);
                    }
                }
                all_panes
            }
            None => return,
        };
        for (pid, r) in rects {
            let cols = ((r.w - PANE_PAD_X * 2.0) / self.cell_w).floor().max(4.0) as usize;
            let rows = ((r.h - PANE_PAD_TOP - PANE_PAD_BOTTOM) / self.cell_h).floor().max(2.0) as usize;
            if let Some(p) = self.panes.get(&pid) {
                p.resize(cols, rows);
            }
        }
    }

    fn add_new_tab(&mut self, win_id: u32) {
        let (w, h, cwd) = match self.windows.get(&win_id) {
            Some(ws) => {
                let cwd = ws
                    .current_tab()
                    .and_then(|t| self.panes.get(&t.focused_pane))
                    .and_then(|p| p.cwd());
                (ws.width, ws.height, cwd)
            }
            None => return,
        };
        let cols = ((w - PANE_PAD_X * 2.0) / self.cell_w).floor().max(10.0) as usize;
        let rows = ((h - TAB_BAR_H - PANE_PAD_TOP - PANE_PAD_BOTTOM) / self.cell_h).floor().max(4.0) as usize;
        let pid = self.spawn_pane(win_id, cwd.as_deref(), cols, rows);
        self.tab_counter += 1;
        if let Some(ws) = self.windows.get_mut(&win_id) {
            ws.tabs.push(TabState {
                custom_title: None,
                color_rgb: None,
                root: SplitNode::Pane(pid),
                focused_pane: pid,
            });
            let next_i = ws.tabs.len() - 1;
            ws.switch_to_tab(next_i);
            ws.peek_tabbar();
        }
        self.sync_pty_sizes(win_id);
        self.update_anim_timer();
        unsafe { tm_invalidate_window(win_id); }
    }

    fn split_pane(&mut self, win_id: u32, target_pane: u32, dir: SplitDir, new_first: bool) {
        let cwd = self.panes.get(&target_pane).and_then(|p| p.cwd());
        let new_pid = self.spawn_pane(win_id, cwd.as_deref(), 40, 20);
        if let Some(ws) = self.windows.get_mut(&win_id) {
            if let Some(tab) = ws.current_tab_mut() {
                if tab.root.split_pane(target_pane, new_pid, dir, new_first) {
                    tab.focused_pane = new_pid;
                }
            }
        }
        self.sync_pty_sizes(win_id);
        self.update_anim_timer();
        unsafe { tm_invalidate_window(win_id); }
    }

    fn close_pane(&mut self, win_id: u32, pane_id: u32, drop_pty: bool) -> bool {
        // Snapshot closed pane/tab in memory (until window restart) so Ctrl+Shift+Z can restore it!
        if drop_pty {
            let entry = self.windows.get(&win_id).and_then(|ws| {
                for (idx, tab) in ws.tabs.iter().enumerate() {
                    let mut ps = Vec::new();
                    tab.root.collect_panes(&mut ps);
                    if ps.contains(&pane_id) {
                        if ps.len() == 1 {
                            return Some(ClosedEntry::Tab {
                                tab_idx: idx,
                                saved: SavedTab {
                                    custom_title: tab.custom_title.clone(),
                                    color_rgb: tab.color_rgb,
                                    root: self.snapshot_split_node(&tab.root),
                                },
                            });
                        } else {
                            return Some(ClosedEntry::Pane {
                                tab_idx: idx,
                                saved: self.snapshot_split_node(&SplitNode::Pane(pane_id)),
                            });
                        }
                    }
                }
                None
            });
            if let Some(e) = entry {
                if let Some(ws) = self.windows.get_mut(&win_id) {
                    ws.closed_stack.push(e);
                }
            }
            self.panes.remove(&pane_id);
            self.pane_custom_names.remove(&pane_id);
        }
        let mut close_win = false;
        if let Some(ws) = self.windows.get_mut(&win_id) {
            let mut empty_tab_idx = None;
            for (idx, tab) in ws.tabs.iter_mut().enumerate() {
                let (found, empty) = tab.root.remove_pane(pane_id);
                if found {
                    if empty {
                        empty_tab_idx = Some(idx);
                    } else if tab.focused_pane == pane_id {
                        let mut rem = Vec::new();
                        tab.root.collect_panes(&mut rem);
                        if let Some(&first) = rem.first() {
                            tab.focused_pane = first;
                        }
                    }
                    break;
                }
            }
            if let Some(idx) = empty_tab_idx {
                ws.tabs.remove(idx);
                if ws.tabs.is_empty() {
                    close_win = true;
                } else {
                    ws.active_tab = ws.active_tab.min(ws.tabs.len() - 1);
                }
            }
        }
        if !close_win {
            self.sync_pty_sizes(win_id);
            unsafe { tm_invalidate_window(win_id); }
        }
        if drop_pty {
            crate::platform::reclaim_heap_memory();
        }
        close_win
    }

    fn close_tab(&mut self, win_id: u32, tab_idx: usize) -> bool {
        // Snapshot the entire tab (or tiled group tab) in memory until window restart!
        let snapshot = self.windows.get(&win_id).and_then(|ws| {
            let tab = ws.tabs.get(tab_idx)?;
            Some(ClosedEntry::Tab {
                tab_idx,
                saved: SavedTab {
                    custom_title: tab.custom_title.clone(),
                    color_rgb: tab.color_rgb,
                    root: self.snapshot_split_node(&tab.root),
                },
            })
        });
        let mut to_drop = Vec::new();
        let mut close_win = false;
        if let Some(ws) = self.windows.get_mut(&win_id) {
            if let Some(entry) = snapshot {
                ws.closed_stack.push(entry);
            }
            if tab_idx < ws.tabs.len() {
                let tab = ws.tabs.remove(tab_idx);
                tab.root.collect_panes(&mut to_drop);
                if ws.tabs.is_empty() {
                    close_win = true;
                } else {
                    ws.active_tab = ws.active_tab.min(ws.tabs.len() - 1);
                }
            }
        }
        for pid in to_drop {
            self.panes.remove(&pid);
            self.pane_custom_names.remove(&pid);
        }
        if !close_win {
            self.sync_pty_sizes(win_id);
            unsafe { tm_invalidate_window(win_id); }
        }
        crate::platform::reclaim_heap_memory();
        close_win
    }

    fn reopen_closed_tab(&mut self, win_id: u32) {
        let Some(entry) = self.windows.get_mut(&win_id).and_then(|ws| ws.closed_stack.pop()) else {
            return;
        };
        let mut pending_cmds = Vec::new();
        match entry {
            ClosedEntry::Tab { tab_idx, saved } => {
                let (root, focus_pid) = self.restore_split_node(win_id, &saved.root, &mut pending_cmds);
                if let Some(ws) = self.windows.get_mut(&win_id) {
                    let insert_idx = tab_idx.min(ws.tabs.len());
                    ws.tabs.insert(
                        insert_idx,
                        TabState {
                            custom_title: saved.custom_title,
                            color_rgb: saved.color_rgb,
                            root,
                            focused_pane: focus_pid,
                        },
                    );
                    ws.switch_to_tab(insert_idx);
                    ws.peek_tabbar();
                    ws.recompute_layout();
                }
            }
            ClosedEntry::Pane { tab_idx, saved } => {
                let (restored_node, new_pid) = self.restore_split_node(win_id, &saved, &mut pending_cmds);
                if let Some(ws) = self.windows.get_mut(&win_id) {
                    if let Some(tab) = ws.tabs.get_mut(tab_idx) {
                        let target = tab.focused_pane;
                        if tab.root.split_pane(target, new_pid, SplitDir::Horizontal, false) {
                            tab.focused_pane = new_pid;
                            ws.switch_to_tab(tab_idx);
                            ws.peek_tabbar();
                            ws.recompute_layout();
                        } else {
                            let idx = ws.tabs.len();
                            ws.tabs.push(TabState {
                                custom_title: None,
                                color_rgb: None,
                                root: restored_node,
                                focused_pane: new_pid,
                            });
                            ws.switch_to_tab(idx);
                            ws.peek_tabbar();
                            ws.recompute_layout();
                        }
                    } else {
                        let idx = ws.tabs.len();
                        ws.tabs.push(TabState {
                            custom_title: None,
                            color_rgb: None,
                            root: restored_node,
                            focused_pane: new_pid,
                        });
                        ws.switch_to_tab(idx);
                        ws.peek_tabbar();
                        ws.recompute_layout();
                    }
                }
            }
        }
        if !pending_cmds.is_empty() {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(250));
                for (fd, cmd, auto_run) in pending_cmds {
                    let line = if auto_run { format!("{cmd}\n") } else { cmd };
                    let _ = unsafe { libc::write(fd, line.as_ptr() as *const libc::c_void, line.len()) };
                }
            });
        }
        self.sync_pty_sizes(win_id);
        self.update_anim_timer();
        unsafe { tm_invalidate_window(win_id); }
    }

    fn detach_pane_to_new_tab(&mut self, win_id: u32, pane_id: u32) {
        let mut detached = false;
        if let Some(ws) = self.windows.get_mut(&win_id) {
            if let Some(tab) = ws.current_tab_mut() {
                if tab.root.pane_count() > 1 {
                    let (found, _) = tab.root.remove_pane(pane_id);
                    if found {
                        if tab.focused_pane == pane_id {
                            let mut rem = Vec::new();
                            tab.root.collect_panes(&mut rem);
                            if let Some(&first) = rem.first() {
                                tab.focused_pane = first;
                            }
                        }
                        detached = true;
                    }
                }
            }
            if detached {
                self.tab_counter += 1;
                ws.tabs.push(TabState {
                    custom_title: None,
                    color_rgb: None,
                    root: SplitNode::Pane(pane_id),
                    focused_pane: pane_id,
                });
                ws.active_tab = ws.tabs.len() - 1;
                ws.sync_tabbar_anim();
            }
        }
        if detached {
            self.sync_pty_sizes(win_id);
            unsafe { tm_invalidate_window(win_id); }
        }
    }

    fn merge_pane_into_window(&mut self, target_wid: u32, pane_id: u32, tx: f64, ty: f64) {
        let mut merged_as_split = false;
        if let Some(ws) = self.windows.get_mut(&target_wid) {
            ws.recompute_layout();
            let on_bottom = ty >= (ws.height - 46.0).max(0.0);
            if !on_bottom {
                if let Some((target_pid, bounds)) =
                    ws.pane_rects.iter().find(|(_, r)| r.contains(tx, ty)).copied()
                {
                    let zone = compute_drop_zone(bounds, tx, ty);
                    let (dir, first) = match zone {
                        DropZone::Left => (SplitDir::Horizontal, true),
                        DropZone::Right => (SplitDir::Horizontal, false),
                        DropZone::Top => (SplitDir::Vertical, true),
                        DropZone::Bottom => (SplitDir::Vertical, false),
                    };
                    if let Some(tab) = ws.current_tab_mut() {
                        if tab.root.split_pane(target_pid, pane_id, dir, first) {
                            tab.focused_pane = pane_id;
                            merged_as_split = true;
                        }
                    }
                }
            }
            if !merged_as_split {
                self.tab_counter += 1;
                ws.tabs.push(TabState {
                    custom_title: None,
                    color_rgb: None,
                    root: SplitNode::Pane(pane_id),
                    focused_pane: pane_id,
                });
                ws.active_tab = ws.tabs.len() - 1;
                ws.sync_tabbar_anim();
            }
        }
        self.sync_pty_sizes(target_wid);
        self.update_anim_timer();
        unsafe {
            tm_present_window(target_wid);
            tm_invalidate_window(target_wid);
        }
    }

    fn clear_other_previews(&mut self, src_wid: u32, keep_wid: Option<u32>) {
        let mut to_inval = Vec::new();
        for (&wid, ws) in self.windows.iter_mut() {
            if wid == src_wid || keep_wid == Some(wid) {
                continue;
            }
            if ws.tile_preview.is_some() || ws.tabbar_drop_active {
                ws.tile_preview = None;
                ws.tabbar_drop_active = false;
                to_inval.push(wid);
            }
        }
        for wid in to_inval {
            unsafe { tm_invalidate_window(wid); }
        }
    }

    fn update_anim_timer(&self) {
        let mut any = false;
        for ws in self.windows.values() {
            if ws.ghost_glide.is_some()
                || ws.trash_drop_anim.is_some()
                || ws.trash_hovered_at.is_some()
                || ws.tabbar_h_anim.is_some()
                || ws.tabbar_peek_until.is_some()
                || ws.active_pill_anim.is_some()
                || ws.tab_slide_anim.is_some()
            {
                any = true;
                break;
            }
            if let Some(DragKind::Dash {
                started: true,
                morph_start: Some(st),
                ..
            })
            | Some(DragKind::Tab {
                started: true,
                morph_start: Some(st),
                ..
            }) = &ws.drag
            {
                if st.elapsed().as_millis() < 180 {
                    any = true;
                    break;
                }
            }
            if let Some(tab) = ws.current_tab() {
                if has_running_split_anim(&tab.root) {
                    any = true;
                    break;
                }
            }
        }
        unsafe { tm_set_anim_active(any); }
    }

    fn adjust_font_size(&mut self, delta: f64, reset: bool) {
        self.cfg.font_size = if reset {
            13.0
        } else {
            (self.cfg.font_size + delta).clamp(6.0, 72.0)
        };
        let fam = CString::new(self.cfg.font_family.as_str()).unwrap_or_else(|_| CString::new("Menlo").unwrap());
        unsafe {
            tm_set_font(fam.as_ptr(), self.cfg.font_size);
            tm_font_metrics(&mut self.cell_w, &mut self.cell_h);
        }
        let wids: Vec<u32> = self.windows.keys().copied().collect();
        for wid in wids {
            self.sync_pty_sizes(wid);
            unsafe { tm_invalidate_window(wid); }
        }
    }

    /// Returns `(icon_spec, tint_rgb)` for the pane's active foreground task.
    /// Paths starting with `/` load the native `.app` icon; other strings load an SF Symbol.
    fn pane_task_icon(&self, pane_id: u32) -> (&'static str, u32) {
        let Some(p) = self.panes.get(&pane_id) else {
            return ("", 0);
        };
        if let Some(args) = p.foreground_command() {
            if let Some(bin_raw) = args.first() {
                let bin = crate::platform::normalize_ps_comm(bin_raw);
                return match bin {
                    "agy" | "antigravity" => ("/Applications/Antigravity.app", 0),
                    "claude" => ("sparkles", 0xD97757),
                    "codex" => ("cpu.fill", 0x10A37F),
                    "opencode" => ("chevron.left.forwardslash.chevron.right", 0x5AC8FA),
                    "gemini" => ("sparkles", 0x4285F4),
                    "aider" | "amp" | "goose" | "qwen" | "kimi" | "droid" | "cursor-agent" | "cline" | "crush" | "pi" => ("sparkles", 0xBF5AF2),
                    "cargo" | "rustc" => ("hammer.fill", 0xFF9F0A),
                    "git" | "gh" | "lazygit" => ("arrow.triangle.branch", 0xFF6961),
                    "ssh" | "scp" | "sftp" | "mosh" => ("network", 0x30D158),
                    "nvim" | "vim" | "vi" | "nano" | "hx" | "helix" => ("doc.text.fill", 0x32D74B),
                    "python" | "python3" | "uv" | "pip" | "pip3" => ("chevron.left.forwardslash.chevron.right", 0xFFD60A),
                    "node" | "bun" | "deno" | "npm" | "pnpm" | "yarn" => ("cube.fill", 0x30D158),
                    "docker" | "podman" | "kubectl" => ("shippingbox.fill", 0x0A84FF),
                    "brew" => ("mug.fill", 0xFF9F0A),
                    "htop" | "btop" | "top" | "asitop" => ("gauge.with.dots.needle.67percent", 0x64D2FF),
                    "curl" | "wget" | "http" => ("arrow.down.circle.fill", 0x5AC8FA),
                    "make" | "cmake" | "ninja" | "xcodebuild" | "swift" | "clang" | "gcc" => ("wrench.and.screwdriver.fill", 0x64D2FF),
                    "man" | "less" | "bat" => ("book.fill", 0xBF5AF2),
                    "zsh" | "bash" | "sh" | "fish" | "login" => ("", 0),
                    _ => ("terminal.fill", 0x8E9BAE),
                };
            }
        }
        ("", 0)
    }

    fn sync_window_title(&mut self, win_id: u32, force: bool) {
        let (focused_pane, active_tab, tab_custom, single_pane, should_check) = {
            let Some(ws) = self.windows.get(&win_id) else { return };
            let Some(tab) = ws.current_tab() else { return };
            let fp = tab.focused_pane;
            let elapsed_ok = ws.last_title_check.elapsed().as_millis() >= 250;
            (
                fp,
                ws.active_tab,
                tab.custom_title.clone(),
                tab.root.pane_count() == 1,
                force || fp != ws.last_title_pane || elapsed_ok,
            )
        };
        if !should_check {
            return;
        }
        let title = if single_pane {
            tab_custom
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.pane_context_label(focused_pane, active_tab))
        } else {
            self.pane_context_label(focused_pane, active_tab)
        };
        let (icon_spec, tint_rgb) = self.pane_task_icon(focused_pane);
        let changed = if let Some(ws) = self.windows.get_mut(&win_id) {
            ws.last_title_check = Instant::now();
            ws.last_title_pane = focused_pane;
            if ws.last_title != title || ws.last_icon != icon_spec {
                ws.last_title = title.clone();
                ws.last_icon = icon_spec.to_string();
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            unsafe {
                tm_set_window_title_and_icon(
                    win_id,
                    title.as_ptr(),
                    title.len(),
                    icon_spec.as_ptr(),
                    icon_spec.len(),
                    tint_rgb,
                );
            }
        }
    }

    /// Rich context label for a pane: active CLI/task (`Antigravity`, `Claude`, `nvim`, `ssh`, `cargo`, etc.)
    /// + current directory or OSC title, falling back cleanly to `~` / folder name.
    fn pane_context_label(&self, pane_id: u32, idx: usize) -> String {
        if let Some(custom) = self.pane_custom_names.get(&pane_id) {
            if !custom.is_empty() {
                return custom.clone();
            }
        }
        let home = std::env::var("HOME").unwrap_or_default();
        let Some(p) = self.panes.get(&pane_id) else {
            return format!("Terminal {}", idx + 1);
        };

        let dir_short = p
            .cwd()
            .map(|c| {
                if !home.is_empty() && c == home {
                    "~".to_string()
                } else {
                    c.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("~")
                        .to_string()
                }
            })
            .unwrap_or_else(|| "~".to_string());

        let osc_title = p
            .grid
            .lock()
            .ok()
            .map(|g| g.title.trim().to_string())
            .filter(|t| !t.is_empty());

        if let Some(args) = p.foreground_command() {
            if let Some(bin_raw) = args.first() {
                let bin = crate::platform::normalize_ps_comm(bin_raw);
                let is_shell = matches!(bin, "zsh" | "bash" | "sh" | "fish" | "login");
                if !is_shell && !bin.is_empty() {
                    let friendly = match bin {
                        "agy" | "antigravity" => "Antigravity".to_string(),
                        "claude" => "Claude".to_string(),
                        "codex" => "Codex".to_string(),
                        "opencode" => "OpenCode".to_string(),
                        "gemini" => "Gemini".to_string(),
                        "aider" => "Aider".to_string(),
                        "goose" => "Goose".to_string(),
                        "amp" => "Amp".to_string(),
                        "ssh" => {
                            let host = args.iter().skip(1).find(|a| !a.starts_with('-')).cloned();
                            match host {
                                Some(h) => return format!("ssh {h}"),
                                None => "ssh".to_string(),
                            }
                        }
                        "nvim" | "vim" => {
                            let file = args
                                .iter()
                                .skip(1)
                                .find(|a| !a.starts_with('-'))
                                .and_then(|f| f.rsplit('/').next())
                                .map(str::to_string);
                            match file {
                                Some(f) => return format!("{bin} {f}"),
                                None => bin.to_string(),
                            }
                        }
                        "cargo" => {
                            if let Some(sub) = args.get(1) {
                                return format!("cargo {sub} · {dir_short}");
                            }
                            "cargo".to_string()
                        }
                        other => other.to_string(),
                    };
                    if let Some(t) = osc_title {
                        if t.len() <= 28 && !t.contains(home.as_str()) {
                            return format!("{friendly} · {t}");
                        }
                    }
                    return format!("{friendly} · {dir_short}");
                }
            }
        }

        if let Some(t) = osc_title {
            if !t.is_empty() && t.len() <= 32 {
                return t;
            }
        }
        dir_short
    }

    fn save_session(&self) {
        if !self.cfg.session_autosave || self.windows.is_empty() {
            return;
        }
        let Some(path) = session_file_path() else { return };
        let mut saved_windows = Vec::new();
        for ws in self.windows.values() {
            let mut saved_tabs = Vec::new();
            for tab in &ws.tabs {
                saved_tabs.push(SavedTab {
                    custom_title: tab.custom_title.clone(),
                    color_rgb: tab.color_rgb,
                    root: self.snapshot_split_node(&tab.root),
                });
            }
            if !saved_tabs.is_empty() {
                saved_windows.push(SavedWindow {
                    width: ws.width.max(400.0),
                    height: ws.height.max(300.0),
                    active_tab: ws.active_tab.min(saved_tabs.len().saturating_sub(1)),
                    tabs: saved_tabs,
                });
            }
        }
        if saved_windows.is_empty() {
            return;
        }
        let session = SavedSession { windows: saved_windows };
        if let Ok(toml_str) = toml::to_string(&session) {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&path, toml_str);
        }
    }

    fn snapshot_window_named(&self, win_id: u32, name: String) -> Option<NamedSession> {
        let ws = self.windows.get(&win_id)?;
        let mut tabs = Vec::new();
        for tab in &ws.tabs {
            tabs.push(SavedTab {
                custom_title: tab.custom_title.clone(),
                color_rgb: tab.color_rgb,
                root: self.snapshot_split_node(&tab.root),
            });
        }
        if tabs.is_empty() {
            return None;
        }
        Some(NamedSession {
            name,
            active_tab: ws.active_tab.min(tabs.len().saturating_sub(1)),
            tabs,
        })
    }

    fn restore_named_session(&mut self, win_id: u32, sess: &NamedSession) {
        if sess.tabs.is_empty() {
            return;
        }
        let replace_blank = self
            .snapshot_window_named(win_id, String::new())
            .is_some_and(|cur| cur.is_trivial());

        let mut pending_cmds: Vec<(libc::c_int, String, bool)> = Vec::new();
        let mut new_tabs = Vec::new();
        for st in &sess.tabs {
            let (root, focus_pid) = self.restore_split_node(win_id, &st.root, &mut pending_cmds);
            new_tabs.push(TabState {
                custom_title: st.custom_title.clone(),
                color_rgb: st.color_rgb,
                root,
                focused_pane: focus_pid,
            });
        }
        let mut old_panes_to_drop = Vec::new();
        if let Some(ws) = self.windows.get_mut(&win_id) {
            let base_idx = if replace_blank {
                for t in ws.tabs.drain(..) {
                    t.root.collect_panes(&mut old_panes_to_drop);
                }
                0
            } else {
                ws.tabs.len()
            };
            ws.tabs.extend(new_tabs);
            let target_tab = (base_idx + sess.active_tab).min(ws.tabs.len().saturating_sub(1));
            ws.active_tab = target_tab;
            ws.peek_tabbar();
            ws.recompute_layout();
        }
        for pid in old_panes_to_drop {
            self.panes.remove(&pid);
            self.pane_custom_names.remove(&pid);
        }
        self.sync_pty_sizes(win_id);
        self.update_anim_timer();
        if !pending_cmds.is_empty() {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                for (fd, cmd, auto_run) in pending_cmds {
                    let payload = if auto_run { format!("{cmd}\n") } else { cmd };
                    let _ = unsafe {
                        libc::write(fd, payload.as_ptr() as *const libc::c_void, payload.len())
                    };
                }
            });
        }
        unsafe { tm_invalidate_window(win_id); }
    }

    fn snapshot_split_node(&self, node: &SplitNode) -> SavedSplitNode {
        match node {
            SplitNode::Pane(pid) => {
                let (cwd, command, auto_run, history) = if let Some(p) = self.panes.get(pid) {
                    let cwd = p.cwd();
                    let (command, auto_run) = p
                        .foreground_pid()
                        .and_then(|fg_pid| {
                            let args = crate::platform::process_command(fg_pid)?;
                            let bin = crate::platform::normalize_ps_comm(args.first()?);
                            if matches!(bin, "zsh" | "bash" | "sh" | "fish" | "login") {
                                return None;
                            }
                            if let Some(auto_cmd) = crate::platform::build_resume_command(
                                fg_pid,
                                &args,
                                &self.cfg.session_autorun,
                            ) {
                                Some((Some(auto_cmd), true))
                            } else {
                                // Non-autorun command: preserve it so restore pre-types it and waits for Enter!
                                Some((Some(args.join(" ")), false))
                            }
                        })
                        .unwrap_or((None, false));
                    let history = p
                        .grid
                        .lock()
                        .map(|g| g.recent_lines(120))
                        .unwrap_or_default();
                    (cwd, command, auto_run, history)
                } else {
                    (None, None, false, Vec::new())
                };
                SavedSplitNode::Pane {
                    custom_name: self.pane_custom_names.get(pid).cloned(),
                    cwd,
                    command,
                    auto_run,
                    history,
                }
            }
            SplitNode::Split {
                dir,
                ratio,
                first,
                second,
                ..
            } => SavedSplitNode::Split {
                horizontal: *dir == SplitDir::Horizontal,
                ratio: *ratio,
                first: Box::new(self.snapshot_split_node(first)),
                second: Box::new(self.snapshot_split_node(second)),
            },
        }
    }

    fn restore_split_node(
        &mut self,
        win_id: u32,
        saved: &SavedSplitNode,
        pending_cmds: &mut Vec<(libc::c_int, String, bool)>,
    ) -> (SplitNode, u32) {
        static NEXT_RESTORE_SPLIT_ID: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(10_000);
        match saved {
            SavedSplitNode::Pane { custom_name, cwd, command, auto_run, history } => {
                let fallback_home = std::env::var("HOME").ok();
                let dir_exists = cwd.as_deref().is_some_and(|d| std::path::Path::new(d).is_dir());
                let dir = if dir_exists { cwd.as_deref() } else { fallback_home.as_deref() };
                let pid = self.spawn_pane(win_id, dir, 80, 24);
                if let Some(name) = custom_name {
                    if !name.is_empty() {
                        self.pane_custom_names.insert(pid, name.clone());
                    }
                }
                if let Some(sess) = self.panes.get(&pid) {
                    if !history.is_empty() {
                        if let Ok(mut g) = sess.grid.lock() {
                            g.preload_history(history);
                        }
                    }
                    if let Some(cmd) = command {
                        // Safety rule: if the saved folder no longer exists, pre-type without Enter!
                        pending_cmds.push((sess.master_fd, cmd.clone(), *auto_run && dir_exists));
                    }
                }
                (SplitNode::Pane(pid), pid)
            }
            SavedSplitNode::Split {
                horizontal,
                ratio,
                first,
                second,
            } => {
                let (f_node, f_pid) = self.restore_split_node(win_id, first, pending_cmds);
                let (s_node, _) = self.restore_split_node(win_id, second, pending_cmds);
                let sid = NEXT_RESTORE_SPLIT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let r = ratio.clamp(0.10, 0.90);
                (
                    SplitNode::Split {
                        split_id: sid,
                        dir: if *horizontal { SplitDir::Horizontal } else { SplitDir::Vertical },
                        ratio: r,
                        anim_from: r,
                        anim_to: r,
                        anim_start: None,
                        anim_ms: 0.0,
                        first: Box::new(f_node),
                        second: Box::new(s_node),
                    },
                    f_pid,
                )
            }
        }
    }

    fn prepare_restored_windows(&mut self) -> Vec<(u32, f64, f64, bool)> {
        if !self.cfg.session_autosave {
            return Vec::new();
        }
        let Some(path) = session_file_path() else { return Vec::new() };
        let Ok(text) = fs::read_to_string(&path) else { return Vec::new() };
        let Ok(saved) = toml::from_str::<SavedSession>(&text) else { return Vec::new() };
        if saved.windows.is_empty() {
            return Vec::new();
        }

        let mut to_create = Vec::new();
        let mut pending_cmds: Vec<(libc::c_int, String, bool)> = Vec::new();

        for sw in &saved.windows {
            let wid = self.next_win_id;
            self.next_win_id += 1;
            let mut tabs = Vec::new();
            for st in &sw.tabs {
                let (root, focus_pid) = self.restore_split_node(wid, &st.root, &mut pending_cmds);
                self.tab_counter += 1;
                tabs.push(TabState {
                    custom_title: st.custom_title.clone(),
                    color_rgb: st.color_rgb,
                    root,
                    focused_pane: focus_pid,
                });
            }
            if tabs.is_empty() {
                continue;
            }
            let mut ws = WindowState {
                win_id: wid,
                width: sw.width.max(400.0),
                height: sw.height.max(300.0),
                active_tab: sw.active_tab.min(tabs.len() - 1),
                tabs,
                mouse_pos: None,
                drag: None,
                tile_preview: None,
                tabbar_drop_active: false,
                ghost_glide: None,
                trash_hovered_at: None,
                trash_drop_anim: None,
                tab_slide_anim: None,
                tabbar_h_cur: 0.0,
                tabbar_h_from: 0.0,
                tabbar_h_to: 0.0,
                tabbar_h_anim: None,
                tabbar_peek_until: None,
                active_pill_x: 8.0,
                active_pill_w: 0.0,
                active_pill_from_x: 8.0,
                active_pill_from_w: 0.0,
                active_pill_to_x: 8.0,
                active_pill_to_w: 0.0,
                active_pill_anim: None,
                pane_rects: Vec::new(),
                divider_rects: Vec::new(),
                tab_rects: Vec::new(),
                chip_rects: Vec::new(),
                last_title: String::new(),
                last_icon: String::new(),
                last_title_check: Instant::now() - std::time::Duration::from_secs(1),
                last_title_pane: 0,
                closed_stack: Vec::new(),
            };
            ws.recompute_layout();
            self.windows.insert(wid, ws);
            self.sync_pty_sizes(wid);
            to_create.push((wid, sw.width.max(400.0), sw.height.max(300.0), false));
        }

        for (fd, cmd, auto_run) in pending_cmds {
            if auto_run {
                send_delayed_cmd(fd, cmd);
            } else {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(450));
                    let _ = unsafe {
                        libc::write(fd, cmd.as_ptr() as *const libc::c_void, cmd.len())
                    };
                });
            }
        }
        to_create
    }
}

fn has_running_split_anim(node: &SplitNode) -> bool {
    match node {
        SplitNode::Pane(_) => false,
        SplitNode::Split {
            anim_start,
            first,
            second,
            ..
        } => anim_start.is_some() || has_running_split_anim(first) || has_running_split_anim(second),
    }
}

fn cubic_bezier(t: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let sx = |u: f64| ((1.0 - 3.0 * x2 + 3.0 * x1) * u + (3.0 * x2 - 6.0 * x1)) * u * u + 3.0 * x1 * u;
    let sy = |u: f64| ((1.0 - 3.0 * y2 + 3.0 * y1) * u + (3.0 * y2 - 6.0 * y1)) * u * u + 3.0 * y1 * u;
    let dx = |u: f64| (3.0 * (1.0 - 3.0 * x2 + 3.0 * x1) * u + 2.0 * (3.0 * x2 - 6.0 * x1)) * u + 3.0 * x1;
    let mut u = t;
    for _ in 0..6 {
        let err = sx(u) - t;
        if err.abs() < 1e-5 { break; }
        let d = dx(u);
        if d.abs() < 1e-6 { break; }
        u = (u - err / d).clamp(0.0, 1.0);
    }
    sy(u)
}

fn apple_ease(t: f64) -> f64 {
    cubic_bezier(t, 0.22, 1.0, 0.36, 1.0)
}

fn compute_drop_zone(r: Rect, x: f64, y: f64) -> DropZone {
    let nx = ((x - r.x) / r.w.max(1.0)).clamp(0.0, 1.0);
    let ny = ((y - r.y) / r.h.max(1.0)).clamp(0.0, 1.0);
    let dl = nx;
    let dr = 1.0 - nx;
    let dt = ny;
    let db = 1.0 - ny;
    let m = dl.min(dr).min(dt).min(db);
    if (dl - m).abs() < f64::EPSILON {
        DropZone::Left
    } else if (dr - m).abs() < f64::EPSILON {
        DropZone::Right
    } else if (dt - m).abs() < f64::EPSILON {
        DropZone::Top
    } else {
        DropZone::Bottom
    }
}

fn tile_rect_for_zone(r: Rect, zone: DropZone) -> Rect {
    let pad = 8.0;
    match zone {
        DropZone::Left => Rect { x: r.x + pad, y: r.y + pad, w: (r.w * 0.5 - pad - 4.0).max(1.0), h: (r.h - pad * 2.0).max(1.0) },
        DropZone::Right => Rect { x: r.x + r.w * 0.5 + 4.0, y: r.y + pad, w: (r.w * 0.5 - pad - 4.0).max(1.0), h: (r.h - pad * 2.0).max(1.0) },
        DropZone::Top => Rect { x: r.x + pad, y: r.y + pad, w: (r.w - pad * 2.0).max(1.0), h: (r.h * 0.5 - pad - 4.0).max(1.0) },
        DropZone::Bottom => Rect { x: r.x + pad, y: r.y + r.h * 0.5 + 4.0, w: (r.w - pad * 2.0).max(1.0), h: (r.h * 0.5 - pad - 4.0).max(1.0) },
    }
}

fn dash_rect_for_pane(r: Rect) -> Rect {
    Rect {
        x: r.x + r.w * 0.5 - 20.0,
        y: r.y + 16.0,
        w: 40.0,
        h: 4.0,
    }
}

thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    APP.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return None;
        };
        borrow.as_mut().map(f)
    })
}

static IPC_QUEUE: OnceLock<Mutex<VecDeque<IpcCommand>>> = OnceLock::new();

fn ipc_queue() -> &'static Mutex<VecDeque<IpcCommand>> {
    IPC_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn send_delayed_cmd(master_fd: libc::c_int, cmd: String) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(120));
        let mut bytes = cmd.into_bytes();
        if !bytes.ends_with(b"\r") && !bytes.ends_with(b"\n") {
            bytes.push(b'\r');
        }
        unsafe {
            libc::write(master_fd, bytes.as_ptr().cast::<libc::c_void>(), bytes.len());
        }
    });
}

pub fn run() {
    APP.with(|cell| {
        *cell.borrow_mut() = Some(AppState::new());
    });
    crate::ipc::start_ipc_server(|cmd| {
        if let Ok(mut q) = ipc_queue().lock() {
            q.push_back(cmd);
        }
        unsafe { tm_dispatch_ipc(); }
    });
    unsafe {
        tm_run_app();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_ipc_drain() {
    let cmds: Vec<IpcCommand> = match ipc_queue().lock() {
        Ok(mut q) => q.drain(..).collect(),
        Err(_) => return,
    };
    for cmd in cmds {
        let mut deferred_close: Option<u32> = None;
        with_app(|app| {
            let Some(&win_id) = app.windows.keys().max() else {
                return;
            };
            match cmd {
                IpcCommand::Split { dir, name, cwd, cmd } => {
                    let focused = app
                        .windows
                        .get(&win_id)
                        .and_then(|ws| ws.current_tab())
                        .map(|t| t.focused_pane);
                    if let Some(target_pane) = focused {
                        let resolved_cwd = cwd
                            .or_else(|| app.panes.get(&target_pane).and_then(|p| p.cwd()))
                            .or_else(|| std::env::var("HOME").ok());
                        let new_pid = app.spawn_pane(win_id, resolved_cwd.as_deref(), 40, 20);
                        if let Some(n) = name {
                            app.pane_custom_names.insert(new_pid, n);
                        }
                        let (sdir, first) = match dir {
                            IpcSplitDir::Right => (SplitDir::Horizontal, false),
                            IpcSplitDir::Left => (SplitDir::Horizontal, true),
                            IpcSplitDir::Down => (SplitDir::Vertical, false),
                            IpcSplitDir::Up => (SplitDir::Vertical, true),
                        };
                        if let Some(ws) = app.windows.get_mut(&win_id) {
                            if let Some(tab) = ws.current_tab_mut() {
                                if tab.root.split_pane(target_pane, new_pid, sdir, first) {
                                    tab.focused_pane = new_pid;
                                }
                            }
                        }
                        app.sync_pty_sizes(win_id);
                        app.update_anim_timer();
                        app.save_session();
                        if let (Some(c), Some(sess)) = (cmd, app.panes.get(&new_pid)) {
                            send_delayed_cmd(sess.master_fd, c);
                        }
                        unsafe {
                            tm_present_window(win_id);
                            tm_invalidate_window(win_id);
                        }
                    }
                }
                IpcCommand::Tab { title, color, cwd, cmd } => {
                    let resolved_cwd = cwd
                        .or_else(|| {
                            app.windows
                                .get(&win_id)
                                .and_then(|ws| ws.current_tab())
                                .and_then(|t| app.panes.get(&t.focused_pane))
                                .and_then(|p| p.cwd())
                        })
                        .or_else(|| std::env::var("HOME").ok());
                    let new_pid = app.spawn_pane(win_id, resolved_cwd.as_deref(), 80, 24);
                    app.tab_counter += 1;
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        ws.tabs.push(TabState {
                            custom_title: title,
                            color_rgb: color,
                            root: SplitNode::Pane(new_pid),
                            focused_pane: new_pid,
                        });
                        ws.active_tab = ws.tabs.len() - 1;
                        ws.sync_tabbar_anim();
                    }
                    app.sync_pty_sizes(win_id);
                    app.update_anim_timer();
                    app.save_session();
                    if let (Some(c), Some(sess)) = (cmd, app.panes.get(&new_pid)) {
                        send_delayed_cmd(sess.master_fd, c);
                    }
                    unsafe {
                        tm_present_window(win_id);
                        tm_invalidate_window(win_id);
                    }
                }
                IpcCommand::Rename { title, color } => {
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        if let Some(tab) = ws.current_tab_mut() {
                            if let Some(t) = title {
                                tab.custom_title = Some(t);
                            }
                            if let Some(c) = color {
                                tab.color_rgb = if c == 0 { None } else { Some(c) };
                            }
                        }
                    }
                    app.save_session();
                    unsafe { tm_invalidate_window(win_id); }
                }
                IpcCommand::Send { pane_id, text } => {
                    let pid = if pane_id == 0 {
                        app.windows
                            .get(&win_id)
                            .and_then(|ws| ws.current_tab())
                            .map(|t| t.focused_pane)
                    } else {
                        Some(pane_id)
                    };
                    if let Some(pid) = pid {
                        if let Some(sess) = app.panes.get(&pid) {
                            sess.write_bytes(text.as_bytes());
                        }
                    }
                }
                IpcCommand::Close { pane_id } => {
                    let pid = if pane_id == 0 {
                        app.windows
                            .get(&win_id)
                            .and_then(|ws| ws.current_tab())
                            .map(|t| t.focused_pane)
                    } else {
                        Some(pane_id)
                    };
                    if let Some(pid) = pid {
                        if app.close_pane(win_id, pid, true) {
                            deferred_close = Some(win_id);
                        }
                    }
                }
            }
        });
        if let Some(cwid) = deferred_close {
            unsafe { tm_close_window(cwid); }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_app_ready() {
    let restored = with_app(|app| app.prepare_restored_windows()).unwrap_or_default();
    if !restored.is_empty() {
        for (wid, w, h, center) in restored {
            unsafe { tm_create_window(wid, w, h, center); }
        }
        return;
    }
    let created = with_app(|app| app.prepare_window_with_pane(None, false));
    if let Some((wid, w, h, center)) = created {
        unsafe { tm_create_window(wid, w, h, center); }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_resize(win_id: u32, width: f64, height: f64) {
    with_app(|app| {
        if let Some(ws) = app.windows.get_mut(&win_id) {
            ws.width = width;
            ws.height = height;
        }
        app.sync_pty_sizes(win_id);
        unsafe { tm_invalidate_window(win_id); }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_tick() {
    with_app(|app| {
        let mut to_inval = Vec::new();
        for (&wid, ws) in app.windows.iter_mut() {
            let mut dirty = false;
            if let Some(tab) = ws.current_tab_mut() {
                if tab.root.tick_anims() {
                    dirty = true;
                }
            }
            if let Some(ref g) = ws.ghost_glide {
                dirty = true;
                if g.started_at.elapsed().as_secs_f64() * 1000.0 >= 270.0 {
                    ws.ghost_glide = None;
                }
            }
            if let Some(ref td) = ws.trash_drop_anim {
                dirty = true;
                if td.started_at.elapsed().as_secs_f64() * 1000.0 >= 320.0 {
                    ws.trash_drop_anim = None;
                }
            }
            if ws.trash_hovered_at.is_some() {
                dirty = true;
            }
            if ws.tick_tabbar_anims() {
                dirty = true;
            }
            if let Some(ref ts) = ws.tab_slide_anim {
                dirty = true;
                if ts.started_at.elapsed().as_secs_f64() * 1000.0 >= 210.0 {
                    ws.tab_slide_anim = None;
                }
            }
            if let Some(DragKind::Dash { started: true, morph_start: Some(st), .. })
            | Some(DragKind::Tab { started: true, morph_start: Some(st), .. }) = &ws.drag
            {
                if st.elapsed().as_millis() < 180 {
                    dirty = true;
                }
            }
            if dirty {
                ws.recompute_layout();
                to_inval.push(wid);
            }
        }
        for wid in &to_inval {
            app.sync_pty_sizes(*wid);
            unsafe { tm_invalidate_window(*wid); }
        }
        app.update_anim_timer();
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_draw(win_id: u32, cg_ctx: *mut c_void, width: f64, height: f64) {
    with_app(|app| {
        unsafe { tm_draw_rect(cg_ctx, 0.0, 0.0, width, height, BG_RGBA); }

        app.sync_window_title(win_id, false);
        let (pane_rects, divider_rects, focused_pane, mouse_pos, dragging_active, tile_preview, ghost_rect_opt, ghost_alpha, _shows_tabs, tabbar_drop) = {
            let Some(ws) = app.windows.get_mut(&win_id) else { return };
            ws.width = width;
            ws.height = height;
            ws.recompute_layout();
            let focused = ws.current_tab().map(|t| t.focused_pane).unwrap_or(0);
            let dragging_active = matches!(
                ws.drag,
                Some(DragKind::Dash { started: true, .. }) | Some(DragKind::Tab { started: true, .. })
            );
            let mut ghost_rect_opt = None;
            let mut ghost_alpha = 1.0_f64;
            if let Some(DragKind::Dash { cur, started: true, morph_start, .. })
            | Some(DragKind::Tab { cur, started: true, morph_start, .. }) = &ws.drag
            {
                let inside = cur.0 >= 0.0 && cur.0 <= width && cur.1 >= 0.0 && cur.1 <= height;
                if inside {
                    let mt = morph_start
                        .map(|t0| (t0.elapsed().as_secs_f64() * 1000.0 / 160.0).clamp(0.0, 1.0))
                        .unwrap_or(1.0);
                    let me = apple_ease(mt);
                    // Smooth Apple morph into a 64×64 floating circle while dragging titles/dashes!
                    let dw = 40.0 + (64.0 - 40.0) * me;
                    let dh = 4.0 + (64.0 - 4.0) * me;
                    ghost_rect_opt = Some(Rect {
                        x: cur.0 - dw * 0.5,
                        y: cur.1 - dh * 0.5,
                        w: dw,
                        h: dh,
                    });
                }
            } else if let Some(ref gl) = ws.ghost_glide {
                let elapsed = gl.started_at.elapsed().as_secs_f64() * 1000.0;
                let e = apple_ease((elapsed / 170.0).clamp(0.0, 1.0));
                ghost_rect_opt = Some(Rect {
                    x: gl.from.x + (gl.to.x - gl.from.x) * e,
                    y: gl.from.y + (gl.to.y - gl.from.y) * e,
                    w: gl.from.w + (gl.to.w - gl.from.w) * e,
                    h: gl.from.h + (gl.to.h - gl.from.h) * e,
                });
                if elapsed >= 120.0 {
                    let ft = ((elapsed - 120.0) / 150.0).clamp(0.0, 1.0);
                    ghost_alpha = (1.0 - apple_ease(ft)).max(0.0);
                }
            }
            (
                ws.pane_rects.clone(),
                ws.divider_rects.clone(),
                focused,
                ws.mouse_pos,
                dragging_active,
                ws.tile_preview,
                ghost_rect_opt,
                ghost_alpha,
                ws.shows_tab_bar(),
                ws.tabbar_drop_active,
            )
        };

        // Compute smooth horizontal tab-swipe offset for incoming & outgoing terminal areas!
        let (in_dx, out_panes, out_divs, out_dx, out_alpha) = app
            .windows
            .get(&win_id)
            .and_then(|ws| {
                let ts = ws.tab_slide_anim.as_ref()?;
                let t = (ts.started_at.elapsed().as_secs_f64() * 1000.0 / 210.0).clamp(0.0, 1.0);
                let e = apple_ease(t);
                let in_dx = ts.dir * width * (1.0 - e);
                let out_dx = -ts.dir * width * e;
                let mut prev_panes = Vec::new();
                let mut prev_divs = Vec::new();
                if let Some(prev_tab) = ws.tabs.get(ts.from_tab) {
                    prev_tab.root.layout(ws.content_rect(), None, &mut prev_panes, &mut prev_divs);
                }
                Some((in_dx, prev_panes, prev_divs, out_dx, (1.0 - e * 0.35).clamp(0.0, 1.0)))
            })
            .unwrap_or((0.0, Vec::new(), Vec::new(), 0.0, 0.0));

        // 1a. Draw outgoing tab panes sliding smoothly out
        let cw = app.cell_w;
        let ch = app.cell_h;
        for (pid, pr) in &out_panes {
            if let Some(sess) = app.panes.get(pid) {
                let (cols, rows, cur_r, cur_c, cur_vis) = {
                    let g = sess.grid.lock().unwrap();
                    g.snapshot_viewport(&mut app.scratch_cells);
                    (g.cols, g.rows, g.cur_row as i32, g.cur_col as i32, g.cursor_visible && g.scroll_offset == 0)
                };
                unsafe {
                    tm_draw_cells(
                        cg_ctx,
                        app.scratch_cells.as_ptr(),
                        cols,
                        rows,
                        pr.x + out_dx + PANE_PAD_X,
                        pr.y + PANE_PAD_TOP,
                        cw,
                        ch,
                        cur_r,
                        cur_c,
                        cur_vis,
                        false,
                        out_alpha,
                        -1,
                        -1,
                        -1,
                        -1,
                    );
                }
            }
        }

        // 1b. Draw each active terminal pane's cells (sliding smoothly in!) + 96px proximity dash + read-only badge
        for (pid, pr_raw) in &pane_rects {
            let pr = &Rect { x: pr_raw.x + in_dx, y: pr_raw.y, w: pr_raw.w, h: pr_raw.h };
            if let Some(sess) = app.panes.get(pid) {
                let (cols, rows, cur_r, cur_c, cur_vis, read_only, sel, vis_imgs) = {
                    let g = sess.grid.lock().unwrap();
                    g.snapshot_viewport(&mut app.scratch_cells);
                    (
                        g.cols,
                        g.rows,
                        g.cur_row as i32,
                        g.cur_col as i32,
                        g.cursor_visible && g.scroll_offset == 0,
                        g.read_only,
                        g.selection,
                        g.visible_images(),
                    )
                };
                let (sr0, sc0, sr1, sc1) = sel
                    .map(|((a, b), (c, d))| (a as i32, b as i32, c as i32, d as i32))
                    .unwrap_or((-1, -1, -1, -1));
                let text_alpha = if pane_rects.len() > 1 && *pid != focused_pane {
                    0.85
                } else {
                    1.0
                };
                unsafe {
                    tm_draw_cells(
                        cg_ctx,
                        app.scratch_cells.as_ptr(),
                        cols,
                        rows,
                        pr.x + PANE_PAD_X,
                        pr.y + PANE_PAD_TOP,
                        cw,
                        ch,
                        cur_r,
                        cur_c,
                        cur_vis,
                        *pid == focused_pane,
                        text_alpha,
                        sr0,
                        sc0,
                        sr1,
                        sc1,
                    );
                    for (img_id, row_off, col, icols, irows, fpath, ibytes) in &vis_imgs {
                        let ix = pr.x + PANE_PAD_X + (*col as f64) * cw;
                        let iy = pr.y + PANE_PAD_TOP + (*row_off as f64) * ch;
                        let iw = (*icols as f64) * cw;
                        let ih = (*irows as f64) * ch;
                        let (pp, pl) = fpath
                            .as_ref()
                            .map(|s| (s.as_ptr(), s.len()))
                            .unwrap_or((std::ptr::null(), 0));
                        let (dp, dl) = ibytes
                            .as_ref()
                            .map(|v| (v.as_ptr(), v.len()))
                            .unwrap_or((std::ptr::null(), 0));
                        tm_draw_image(
                            cg_ctx,
                            *img_id,
                            ix,
                            iy,
                            iw,
                            ih,
                            pr.x,
                            pr.y,
                            pr.w,
                            pr.h,
                            pp,
                            pl,
                            dp,
                            dl,
                        );
                    }
                }
                if read_only {
                    let bx = pr.x + pr.w - 78.0;
                    let by = pr.y + 10.0;
                    unsafe {
                        tm_draw_rounded_rect(cg_ctx, bx, by, 68.0, 18.0, 9.0, 0xFFD60A24, 0xFFD60A55, 1.0);
                        let lbl = b"Read-Only";
                        tm_draw_ui_text(cg_ctx, lbl.as_ptr(), lbl.len(), bx + 8.0, by + 2.0, 56.0, 10.0, true, 0xFFD60AEB);
                    }
                }
            }

            // 96px proximity fade top-center dash (present on single-view & split panes alike!)
            if !dragging_active {
                if let Some((mx, my)) = mouse_pos {
                    let dr = dash_rect_for_pane(*pr);
                    let dist = (mx - (dr.x + dr.w * 0.5)).hypot(my - (dr.y + dr.h * 0.5));
                    if dist < 96.0 {
                        let p = (1.0 - dist / 96.0).clamp(0.0, 1.0);
                        let alpha = ((p * p * 0.55) * 255.0).round() as u32;
                        if alpha > 0 {
                            let rgba = 0xFFFFFF00 | alpha.min(255);
                            unsafe {
                                tm_draw_rounded_rect(cg_ctx, dr.x, dr.y, dr.w, dr.h, 2.0, rgba, 0, 0.0);
                            }
                        }
                    }
                }
            }
        }

        // 2. Crisp 1px split dividers: extend cleanly near top (24px soft feather), 48px fade on other outer edges, solid at interior T-junctions!
        //    Animate both outgoing and incoming split dividers horizontally in lockstep with the tab swipe.
        let crect = app
            .windows
            .get(&win_id)
            .map(|ws| ws.content_rect())
            .unwrap_or(Rect { x: 0.0, y: 0.0, w: width, h: height });
        let active_div_id = app.windows.get(&win_id).and_then(|ws| match ws.drag {
            Some(DragKind::Divider { split_id, .. }) => Some(split_id),
            _ => None,
        });
        let sliding = in_dx.abs() > 0.5;
        let draw_div = |dh: &DividerHandle, dx: f64, color: u32| {
            let mut d = dh.rect;
            let (fade_start, fade_end) = if d.h >= d.w {
                let touches_top = (d.y - crect.y).abs() <= 2.0;
                if touches_top && crect.y > 0.0 {
                    // Extend vertical split line all the way up through the titlebar to the top edge!
                    d.h += d.y;
                    d.y = 0.0;
                }
                let fs = if touches_top { 24.0 } else { 0.0 };
                let fe = if ((d.y + d.h) - (crect.y + crect.h)).abs() <= 2.0 { 48.0 } else { 0.0 };
                (fs, fe)
            } else {
                let fs = if (d.x - crect.x).abs() <= 2.0 { 48.0 } else { 0.0 };
                let fe = if ((d.x + d.w) - (crect.x + crect.w)).abs() <= 2.0 { 48.0 } else { 0.0 };
                (fs, fe)
            };
            d.x += dx;
            unsafe { tm_draw_faded_divider(cg_ctx, d.x, d.y, d.w, d.h, color, fade_start, fade_end); }
        };
        if !out_divs.is_empty() {
            let out_div_color = scale_alpha(0xFFFFFF24, out_alpha);
            for dh in &out_divs {
                draw_div(dh, out_dx, out_div_color);
            }
        }
        for dh in &divider_rects {
            let hovered = !sliding
                && (active_div_id == Some(dh.split_id)
                    || (!dragging_active && mouse_pos.is_some_and(|(mx, my)| dh.hit_test(mx, my))));
            let color = if hovered { 0x0A84FFCC } else { 0xFFFFFF24 };
            draw_div(dh, in_dx, color);
        }

        // 3. 50% blue Apple tile preview overlay
        if let Some(tp) = tile_preview {
            unsafe {
                tm_draw_rounded_rect(cg_ctx, tp.x, tp.y, tp.w, tp.h, 10.0, 0x0A84FF38, 0x0A84FFD9, 1.5);
            }
        }

        // 4. Autohide overlay Apple bottom tab bar (slides smoothly up/down over terminal renderers via cubic-bezier!)
        let bar_h = app.windows.get_mut(&win_id).map(|ws| {
            ws.sync_tabbar_anim();
            ws.tabbar_h_cur
        }).unwrap_or(0.0);
        if bar_h > 0.5 {
            let bar_y = height - bar_h;
            let bar_alpha = (bar_h / TAB_BAR_H).clamp(0.0, 1.0);
            let bar_bg = if tabbar_drop {
                scale_alpha(0x0A84FF38, bar_alpha)
            } else {
                scale_alpha(0x101215F2, bar_alpha)
            };
            let border_c = scale_alpha(if tabbar_drop { 0x0A84FFB8 } else { 0xFFFFFF18 }, bar_alpha);
            unsafe {
                tm_draw_rect(cg_ctx, 0.0, bar_y, width, TAB_BAR_H, bar_bg);
                tm_draw_rect(cg_ctx, 0.0, bar_y, width, 1.0, border_c);
            }

            let tab_info: Vec<(usize, Option<String>, Option<u32>, Vec<u32>, bool, u32)> = {
                let Some(ws) = app.windows.get(&win_id) else { return };
                ws.tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let mut ps = Vec::new();
                        t.root.collect_panes(&mut ps);
                        (i, t.custom_title.clone(), t.color_rgb, ps, i == ws.active_tab, t.focused_pane)
                    })
                    .collect()
            };

            let n = tab_info.len().max(1) as f64;
            let gap = 6.0_f64;
            let avail_w = (width - 16.0).max(40.0);
            // Auto-fill full window width cleanly with zero empty space
            let slot_w = ((avail_w - (n - 1.0) * gap) / n).max(56.0);
            let strip_start_x = 8.0;

            // Compute & smoothly glide the active Safari capsule pill!
            let active_idx = tab_info.iter().position(|t| t.4).unwrap_or(0);
            let active_color = tab_info.get(active_idx).and_then(|t| t.2);
            let target_px = strip_start_x + active_idx as f64 * (slot_w + gap);
            let target_pw = slot_w;
            let (pill_x, pill_w) = app.windows.get_mut(&win_id).map(|ws| {
                if ws.active_pill_w <= 1.0 {
                    ws.active_pill_x = target_px;
                    ws.active_pill_w = target_pw;
                    ws.active_pill_to_x = target_px;
                    ws.active_pill_to_w = target_pw;
                } else if (ws.active_pill_to_x - target_px).abs() > 0.5
                    || (ws.active_pill_to_w - target_pw).abs() > 0.5
                {
                    ws.active_pill_from_x = ws.active_pill_x;
                    ws.active_pill_from_w = ws.active_pill_w;
                    ws.active_pill_to_x = target_px;
                    ws.active_pill_to_w = target_pw;
                    ws.active_pill_anim = Some(Instant::now());
                }
                (ws.active_pill_x, ws.active_pill_w)
            }).unwrap_or((target_px, target_pw));
            app.update_anim_timer();

            // Draw the gliding Safari dark-glass active capsule pill (sliding smoothly as a full-height pill!)
            let pill_h = TAB_BAR_H - 8.0;
            let (active_fill, active_stroke) = match active_color {
                Some(rgb) => ((rgb << 8) | 0x44, (rgb << 8) | 0xA6),
                None => (0x252930FF, 0xFFFFFF24),
            };
            unsafe {
                tm_draw_rounded_rect(
                    cg_ctx,
                    pill_x,
                    bar_y + 4.0,
                    pill_w,
                    pill_h,
                    pill_h * 0.5,
                    scale_alpha(active_fill, bar_alpha),
                    scale_alpha(active_stroke, bar_alpha),
                    1.0,
                );
            }

            let mut new_tab_rects = Vec::new();
            let mut new_chip_rects = Vec::new();
            let mut x = strip_start_x;

            for (idx, custom_title, color_rgb, panes, is_active, tab_focus) in tab_info {
                let tr = Rect {
                    x,
                    y: bar_y + 4.0,
                    w: slot_w,
                    h: TAB_BAR_H - 8.0,
                };
                let pill_r = tr.h * 0.5;
                let hovered = mouse_pos.is_some_and(|(mx, my)| tr.contains(mx, my));
                if !is_active {
                    let (fill, stroke) = match color_rgb {
                        Some(rgb) => {
                            let fa = if hovered { 0x38 } else { 0x22 };
                            let sa = if hovered { 0x6E } else { 0x4C };
                            (scale_alpha((rgb << 8) | fa, bar_alpha), scale_alpha((rgb << 8) | sa, bar_alpha))
                        }
                        None => {
                            let f = if hovered {
                                scale_alpha(0xFFFFFF11, bar_alpha)
                            } else if panes.len() > 1 {
                                scale_alpha(0xFFFFFF08, bar_alpha)
                            } else {
                                0
                            };
                            let s = if hovered {
                                scale_alpha(0xFFFFFF16, bar_alpha)
                            } else if panes.len() > 1 {
                                scale_alpha(0xFFFFFF12, bar_alpha)
                            } else {
                                0
                            };
                            (f, s)
                        }
                    };
                    if fill != 0 || stroke != 0 {
                        unsafe {
                            tm_draw_rounded_rect(cg_ctx, tr.x, tr.y, tr.w, tr.h, pill_r, fill, stroke, 1.0);
                        }
                    }
                    // Subtle Safari separator between adjacent uncolored inactive tabs
                    if color_rgb.is_none() && idx > 0 && idx != active_idx + 1 {
                        unsafe {
                            tm_draw_rect(cg_ctx, tr.x - gap * 0.5, tr.y + 5.0, 1.0, tr.h - 10.0, scale_alpha(0xFFFFFF14, bar_alpha));
                        }
                    }
                }

                // Exact optical vertical centering inside 24px Safari capsule pills
                let tab_text_y = tr.y + (tr.h - 21.0) * 0.5;
                let show_individual_chips = panes.len() >= 2 && panes.len() <= 3 && is_active;

                if !show_individual_chips {
                    let close_r = Rect {
                        x: tr.x + tr.w - 22.0,
                        y: tr.y + (tr.h - 16.0) * 0.5,
                        w: 16.0,
                        h: 16.0,
                    };
                    let label = if panes.len() > 1 {
                        // Tiled group (unfocused OR >3 tiles): show custom group name or "Group Tab"
                        custom_title.unwrap_or_else(|| "Group Tab".to_string())
                    } else {
                        custom_title.unwrap_or_else(|| {
                            panes
                                .first()
                                .map(|&pid| app.pane_context_label(pid, idx))
                                .unwrap_or_else(|| format!("Terminal {}", idx + 1))
                        })
                    };
                    let fg = scale_alpha(if is_active { 0xF5F7FAFF } else { 0xE6E8ECFF }, bar_alpha);
                    let max_tw = (tr.w - 40.0).max(20.0);
                    let tw = unsafe { tm_measure_ui_text(label.as_ptr(), label.len(), false) }.min(max_tw);
                    let tx = (tr.x + (tr.w - tw) * 0.5).max(tr.x + 12.0);
                    unsafe {
                        tm_draw_ui_text(
                            cg_ctx,
                            label.as_ptr(),
                            label.len(),
                            tx,
                            tab_text_y,
                            max_tw,
                            12.0,
                            false,
                            fg,
                        );
                        if is_active || hovered {
                            let close_hov = mouse_pos.is_some_and(|(mx, my)| close_r.contains(mx, my));
                            if close_hov {
                                tm_draw_rounded_rect(
                                    cg_ctx,
                                    close_r.x + 1.0,
                                    close_r.y + 1.0,
                                    14.0,
                                    14.0,
                                    7.0,
                                    scale_alpha(0xFFFFFF22, bar_alpha),
                                    0,
                                    0.0,
                                );
                            }
                            let x_col = scale_alpha(
                                if close_hov { 0xFFFFFFFF } else { 0xE6E8EC88 },
                                bar_alpha,
                            );
                            let x_str = "×";
                            tm_draw_ui_text(cg_ctx, x_str.as_ptr(), x_str.len(), close_r.x + 4.5, tab_text_y, 14.0, 12.0, false, x_col);
                        }
                    }
                    new_tab_rects.push((idx, tr, close_r));
                } else {
                    // Focused 2–3 tile group: concentric nested Safari sub-pills (no separator lines!)
                    let m = panes.len() as f64;
                    let chip_w = ((tr.w - 8.0 - (m - 1.0) * 4.0) / m).max(24.0);
                    let mut cx = tr.x + 4.0;
                    for (ci, pid) in panes.iter().enumerate() {
                        let cr = Rect { x: cx, y: tr.y + 2.0, w: chip_w, h: tr.h - 4.0 };
                        let chip_text_y = cr.y + (cr.h - 21.0) * 0.5;
                        let chip_close = Rect { x: cr.x + cr.w - 17.0, y: cr.y + (cr.h - 16.0) * 0.5, w: 14.0, h: 16.0 };
                        let chip_hov = mouse_pos.is_some_and(|(mx, my)| cr.contains(mx, my));
                        let chip_fill = if *pid == tab_focus {
                            scale_alpha(0xFFFFFF1C, bar_alpha)
                        } else if chip_hov {
                            scale_alpha(0xFFFFFF10, bar_alpha)
                        } else {
                            0
                        };
                        if chip_fill != 0 {
                            unsafe { tm_draw_rounded_rect(cg_ctx, cr.x, cr.y, cr.w, cr.h, cr.h * 0.5, chip_fill, 0, 0.0); }
                        }
                        let name = app.pane_context_label(*pid, ci);
                        let chip_fg = scale_alpha(0xF0F2F5FF, bar_alpha);
                        let max_cw = (cr.w - 22.0).max(12.0);
                        let cw_px = unsafe { tm_measure_ui_text(name.as_ptr(), name.len(), false) }.min(max_cw);
                        let chip_tx = (cr.x + (cr.w - cw_px) * 0.5).max(cr.x + 6.0);
                        unsafe {
                            tm_draw_ui_text(
                                cg_ctx,
                                name.as_ptr(),
                                name.len(),
                                chip_tx,
                                chip_text_y,
                                max_cw,
                                12.0,
                                false,
                                chip_fg,
                            );
                            if chip_hov {
                                let x_str = "×";
                                tm_draw_ui_text(cg_ctx, x_str.as_ptr(), x_str.len(), chip_close.x + 2.0, chip_text_y, 12.0, 12.0, false, scale_alpha(0xE6E8ECCC, bar_alpha));
                            }
                        }
                        new_chip_rects.push((idx, *pid, cr, chip_close));
                        cx += chip_w + 4.0;
                    }
                    new_tab_rects.push((idx, tr, Rect { x: -10.0, y: -10.0, w: 0.0, h: 0.0 }));
                }
                x += slot_w + gap;
            }

            if let Some(ws) = app.windows.get_mut(&win_id) {
                ws.tab_rects = new_tab_rects;
                ws.chip_rects = new_chip_rects;
            }
        }

        // 5. Floating 64px frosted circle / ghost dash pill
        if let Some(gr) = ghost_rect_opt {
            let is_circle = gr.w >= 44.0 && gr.h >= 44.0;
            let fill_a = (ghost_alpha * (if is_circle { 0.20 } else { 0.72 }) * 255.0).round() as u32;
            let stroke_a = (ghost_alpha * (if is_circle { 0.50 } else { 0.0 }) * 255.0).round() as u32;
            if fill_a > 0 || stroke_a > 0 {
                unsafe {
                    tm_draw_rounded_rect(
                        cg_ctx,
                        gr.x,
                        gr.y,
                        gr.w,
                        gr.h,
                        gr.h * 0.5,
                        0xFFFFFF00 | fill_a.min(255),
                        0xFFFFFF00 | stroke_a.min(255),
                        if is_circle { 1.25 } else { 0.0 },
                    );
                }
            }
        }

        // 6. 64×64 bottom-right Trashcan card (shown while actively dragging a tile, or during drop-out anim)
        let trash_draw = app.windows.get(&win_id).and_then(|ws| {
            if let Some(ref td) = ws.trash_drop_anim {
                let ms = td.started_at.elapsed().as_secs_f64() * 1000.0;
                let t_sec = ms / 1000.0;
                // Tiny vertical shake (0..130ms), then slide down +26px and fade out (110..320ms)
                let shake_y = if ms < 130.0 {
                    (t_sec * 48.0).sin() * 4.5 * (1.0 - ms / 130.0)
                } else {
                    0.0
                };
                let (slide_y, alpha) = if ms > 110.0 {
                    let u = ((ms - 110.0) / 210.0).clamp(0.0, 1.0);
                    let e = apple_ease(u);
                    (26.0 * e, (1.0 - e).max(0.0))
                } else {
                    (0.0, 1.0)
                };
                Some((
                    Rect {
                        x: td.rect.x,
                        y: td.rect.y + shake_y + slide_y,
                        w: td.rect.w,
                        h: td.rect.h,
                    },
                    true,
                    alpha,
                ))
            } else if dragging_active {
                let mut tr = ws.trash_rect();
                let hovered = ws.trash_hovered_at.is_some();
                if let Some(st) = ws.trash_hovered_at {
                    let s = st.elapsed().as_secs_f64();
                    // Tiny horizontal shake while hovering over trash
                    let burst = (s * 42.0).sin() * 2.5 * (-s * 5.0).exp();
                    let wiggle = (s * 24.0).sin() * 1.1;
                    tr.x += burst + wiggle;
                }
                Some((tr, hovered, 1.0))
            } else {
                None
            }
        });
        if let Some((tr, is_red, alpha)) = trash_draw {
            draw_trash_card(cg_ctx, tr, is_red, alpha);
        }
    });
}

fn scale_alpha(rgba: u32, alpha: f64) -> u32 {
    let base_a = (rgba & 0xFF) as f64;
    let na = (base_a * alpha.clamp(0.0, 1.0)).round() as u32;
    (rgba & 0xFFFFFF00) | na.min(255)
}

fn draw_trash_card(cg_ctx: *mut c_void, r: Rect, is_red: bool, alpha: f64) {
    if alpha <= 0.01 {
        return;
    }
    let fill = scale_alpha(if is_red { 0xFF453A38 } else { 0x16191EF5 }, alpha);
    let stroke = scale_alpha(if is_red { 0xFF453AE0 } else { 0xFFFFFF20 }, alpha);
    let icon_c = scale_alpha(if is_red { 0xFF6961FF } else { 0xD0D4DCE6 }, alpha);

    let cx = r.x + r.w * 0.5;
    let cy = r.y + r.h * 0.5;
    let lid_lift = if is_red { -1.5 } else { 0.0 };

    unsafe {
        // 64x64 rounded card
        tm_draw_rounded_rect(cg_ctx, r.x, r.y, r.w, r.h, 16.0, fill, stroke, 1.25);
        // Top handle
        tm_draw_rounded_rect(cg_ctx, cx - 4.0, cy - 14.5 + lid_lift, 8.0, 2.5, 1.2, icon_c, 0, 0.0);
        // Lid bar
        tm_draw_rounded_rect(cg_ctx, cx - 11.5, cy - 11.0 + lid_lift, 23.0, 2.5, 1.2, icon_c, 0, 0.0);
        // Can body (crisp outline)
        tm_draw_rounded_rect(cg_ctx, cx - 9.0, cy - 7.0, 18.0, 20.0, 3.0, 0, icon_c, 1.8);
        // Two inner vertical ribs
        tm_draw_rounded_rect(cg_ctx, cx - 3.5, cy - 2.5, 1.6, 11.0, 0.8, icon_c, 0, 0.0);
        tm_draw_rounded_rect(cg_ctx, cx + 1.9, cy - 2.5, 1.6, 11.0, 0.8, icon_c, 0, 0.0);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_mouse_move(win_id: u32, x: f64, y: f64) {
    with_app(|app| {
        let mut cursor_kind = 0i32;
        if let Some(ws) = app.windows.get_mut(&win_id) {
            ws.mouse_pos = Some((x, y));
            ws.sync_tabbar_anim();
            if let Some(dh) = ws.divider_rects.iter().find(|d| d.hit_test(x, y)) {
                cursor_kind = match dh.dir {
                    SplitDir::Horizontal => 1,
                    SplitDir::Vertical => 2,
                };
            } else {
                for &(_, pr) in &ws.pane_rects {
                    let dr = dash_rect_for_pane(pr);
                    if x >= dr.x - 10.0 && x <= dr.x + dr.w + 10.0 && y >= dr.y - 8.0 && y <= dr.y + dr.h + 8.0 {
                        cursor_kind = 3;
                        break;
                    }
                }
            }
        }
        app.update_anim_timer();
        unsafe {
            tm_set_cursor(cursor_kind);
            tm_invalidate_window(win_id);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_mouse_exit(win_id: u32) {
    with_app(|app| {
        if let Some(ws) = app.windows.get_mut(&win_id) {
            ws.mouse_pos = None;
            ws.sync_tabbar_anim();
        }
        app.update_anim_timer();
        unsafe {
            tm_set_cursor(0);
            tm_invalidate_window(win_id);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_mouse_down(
    win_id: u32,
    x: f64,
    y: f64,
    button: i32,
    clicks: i32,
    _mods: u64,
) {
    // Middle click on bottom tab bar:
    // - Inside a focused group tab (sub-pills): kills ONLY the targeted individual pane/tab
    // - On an unfocused group tab or single tab: kills that entire tab / group tab
    if button == 2 {
        let mut close_win = false;
        with_app(|app| {
            let hit = app.windows.get(&win_id).and_then(|ws| {
                if !ws.shows_tab_bar() || ws.tabbar_h_cur < 4.0 || y < ws.height - ws.tabbar_h_cur {
                    return None;
                }
                // Check individual sub-pills of focused group tab FIRST
                for &(_tidx, pid, cr, _) in &ws.chip_rects {
                    if cr.contains(x, y) {
                        return Some((None, Some(pid)));
                    }
                }
                // Otherwise check whole tabs / unfocused group tabs
                for &(tidx, tr, _) in &ws.tab_rects {
                    if tr.contains(x, y) {
                        return Some((Some(tidx), None));
                    }
                }
                None
            });
            if let Some((tab_opt, pane_opt)) = hit {
                if let Some(pid) = pane_opt {
                    close_win = app.close_pane(win_id, pid, true);
                } else if let Some(tidx) = tab_opt {
                    close_win = app.close_tab(win_id, tidx);
                }
                if !close_win {
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        ws.sync_tabbar_anim();
                        ws.recompute_layout();
                    }
                    app.update_anim_timer();
                    unsafe { tm_invalidate_window(win_id); }
                }
            }
        });
        if close_win {
            unsafe { tm_close_window(win_id); }
        }
        return;
    }

    // Right click -> check bottom tab bar FIRST (Rename Tab / Rename Tab Group!), else pane menu!
    if button == 3 {
        let tab_hit = with_app(|app| {
            let ws = app.windows.get(&win_id)?;
            if !ws.shows_tab_bar() || y < ws.height - ws.tabbar_h_cur {
                return None;
            }
            let multi_tab = ws.tabs.len() > 1;
            // Check individual split chip inside a focused 2–3 tile group first
            for &(tidx, pid, cr, _) in &ws.chip_rects {
                if cr.contains(x, y) {
                    let is_group = ws.tabs.get(tidx).is_some_and(|t| t.root.pane_count() > 1);
                    return Some((tidx as u32, pid, is_group, true, multi_tab));
                }
            }
            // Otherwise check whole tab card (single tab OR unfocused / 4+ tiled group)
            for &(tidx, tr, _) in &ws.tab_rects {
                if tr.contains(x, y) {
                    let is_group = ws.tabs.get(tidx).is_some_and(|t| t.root.pane_count() > 1);
                    return Some((tidx as u32, 0u32, is_group, false, multi_tab));
                }
            }
            None
        })
        .flatten();
        if let Some((tab_idx, pane_id, is_group, has_pane, multi_tab)) = tab_hit {
            unsafe {
                tm_show_tab_context_menu(win_id, tab_idx, pane_id, x, y, is_group, has_pane, multi_tab);
            }
            return;
        }

        let menu_args = with_app(|app| {
            let info = app.windows.get_mut(&win_id).and_then(|ws| {
                ws.recompute_layout();
                let pane_id = ws
                    .pane_rects
                    .iter()
                    .find(|(_, r)| r.contains(x, y))
                    .map(|(id, _)| *id)
                    .or_else(|| ws.current_tab().map(|t| t.focused_pane))?;
                if let Some(tab) = ws.current_tab_mut() {
                    tab.focused_pane = pane_id;
                }
                let in_split = ws.current_tab().is_some_and(|t| t.root.pane_count() > 1);
                let multi_tab = ws.tabs.len() > 1;
                Some((pane_id, in_split, multi_tab))
            })?;
            let (pane_id, in_split, multi_tab) = info;
            let (has_sel, read_only) = app
                .panes
                .get(&pane_id)
                .map(|p| {
                    let g = p.grid.lock().unwrap();
                    (g.selection.is_some(), g.read_only)
                })
                .unwrap_or((false, false));
            Some((pane_id, has_sel, in_split, read_only, multi_tab))
        })
        .flatten();
        if let Some((pane_id, has_sel, in_split, read_only, multi_tab)) = menu_args {
            unsafe {
                tm_invalidate_window(win_id);
                tm_show_context_menu(win_id, pane_id, x, y, has_sel, in_split, read_only, multi_tab);
            }
        }
        return;
    }

    // Double-click on bottom tab bar -> inline rename that exact tab or chip!
    if button == 1 && clicks >= 2 {
        let hit = with_app(|app| {
            let ws = app.windows.get(&win_id)?;
            if !ws.shows_tab_bar() || y < ws.height - ws.tabbar_h_cur {
                return None;
            }
            for &(tidx, pid, cr, _) in &ws.chip_rects {
                if cr.contains(x, y) {
                    return Some((tidx as u32, pid, true));
                }
            }
            for &(tidx, tr, _) in &ws.tab_rects {
                if tr.contains(x, y) {
                    return Some((tidx as u32, 0u32, false));
                }
            }
            None
        })
        .flatten();
        if let Some((tidx, pid, is_pane)) = hit {
            tm_on_tab_menu_action(win_id, tidx, pid, if is_pane { 21 } else { 20 });
            return;
        }
    }

    let mut close_win = false;
    with_app(|app| {
        // Left click: check bottom tab bar first
        let mut close_tab_idx = None;
        let mut close_chip_pane = None;
        let mut start_drag: Option<DragKind> = None;

        if let Some(ws) = app.windows.get_mut(&win_id) {
            ws.ghost_glide = None;
            if ws.shows_tab_bar() && ws.tabbar_h_cur > 4.0 && y >= ws.height - ws.tabbar_h_cur {
                for &(tidx, pid, cr, close_r) in &ws.chip_rects {
                    if close_r.contains(x, y) {
                        close_chip_pane = Some(pid);
                        break;
                    }
                    if cr.contains(x, y) {
                        ws.switch_to_tab(tidx);
                        if let Some(t) = ws.tabs.get_mut(tidx) {
                            t.focused_pane = pid;
                        }
                        start_drag = Some(DragKind::Dash {
                            pane_id: pid,
                            start: (x, y),
                            cur: (x, y),
                            started: false,
                            morph_start: None,
                        });
                        break;
                    }
                }
                if close_chip_pane.is_none() && start_drag.is_none() {
                    for &(tidx, tr, close_r) in &ws.tab_rects {
                        if close_r.contains(x, y) {
                            close_tab_idx = Some(tidx);
                            break;
                        }
                        if tr.contains(x, y) {
                            ws.switch_to_tab(tidx);
                            start_drag = Some(DragKind::Tab {
                                tab_idx: tidx,
                                start: (x, y),
                                cur: (x, y),
                                started: false,
                                morph_start: None,
                            });
                            break;
                        }
                    }
                }
                ws.drag = start_drag;
            } else {
                ws.recompute_layout();
                let hit_divider = ws.divider_rects.iter().find(|d| d.hit_test(x, y)).copied();
                let mut hit_dash = None;
                if hit_divider.is_none() {
                    for &(pid, pr) in &ws.pane_rects {
                        let dr = dash_rect_for_pane(pr);
                        if x >= dr.x - 10.0 && x <= dr.x + dr.w + 10.0 && y >= dr.y - 8.0 && y <= dr.y + dr.h + 8.0 {
                            hit_dash = Some(pid);
                            break;
                        }
                    }
                }
                if let Some(dh) = hit_divider {
                    ws.drag = Some(DragKind::Divider {
                        split_id: dh.split_id,
                        dir: dh.dir,
                        parent_rect: dh.parent_rect,
                    });
                } else if let Some(pid) = hit_dash {
                    ws.drag = Some(DragKind::Dash {
                        pane_id: pid,
                        start: (x, y),
                        cur: (x, y),
                        started: false,
                        morph_start: None,
                    });
                } else if let Some((pid, pr)) = ws.pane_rects.iter().find(|(_, r)| r.contains(x, y)).copied() {
                    if let Some(tab) = ws.current_tab_mut() {
                        tab.focused_pane = pid;
                    }
                    let col = ((x - pr.x - PANE_PAD_X) / app.cell_w).floor().max(0.0) as usize;
                    let row = ((y - pr.y - PANE_PAD_TOP) / app.cell_h).floor().max(0.0) as usize;
                    if let Some(p) = app.panes.get(&pid) {
                        let mut g = p.grid.lock().unwrap();
                        g.selection = None;
                    }
                    ws.drag = Some(DragKind::Select {
                        pane_id: pid,
                        anchor: (row, col),
                    });
                }
            }
        }

        if let Some(tidx) = close_tab_idx {
            close_win = app.close_tab(win_id, tidx);
        } else if let Some(pid) = close_chip_pane {
            close_win = app.close_pane(win_id, pid, true);
        } else {
            app.sync_pty_sizes(win_id);
            app.update_anim_timer();
            unsafe { tm_invalidate_window(win_id); }
        }
    });
    if close_win {
        unsafe { tm_close_window(win_id); }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_mouse_drag(win_id: u32, x: f64, y: f64) {
    with_app(|app| {
        let mut cross_target: Option<(u32, f64, f64)> = None;
        let mut show_mini_preview = false;
        let mut clear_others = false;
        let mut needs_anim = false;
        let mut resized_divider = false;

        if let Some(ws) = app.windows.get_mut(&win_id) {
            ws.mouse_pos = Some((x, y));
            let w = ws.width;
            let h = ws.height;

            match &mut ws.drag {
                Some(DragKind::Select { pane_id, anchor }) => {
                    let pid = *pane_id;
                    let anc = *anchor;
                    if let Some((_, pr)) = ws.pane_rects.iter().find(|(id, _)| *id == pid) {
                        let col = ((x - pr.x - PANE_PAD_X) / app.cell_w).floor().max(0.0) as usize;
                        let row = ((y - pr.y - PANE_PAD_TOP) / app.cell_h).floor().max(0.0) as usize;
                        if let Some(p) = app.panes.get(&pid) {
                            let mut g = p.grid.lock().unwrap();
                            let r = row.min(g.rows.saturating_sub(1));
                            let c = col.min(g.cols.saturating_sub(1));
                            g.selection = Some((anc, (r, c)));
                        }
                    }
                }
                Some(DragKind::Dash {
                    pane_id,
                    start,
                    cur,
                    started,
                    morph_start,
                }) => {
                    let pid = *pane_id;
                    *cur = (x, y);
                    if !*started {
                        if (x - start.0).hypot(y - start.1) < 6.0 {
                            return;
                        }
                        *started = true;
                        *morph_start = Some(Instant::now());
                        needs_anim = true;
                    }
                    let outside_strict = x < 0.0 || x > w || y < 0.0 || y > h;
                    let outside_margin = x < -24.0 || x > w + 24.0 || y < -24.0 || y > h + 24.0;
                    if outside_strict {
                        ws.trash_hovered_at = None;
                        let mut twid = 0u32;
                        let mut tx = 0.0;
                        let mut ty = 0.0;
                        if unsafe { tm_hit_test_other_window(win_id, &mut twid, &mut tx, &mut ty) } {
                            ws.tile_preview = None;
                            ws.tabbar_drop_active = false;
                            cross_target = Some((twid, tx, ty));
                        } else if outside_margin {
                            ws.tile_preview = None;
                            ws.tabbar_drop_active = false;
                            clear_others = true;
                            show_mini_preview = true;
                        }
                    } else {
                        clear_others = true;
                        let on_trash = ws.trash_rect().contains(x, y);
                        if on_trash {
                            if ws.trash_hovered_at.is_none() {
                                ws.trash_hovered_at = Some(Instant::now());
                                needs_anim = true;
                            }
                            ws.tile_preview = None;
                            ws.tabbar_drop_active = false;
                        } else {
                            ws.trash_hovered_at = None;
                            let in_split = ws.current_tab().is_some_and(|t| t.root.pane_count() > 1);
                            if in_split && y >= (h - 46.0).max(0.0) {
                                ws.tabbar_drop_active = true;
                                ws.tile_preview = None;
                            } else {
                                ws.tabbar_drop_active = false;
                                ws.recompute_layout();
                                ws.tile_preview = ws
                                    .pane_rects
                                    .iter()
                                    .find(|(id, r)| *id != pid && r.contains(x, y))
                                    .map(|(_, r)| tile_rect_for_zone(*r, compute_drop_zone(*r, x, y)));
                            }
                        }
                    }
                }
                Some(DragKind::Tab {
                    start,
                    cur,
                    started,
                    morph_start,
                    ..
                }) => {
                    *cur = (x, y);
                    if !*started {
                        if (x - start.0).hypot(y - start.1) < 6.0 {
                            return;
                        }
                        *started = true;
                        *morph_start = Some(Instant::now());
                        needs_anim = true;
                    }
                    let outside_strict = x < 0.0 || x > w || y < 0.0 || y > h;
                    let outside_margin = x < -24.0 || x > w + 24.0 || y < -24.0 || y > h + 24.0;
                    if outside_strict {
                        ws.trash_hovered_at = None;
                        let mut twid = 0u32;
                        let mut tx = 0.0;
                        let mut ty = 0.0;
                        if unsafe { tm_hit_test_other_window(win_id, &mut twid, &mut tx, &mut ty) } {
                            ws.tile_preview = None;
                            cross_target = Some((twid, tx, ty));
                        } else if outside_margin {
                            ws.tile_preview = None;
                            clear_others = true;
                            show_mini_preview = true;
                        }
                    } else {
                        clear_others = true;
                        if ws.trash_rect().contains(x, y) {
                            if ws.trash_hovered_at.is_none() {
                                ws.trash_hovered_at = Some(Instant::now());
                                needs_anim = true;
                            }
                            ws.tile_preview = None;
                        } else {
                            ws.trash_hovered_at = None;
                            ws.recompute_layout();
                            ws.tile_preview = if y < h - TAB_BAR_H {
                                ws.pane_rects
                                    .iter()
                                    .find(|(_, r)| r.contains(x, y))
                                    .map(|(_, r)| tile_rect_for_zone(*r, compute_drop_zone(*r, x, y)))
                            } else {
                                None
                            };
                        }
                    }
                }
                Some(DragKind::Divider {
                    split_id,
                    dir,
                    parent_rect,
                }) => {
                    let sid = *split_id;
                    let d = *dir;
                    let pr = *parent_rect;
                    let ratio = match d {
                        SplitDir::Horizontal => ((x - pr.x) / pr.w.max(1.0)).clamp(0.10, 0.90),
                        SplitDir::Vertical => ((y - pr.y) / pr.h.max(1.0)).clamp(0.10, 0.90),
                    };
                    if let Some(tab) = ws.current_tab_mut() {
                        tab.root.set_split_ratio(sid, ratio);
                    }
                    ws.recompute_layout();
                    resized_divider = true;
                }
                None => {}
            }
        }

        if let Some((twid, tx, ty)) = cross_target {
            unsafe { tm_hide_drag_preview(); }
            app.clear_other_previews(win_id, Some(twid));
            if let Some(tws) = app.windows.get_mut(&twid) {
                tws.recompute_layout();
                if ty >= (tws.height - 46.0).max(0.0) {
                    tws.tabbar_drop_active = true;
                    tws.tile_preview = None;
                } else {
                    tws.tabbar_drop_active = false;
                    tws.tile_preview = tws
                        .pane_rects
                        .iter()
                        .find(|(_, r)| r.contains(tx, ty))
                        .map(|(_, r)| tile_rect_for_zone(*r, compute_drop_zone(*r, tx, ty)));
                }
                unsafe { tm_invalidate_window(twid); }
            }
        } else {
            if clear_others {
                app.clear_other_previews(win_id, None);
            }
            if show_mini_preview {
                unsafe { tm_update_drag_preview(); }
            } else {
                unsafe { tm_hide_drag_preview(); }
            }
        }

        if resized_divider {
            app.sync_pty_sizes(win_id);
        }
        if needs_anim {
            app.update_anim_timer();
        }
        unsafe { tm_invalidate_window(win_id); }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_mouse_up(win_id: u32, x: f64, y: f64) {
    let mut deferred_close: Option<u32> = None;
    let mut deferred_create: Option<(u32, f64, f64, bool)> = None;

    with_app(|app| {
        unsafe { tm_hide_drag_preview(); }
        app.clear_other_previews(win_id, None);

        let (drag, w, h, trash_r) = match app.windows.get_mut(&win_id) {
            Some(ws) => {
                let tr = ws.trash_rect();
                ws.tile_preview = None;
                ws.tabbar_drop_active = false;
                ws.trash_hovered_at = None;
                (ws.drag.take(), ws.width, ws.height, tr)
            }
            None => return,
        };

        match drag {
            Some(DragKind::Dash {
                pane_id,
                started: true,
                ..
            }) => {
                // 0. Dropped inside 64px Trashcan card -> kill tile + vertical shake + fade-down!
                if trash_r.contains(x, y) {
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        ws.trash_drop_anim = Some(TrashDropAnim {
                            rect: trash_r,
                            started_at: Instant::now(),
                        });
                    }
                    if app.close_pane(win_id, pane_id, true) {
                        deferred_close = Some(win_id);
                    }
                    app.update_anim_timer();
                    unsafe { tm_invalidate_window(win_id); }
                    return;
                }

                let outside_strict = x < 0.0 || x > w || y < 0.0 || y > h;
                let outside_margin = x < -24.0 || x > w + 24.0 || y < -24.0 || y > h + 24.0;

                if outside_strict {
                    let mut twid = 0u32;
                    let mut tx = 0.0;
                    let mut ty = 0.0;
                    if unsafe { tm_hit_test_other_window(win_id, &mut twid, &mut tx, &mut ty) } {
                        if app.close_pane(win_id, pane_id, false) {
                            deferred_close = Some(win_id);
                        }
                        app.merge_pane_into_window(twid, pane_id, tx, ty);
                        return;
                    }
                }

                if outside_margin {
                    let can_tear = app.windows.get(&win_id).is_some_and(|ws| {
                        ws.tabs.len() > 1 || ws.current_tab().is_some_and(|t| t.root.pane_count() > 1)
                    });
                    if can_tear {
                        if app.close_pane(win_id, pane_id, false) {
                            deferred_close = Some(win_id);
                        }
                        deferred_create = Some(app.prepare_window_with_pane(Some(pane_id), true));
                        return;
                    }
                }

                let in_split = app
                    .windows
                    .get(&win_id)
                    .and_then(|ws| ws.current_tab())
                    .is_some_and(|t| t.root.pane_count() > 1);
                if in_split && !outside_strict && y >= (h - 46.0).max(0.0) {
                    app.detach_pane_to_new_tab(win_id, pane_id);
                    return;
                }

                if !outside_strict {
                    // Use the collapsed pane_rects already computed during drag (before ws.drag.take() un-collapsed it!)
                    let target = app.windows.get(&win_id).and_then(|ws| {
                        ws.pane_rects
                            .iter()
                            .find(|(id, r)| *id != pane_id && r.contains(x, y))
                            .copied()
                    });
                    if let Some((target_pid, bounds)) = target {
                        let zone = compute_drop_zone(bounds, x, y);
                        let dest_preview = tile_rect_for_zone(bounds, zone);
                        let (dir, first) = match zone {
                            DropZone::Left => (SplitDir::Horizontal, true),
                            DropZone::Right => (SplitDir::Horizontal, false),
                            DropZone::Top => (SplitDir::Vertical, true),
                            DropZone::Bottom => (SplitDir::Vertical, false),
                        };
                        if let Some(ws) = app.windows.get_mut(&win_id) {
                            if let Some(tab) = ws.current_tab_mut() {
                                tab.root.remove_pane(pane_id);
                                tab.root.split_pane(target_pid, pane_id, dir, first);
                                tab.focused_pane = pane_id;
                            }
                            ws.ghost_glide = Some(GhostGlide {
                                from: Rect { x: x - 32.0, y: y - 32.0, w: 64.0, h: 64.0 },
                                to: dash_rect_for_pane(dest_preview),
                                started_at: Instant::now(),
                            });
                        }
                        app.sync_pty_sizes(win_id);
                        app.update_anim_timer();
                        unsafe { tm_invalidate_window(win_id); }
                        return;
                    }
                }

                if let Some(ws) = app.windows.get_mut(&win_id) {
                    ws.recompute_layout();
                    if let Some((_, pr)) = ws.pane_rects.iter().find(|(id, _)| *id == pane_id).copied() {
                        ws.ghost_glide = Some(GhostGlide {
                            from: Rect { x: x - 32.0, y: y - 32.0, w: 64.0, h: 64.0 },
                            to: dash_rect_for_pane(pr),
                            started_at: Instant::now(),
                        });
                    }
                }
                app.sync_pty_sizes(win_id);
                app.update_anim_timer();
                unsafe { tm_invalidate_window(win_id); }
            }
            Some(DragKind::Tab {
                tab_idx,
                started: true,
                ..
            }) => {
                if trash_r.contains(x, y) {
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        ws.trash_drop_anim = Some(TrashDropAnim {
                            rect: trash_r,
                            started_at: Instant::now(),
                        });
                    }
                    if app.close_tab(win_id, tab_idx) {
                        deferred_close = Some(win_id);
                    }
                    app.update_anim_timer();
                    unsafe { tm_invalidate_window(win_id); }
                    return;
                }
                let outside_strict = x < 0.0 || x > w || y < 0.0 || y > h;
                let outside_margin = x < -24.0 || x > w + 24.0 || y < -24.0 || y > h + 24.0;
                let first_pane = app
                    .windows
                    .get(&win_id)
                    .and_then(|ws| ws.tabs.get(tab_idx))
                    .and_then(|t| {
                        let mut ps = Vec::new();
                        t.root.collect_panes(&mut ps);
                        ps.into_iter().next()
                    });
                if let Some(pid) = first_pane {
                    if outside_strict {
                        let mut twid = 0u32;
                        let mut tx = 0.0;
                        let mut ty = 0.0;
                        if unsafe { tm_hit_test_other_window(win_id, &mut twid, &mut tx, &mut ty) } {
                            if app.close_pane(win_id, pid, false) {
                                deferred_close = Some(win_id);
                            }
                            app.merge_pane_into_window(twid, pid, tx, ty);
                            return;
                        }
                    }
                    if outside_margin && app.windows.get(&win_id).is_some_and(|ws| ws.tabs.len() > 1) {
                        if app.close_pane(win_id, pid, false) {
                            deferred_close = Some(win_id);
                        }
                        deferred_create = Some(app.prepare_window_with_pane(Some(pid), true));
                        return;
                    }
                }
                unsafe { tm_invalidate_window(win_id); }
            }
            _ => {
                unsafe { tm_invalidate_window(win_id); }
            }
        }
    });

    if let Some((wid, w, h, center)) = deferred_create {
        unsafe { tm_create_window(wid, w, h, center); }
    }
    if let Some(cwid) = deferred_close {
        unsafe { tm_close_window(cwid); }
    }
}


#[unsafe(no_mangle)]
pub extern "C" fn tm_on_scroll(win_id: u32, x: f64, y: f64, dy: f64, mods: u64) {
    with_app(|app| {
        const CMD_MASK: u64 = 1 << 20;
        if (mods & CMD_MASK) != 0 {
            if dy > 0.0 {
                app.adjust_font_size(1.0, false);
            } else if dy < 0.0 {
                app.adjust_font_size(-1.0, false);
            }
            return;
        }
        let pid = app.windows.get(&win_id).and_then(|ws| {
            ws.pane_rects
                .iter()
                .find(|(_, r)| r.contains(x, y))
                .map(|(id, _)| *id)
                .or_else(|| ws.current_tab().map(|t| t.focused_pane))
        });
        if let Some(pid) = pid {
            if let Some(p) = app.panes.get(&pid) {
                let lines = (dy / 10.0).round() as isize;
                if lines != 0 {
                    p.grid.lock().unwrap().scroll_view(lines);
                    unsafe { tm_invalidate_window(win_id); }
                }
            }
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_key_down(
    win_id: u32,
    keycode: u16,
    mods: u64,
    utf8_ptr: *const u8,
    utf8_len: usize,
) {
    let text = if !utf8_ptr.is_null() && utf8_len > 0 {
        unsafe { std::str::from_utf8(std::slice::from_raw_parts(utf8_ptr, utf8_len)).unwrap_or("") }
    } else {
        ""
    };

    const SHIFT_MASK: u64 = 1 << 17;
    const CTRL_MASK: u64 = 1 << 18;
    const OPT_MASK: u64 = 1 << 19;
    const CMD_MASK: u64 = 1 << 20;

    let cmd = (mods & CMD_MASK) != 0;
    let shift = (mods & SHIFT_MASK) != 0;
    let ctrl = (mods & CTRL_MASK) != 0;
    let opt = (mods & OPT_MASK) != 0;

    let mut deferred_close: Option<u32> = None;
    let mut deferred_manager: Option<(u32, i32)> = None;
    with_app(|app| {
        let focused = app
            .windows
            .get(&win_id)
            .and_then(|ws| ws.current_tab())
            .map(|t| t.focused_pane);

        // macOS Command shortcuts
        if cmd {
            match text.to_ascii_lowercase().as_str() {
                "o" if shift => {
                    deferred_manager = Some((win_id, 2));
                    return;
                }
                "s" if shift => {
                    deferred_manager = Some((win_id, 0));
                    return;
                }
                "a" if shift => {
                    deferred_manager = Some((win_id, 1));
                    return;
                }
                "t" => {
                    app.add_new_tab(win_id);
                    return;
                }
                "w" => {
                    if focused.is_some_and(|pid| app.close_pane(win_id, pid, true)) {
                        deferred_close = Some(win_id);
                    }
                    return;
                }
                "d" => {
                    if let Some(pid) = focused {
                        let dir = if shift { SplitDir::Vertical } else { SplitDir::Horizontal };
                        app.split_pane(win_id, pid, dir, false);
                    }
                    return;
                }
                "c" => {
                    if let Some(pid) = focused {
                        if let Some(sel) = app.panes.get(&pid).and_then(|p| p.grid.lock().unwrap().selected_text()) {
                            unsafe { tm_clipboard_set(sel.as_ptr(), sel.len()); }
                        }
                    }
                    return;
                }
                "v" => {
                    if let Some(pid) = focused {
                        paste_to_pane(app, pid);
                    }
                    return;
                }
                "=" | "+" => {
                    app.adjust_font_size(1.0, false);
                    return;
                }
                "-" => {
                    app.adjust_font_size(-1.0, false);
                    return;
                }
                "0" => {
                    app.adjust_font_size(0.0, true);
                    return;
                }
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
                    let idx = (text.as_bytes()[0] - b'1') as usize;
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        if idx < ws.tabs.len() {
                            ws.switch_to_tab(idx);
                            ws.peek_tabbar();
                            ws.recompute_layout();
                            app.update_anim_timer();
                            unsafe { tm_invalidate_window(win_id); }
                        }
                    }
                    return;
                }
                "[" | "{" => {
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        if ws.tabs.len() > 1 {
                            let next = if ws.active_tab == 0 { ws.tabs.len() - 1 } else { ws.active_tab - 1 };
                            ws.switch_to_tab(next);
                            ws.peek_tabbar();
                            ws.recompute_layout();
                            app.update_anim_timer();
                            unsafe { tm_invalidate_window(win_id); }
                        }
                    }
                    return;
                }
                "]" | "}" => {
                    if let Some(ws) = app.windows.get_mut(&win_id) {
                        if ws.tabs.len() > 1 {
                            let next = (ws.active_tab + 1) % ws.tabs.len();
                            ws.switch_to_tab(next);
                            ws.peek_tabbar();
                            ws.recompute_layout();
                            app.update_anim_timer();
                            unsafe { tm_invalidate_window(win_id); }
                        }
                    }
                    return;
                }
                _ => return,
            }
        }

        // Ctrl+Shift+Z -> reopen most recently closed tab or group sub-pane from in-memory stack
        if ctrl && shift && (keycode == 6 || text.eq_ignore_ascii_case("z")) {
            app.reopen_closed_tab(win_id);
            return;
        }

        // Ctrl+Tab / Ctrl+Shift+Tab -> switch next/prev tab + auto-show tab bar
        if ctrl && keycode == 48 {
            if let Some(ws) = app.windows.get_mut(&win_id) {
                if ws.tabs.len() > 1 {
                    let next = if shift {
                        if ws.active_tab == 0 { ws.tabs.len() - 1 } else { ws.active_tab - 1 }
                    } else {
                        (ws.active_tab + 1) % ws.tabs.len()
                    };
                    ws.switch_to_tab(next);
                    ws.peek_tabbar();
                    ws.recompute_layout();
                    app.update_anim_timer();
                    unsafe { tm_invalidate_window(win_id); }
                }
            }
            return;
        }

        // Alt + Arrow keys -> spatial split focus
        if opt && matches!(keycode, 123 | 124 | 125 | 126) {
            if let Some(ws) = app.windows.get_mut(&win_id) {
                ws.recompute_layout();
                if let Some(cur_pid) = ws.current_tab().map(|t| t.focused_pane) {
                    if let Some((_, cr)) = ws.pane_rects.iter().find(|(id, _)| *id == cur_pid).copied() {
                        let cx = cr.x + cr.w * 0.5;
                        let cy = cr.y + cr.h * 0.5;
                        let best = ws
                            .pane_rects
                            .iter()
                            .filter(|(id, _)| *id != cur_pid)
                            .filter(|(_, r)| {
                                let rx = r.x + r.w * 0.5;
                                let ry = r.y + r.h * 0.5;
                                match keycode {
                                    123 => rx < cx - 4.0, // Left
                                    124 => rx > cx + 4.0, // Right
                                    126 => ry < cy - 4.0, // Up
                                    125 => ry > cy + 4.0, // Down
                                    _ => false,
                                }
                            })
                            .min_by(|(_, a), (_, b)| {
                                let da = ((a.x + a.w * 0.5) - cx).hypot((a.y + a.h * 0.5) - cy);
                                let db = ((b.x + b.w * 0.5) - cx).hypot((b.y + b.h * 0.5) - cy);
                                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .map(|(id, _)| *id);
                        if let Some(next_pid) = best {
                            if let Some(tab) = ws.current_tab_mut() {
                                tab.focused_pane = next_pid;
                            }
                            unsafe { tm_invalidate_window(win_id); }
                        }
                    }
                }
            }
            return;
        }

        let Some(pid) = focused else { return };
        let Some(sess) = app.panes.get(&pid) else { return };
        let app_keys = sess.grid.lock().unwrap().app_cursor_keys;

        // Special macOS keycodes -> ANSI escape sequences
        let seq: Option<&[u8]> = match keycode {
            36 | 76 => Some(b"\r"),     // Return / Enter
            48 => Some(if shift { b"\x1b[Z" } else { b"\t" }),
            51 => Some(b"\x7f"),        // Backspace
            53 => Some(b"\x1b"),        // Escape
            117 => Some(b"\x1b[3~"),    // Forward Delete
            115 => Some(b"\x1b[H"),     // Home
            119 => Some(b"\x1b[F"),     // End
            116 => Some(b"\x1b[5~"),    // Page Up
            121 => Some(b"\x1b[6~"),    // Page Down
            126 => Some(if app_keys { b"\x1bOA" } else { b"\x1b[A" }), // Up
            125 => Some(if app_keys { b"\x1bOB" } else { b"\x1b[B" }), // Down
            124 => Some(if app_keys { b"\x1bOC" } else { b"\x1b[C" }), // Right
            123 => Some(if app_keys { b"\x1bOD" } else { b"\x1b[D" }), // Left
            _ => None,
        };

        if let Some(bytes) = seq {
            sess.write_bytes(bytes);
            return;
        }

        if ctrl && !text.is_empty() {
            let b = text.as_bytes()[0];
            if b.is_ascii_alphabetic() {
                let c = (b.to_ascii_lowercase() - b'a') + 1;
                sess.write_bytes(&[c]);
                return;
            }
        }

        if !text.is_empty() {
            sess.write_bytes(text.as_bytes());
        }
    });
    if let Some(cwid) = deferred_close {
        unsafe { tm_close_window(cwid); }
    }
    if let Some((mwid, mode)) = deferred_manager {
        match mode {
            0 => open_ssh_manager(mwid),
            1 => open_password_manager(mwid),
            2 => open_session_manager(mwid),
            _ => {}
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_manager_action(
    win_id: u32,
    action: i32,
    a_ptr: *const u8,
    a_len: usize,
    b_ptr: *const u8,
    b_len: usize,
    c_ptr: *const u8,
    c_len: usize,
    d_ptr: *const u8,
    d_len: usize,
) {
    let s = |p: *const u8, n: usize| -> String {
        if p.is_null() || n == 0 {
            return String::new();
        }
        unsafe { std::str::from_utf8(std::slice::from_raw_parts(p, n)).unwrap_or("").to_string() }
    };
    let a = s(a_ptr, a_len);
    let b = s(b_ptr, b_len);
    let c = s(c_ptr, c_len);
    let d = s(d_ptr, d_len);

    match action {
        // SSH Connect -> write `ssh [-p port] [user@]host\n` to focused PTY
        1 => {
            let mut cmd = String::from("ssh");
            if !d.is_empty() && d != "22" {
                cmd.push_str(" -p ");
                cmd.push_str(&d);
            }
            cmd.push(' ');
            if !c.is_empty() {
                cmd.push_str(&c);
                cmd.push('@');
            }
            cmd.push_str(&b);
            cmd.push('\n');
            with_app(|app| {
                if let Some(pid) = app.windows.get(&win_id).and_then(|ws| ws.current_tab()).map(|t| t.focused_pane) {
                    if let Some(sess) = app.panes.get(&pid) {
                        sess.write_bytes(cmd.as_bytes());
                    }
                }
            });
        }
        // SSH Add
        2 => {
            let mut servers = load_ssh_servers();
            servers.retain(|srv| srv.name != a);
            servers.push(SshServer { name: a, host: b, user: c, port: if d.is_empty() { "22".into() } else { d } });
            save_ssh_servers(&servers);
            open_ssh_manager(win_id);
        }
        // SSH Delete
        3 => {
            let mut servers = load_ssh_servers();
            servers.retain(|srv| srv.name != a);
            save_ssh_servers(&servers);
            open_ssh_manager(win_id);
        }
        // Keychain Password Send -> fetch directly from Apple Keychain, write to PTY, zero buffer
        11 => {
            let mut buf = vec![0u8; 4096];
            let n = unsafe { tm_keychain_get(a.as_ptr(), a.len(), buf.as_mut_ptr(), buf.len()) };
            if n > 0 {
                with_app(|app| {
                    if let Some(pid) = app.windows.get(&win_id).and_then(|ws| ws.current_tab()).map(|t| t.focused_pane) {
                        if let Some(sess) = app.panes.get(&pid) {
                            sess.write_bytes(&buf[..n]);
                            sess.write_bytes(b"\n");
                        }
                    }
                });
            }
            buf.fill(0);
        }
        // Keychain Password Save
        12 => {
            unsafe { tm_keychain_set(a.as_ptr(), a.len(), b.as_ptr(), b.len()); }
            open_password_manager(win_id);
        }
        // Keychain Password Delete
        13 => {
            unsafe { tm_keychain_delete(a.as_ptr(), a.len()); }
            open_password_manager(win_id);
        }
        // Session Manager: Save Current Window
        21 => {
            let name = a.trim().to_string();
            if !name.is_empty() {
                let snap = with_app(|app| app.snapshot_window_named(win_id, name.clone())).flatten();
                if let Some(sess) = snap {
                    let mut all = load_named_sessions();
                    if let Some(existing) = all.iter_mut().find(|s| s.name == name) {
                        *existing = sess;
                    } else {
                        all.push(sess);
                    }
                    save_named_sessions(&all);
                }
            }
            open_session_manager(win_id);
        }
        // Session Manager: Restore Selected Session (named or closed autosave)
        22 => {
            let target: Option<NamedSession> = if let Some(nm) = a.strip_prefix("named:") {
                load_named_sessions().into_iter().find(|s| s.name == nm)
            } else if let Some(path_str) = a.strip_prefix("auto:") {
                fs::read_to_string(path_str)
                    .ok()
                    .and_then(|t| toml::from_str::<NamedSession>(&t).ok())
            } else {
                None
            };
            if let Some(sess) = target {
                with_app(|app| app.restore_named_session(win_id, &sess));
            }
        }
        // Session Manager: Delete Selected Session
        23 => {
            if let Some(nm) = a.strip_prefix("named:") {
                let mut all = load_named_sessions();
                all.retain(|s| s.name != nm);
                save_named_sessions(&all);
            } else if let Some(path_str) = a.strip_prefix("auto:") {
                let _ = fs::remove_file(path_str);
            }
            open_session_manager(win_id);
        }
        _ => {}
    }
}

fn paste_to_pane(app: &AppState, pid: u32) {
    let mut buf = vec![0u8; 65536];
    let n = unsafe { tm_clipboard_get(buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return;
    }
    if let Some(sess) = app.panes.get(&pid) {
        let bp = sess.grid.lock().unwrap().bracketed_paste;
        if bp {
            sess.write_bytes(b"\x1b[200~");
        }
        sess.write_bytes(&buf[..n]);
        if bp {
            sess.write_bytes(b"\x1b[201~");
        }
    }
}

fn start_inline_rename(
    win_id: u32,
    tidx: usize,
    pane_id: u32,
    is_pane: bool,
    center_in_view: bool,
) {
    let params = with_app(|app| {
        let ws = app.windows.get(&win_id)?;
        if is_pane {
            let rect = if center_in_view {
                // Vertically & horizontally centered right on that target terminal tile!
                ws.pane_rects
                    .iter()
                    .find(|(pid, _)| *pid == pane_id)
                    .map(|(_, r)| *r)
                    .unwrap_or_else(|| ws.content_rect())
            } else {
                ws.chip_rects
                    .iter()
                    .find(|(ti, pid, _, _)| *ti == tidx && *pid == pane_id)
                    .map(|(_, _, r, _)| *r)
                    .or_else(|| ws.pane_rects.iter().find(|(pid, _)| *pid == pane_id).map(|(_, r)| *r))
                    .unwrap_or_else(|| ws.content_rect())
            };
            let cur = app
                .pane_custom_names
                .get(&pane_id)
                .cloned()
                .unwrap_or_else(|| app.pane_context_label(pane_id, 0));
            Some((rect, cur))
        } else {
            let is_group = ws.tabs.get(tidx).is_some_and(|t| t.root.pane_count() > 1);
            let rect = if center_in_view || is_group {
                // Group rename (or pane-menu rename): centered right in the middle of the window!
                ws.content_rect()
            } else {
                ws.tab_rects
                    .iter()
                    .find(|(ti, _, _)| *ti == tidx)
                    .map(|(_, r, _)| *r)
                    .unwrap_or_else(|| ws.content_rect())
            };
            let cur = ws
                .tabs
                .get(tidx)
                .and_then(|t| t.custom_title.clone())
                .unwrap_or_default();
            Some((rect, cur))
        }
    })
    .flatten();

    if let Some((rect, cur)) = params {
        if let Ok(cur_c) = CString::new(cur) {
            unsafe {
                tm_begin_inline_rename(
                    win_id,
                    tidx as u32,
                    pane_id,
                    is_pane,
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    cur_c.as_ptr(),
                );
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_inline_rename_commit(
    win_id: u32,
    tab_idx: u32,
    pane_id: u32,
    is_pane: bool,
    utf8_ptr: *const u8,
    utf8_len: usize,
) {
    let raw = if !utf8_ptr.is_null() && utf8_len > 0 {
        unsafe { std::str::from_utf8(std::slice::from_raw_parts(utf8_ptr, utf8_len)).unwrap_or("") }
    } else {
        ""
    };
    let name = raw.trim().to_string();
    let tidx = tab_idx as usize;

    with_app(|app| {
        if is_pane {
            if name.is_empty() {
                app.pane_custom_names.remove(&pane_id);
            } else {
                app.pane_custom_names.insert(pane_id, name);
            }
        } else if let Some(ws) = app.windows.get_mut(&win_id) {
            if let Some(t) = ws.tabs.get_mut(tidx) {
                t.custom_title = if name.is_empty() { None } else { Some(name) };
            }
        }
        app.save_session();
        unsafe { tm_invalidate_window(win_id); }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_tab_menu_action(win_id: u32, tab_idx: u32, pane_id: u32, action_id: i32) {
    let tidx = tab_idx as usize;
    match action_id {
        20 => start_inline_rename(win_id, tidx, 0, false, false),
        21 => start_inline_rename(win_id, tidx, pane_id, true, false),
        22 => {
            let mut close_win = false;
            with_app(|app| {
                close_win = app.close_tab(win_id, tidx);
            });
            if close_win {
                unsafe { tm_close_window(win_id); }
            }
        }
        23 => {
            let mut close_win = false;
            with_app(|app| {
                close_win = app.close_pane(win_id, pane_id, true);
            });
            if close_win {
                unsafe { tm_close_window(win_id); }
            }
        }
        24 => {
            with_app(|app| {
                app.add_new_tab(win_id);
            });
        }
        30..=38 => {
            let color = match action_id {
                31 => Some(0x0A84FF), // Blue
                32 => Some(0xBF5AF2), // Purple
                33 => Some(0xFF375F), // Pink
                34 => Some(0xFF453A), // Red
                35 => Some(0xFF9F0A), // Orange
                36 => Some(0xFFD60A), // Yellow
                37 => Some(0x30D158), // Green
                38 => Some(0x5AC8FA), // Teal
                _ => None,            // Default
            };
            with_app(|app| {
                if let Some(ws) = app.windows.get_mut(&win_id) {
                    if let Some(t) = ws.tabs.get_mut(tidx) {
                        t.color_rgb = color;
                    }
                }
                app.save_session();
                unsafe { tm_invalidate_window(win_id); }
            });
        }
        _ => {}
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_menu_action(win_id: u32, pane_id: u32, action_id: i32) {
    if action_id == 13 {
        let info = with_app(|app| {
            let ws = app.windows.get(&win_id)?;
            let in_split = ws.current_tab().is_some_and(|t| t.root.pane_count() > 1);
            Some((ws.active_tab, in_split))
        })
        .flatten();
        if let Some((active_idx, in_split)) = info {
            // In tiled view, "Rename Tab…" renames that exact targeted tile centered on it!
            start_inline_rename(win_id, active_idx, pane_id, in_split, true);
        }
        return;
    }
    if action_id == 15 {
        let active_idx = with_app(|app| app.windows.get(&win_id).map(|ws| ws.active_tab))
            .flatten()
            .unwrap_or(0);
        // "Rename Group Tab…" renames the entire tiled group centered in the window!
        start_inline_rename(win_id, active_idx, 0, false, true);
        return;
    }

    if action_id == 16 {
        open_session_manager(win_id);
        return;
    }
    if action_id == 17 {
        open_ssh_manager(win_id);
        return;
    }
    if action_id == 18 {
        open_password_manager(win_id);
        return;
    }

    let mut deferred_close: Option<u32> = None;
    with_app(|app| match action_id {
        1 => {
            if let Some(sel) = app.panes.get(&pane_id).and_then(|p| p.grid.lock().unwrap().selected_text()) {
                unsafe { tm_clipboard_set(sel.as_ptr(), sel.len()); }
            }
        }
        2 => paste_to_pane(app, pane_id),
        3 => app.split_pane(win_id, pane_id, SplitDir::Horizontal, false),
        4 => app.split_pane(win_id, pane_id, SplitDir::Horizontal, true),
        5 => app.split_pane(win_id, pane_id, SplitDir::Vertical, false),
        6 => app.split_pane(win_id, pane_id, SplitDir::Vertical, true),
        7 => app.detach_pane_to_new_tab(win_id, pane_id),
        8 => {
            if app.close_pane(win_id, pane_id, true) {
                deferred_close = Some(win_id);
            }
        }
        9 => {
            if let Some(p) = app.panes.get(&pane_id) {
                p.grid.lock().unwrap().reset();
                unsafe { tm_invalidate_window(win_id); }
            }
        }
        10 => {
            if let Some(p) = app.panes.get(&pane_id) {
                let mut g = p.grid.lock().unwrap();
                g.read_only = !g.read_only;
                unsafe { tm_invalidate_window(win_id); }
            }
        }
        11 => {
            if let Some(p) = app.panes.get(&pane_id) {
                let cwd = p.cwd().unwrap_or_else(|| "~".to_string());
                let tty = p.tty_name().unwrap_or_else(|| "tty".to_string());
                let (cols, rows, ro) = {
                    let g = p.grid.lock().unwrap();
                    (g.cols, g.rows, g.read_only)
                };
                let body = format!(
                    "Directory: {cwd}\nTTY: {tty}\nPID: {}\nGrid: {cols}×{rows}\nInput: {}",
                    p.child_pid,
                    if ro { "Read-Only" } else { "Writable" }
                );
                if let (Ok(t), Ok(b)) = (CString::new("Pane Info"), CString::new(body)) {
                    unsafe { tm_show_info_alert(win_id, t.as_ptr(), b.as_ptr()); }
                }
            }
        }
        12 => app.add_new_tab(win_id),
        14 => {
            if let Some(idx) = app.windows.get(&win_id).map(|ws| ws.active_tab) {
                if app.close_tab(win_id, idx) {
                    deferred_close = Some(win_id);
                }
            }
        }
        _ => {}
    });
    if let Some(cwid) = deferred_close {
        unsafe { tm_close_window(cwid); }
    }
}


#[unsafe(no_mangle)]
pub extern "C" fn tm_on_app_terminate() {
    with_app(|app| {
        app.save_session();
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn tm_on_window_close(win_id: u32) {
    with_app(|app| {
        // Save full session + Last-5-Closed autosave BEFORE dropping the window!
        app.save_session();
        if let Some(snap) = app.snapshot_window_named(win_id, String::new()) {
            write_closed_window_autosave(&snap);
        }
        if let Some(ws) = app.windows.remove(&win_id) {
            let mut pids = Vec::new();
            for tab in ws.tabs {
                tab.root.collect_panes(&mut pids);
            }
            for pid in pids {
                app.panes.remove(&pid);
            }
        }
        app.update_anim_timer();
        crate::platform::reclaim_heap_memory();
    });
}
