use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd;
use std::rc::Rc;

use gtk4 as gtk;
use gtk::gdk;
use gtk::glib;
use gtk::graphene;
use gtk::prelude::*;
use vte4::prelude::*;
use vte4::{Format, Terminal};

use crate::{
    Config, Theme, append_tab, attach_font_scroll_handler, close_current_tab,
    close_scrolled_widget, collapse_paned, create_tab, create_terminal_widget,
    find_parent_notebook, find_root_window, find_scrolled_ancestor, find_terminal_in_widget,
    move_focused_panel_to_tab, new_split, rename_current_tab, replace_widget_in_parent, rgba,
    terminal_cwd, terminal_tty_name,
};

/// Exact background color sampled from user's reference screenshot (`RGB 16, 18, 21`).
pub const APPLE_BG_HEX: &str = "#101215";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropZone {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone)]
struct CachedContextMenu {
    card: gtk::Box,
    rect: Rc<Cell<Option<gdk::Rectangle>>>,
    target: Rc<RefCell<Option<(gtk::Overlay, Terminal)>>>,
    copy_btn: gtk::Button,
    paste_btn: gtk::Button,
    split_sep: gtk::Box,
    detach_btn: gtk::Button,
    close_split_btn: gtk::Button,
    ro_icon: gtk::Image,
    ro_label: gtk::Label,
    close_tab_btn: gtk::Button,
}

#[derive(Clone)]
struct RootUi {
    overlay: gtk::Overlay,
    notebook: gtk::Notebook,
    tile_preview: gtk::Box,
    tile_rect: Rc<Cell<Option<gdk::Rectangle>>>,
    ghost_dash: gtk::Box,
    ghost_pos: Rc<Cell<Option<(f64, f64, f64, f64)>>>,
    anim_gen: Rc<Cell<u64>>,
    hover_card: gtk::Box,
    hover_rect: Rc<Cell<Option<gdk::Rectangle>>>,
    hover_gen: Rc<Cell<u64>>,
    ctx_menu: Rc<RefCell<Option<CachedContextMenu>>>,
}

#[derive(Clone)]
struct CollapsedPaned {
    paned: gtk::Paned,
    saved_pos: i32,
    saved_shrink_start: bool,
    saved_shrink_end: bool,
    was_start: bool,
}

#[derive(Clone)]
struct ActiveDashDrag {
    pane: gtk::Overlay,
    dash: Option<gtk::Widget>,
    start_root: (f64, f64),
    orig_dash_rect: (f64, f64, f64, f64),
    in_split: bool,
    started: bool,
    morph_started_at: Option<std::time::Instant>,
    collapsed: Option<CollapsedPaned>,
}

#[derive(Clone)]
struct ActiveTabDrag {
    src_page: gtk::Widget,
    src_tab_widget: gtk::Widget,
    orig_page_idx: u32,
    start_root: (f64, f64),
    orig_tab_rect: (f64, f64, f64, f64),
    started: bool,
    hovered_tab: Option<gtk::Widget>,
}

#[derive(Clone)]
enum ActiveRootDrag {
    Dash(ActiveDashDrag),
    Tab(ActiveTabDrag),
}

thread_local! {
    static APP_CTX: RefCell<Option<(Rc<RefCell<Config>>, Rc<Cell<u32>>)>> = const { RefCell::new(None) };
    static ROOT_UIS: RefCell<Vec<RootUi>> = const { RefCell::new(Vec::new()) };
    static SPLIT_CHIP_MAP: RefCell<Vec<(gtk::Widget, gtk::Overlay)>> = const { RefCell::new(Vec::new()) };
    static TABBAR_PEEK_GEN: Cell<u64> = const { Cell::new(0) };
    static TABBAR_HOVERED: Cell<bool> = const { Cell::new(false) };
    static CLOSED_TABS_MEM: RefCell<Vec<(Option<String>, Option<String>, Option<String>)>> = const { RefCell::new(Vec::new()) };
}

/// Records a closed tab's `(cwd, resume_cmd, custom_title)` in memory until window restart.
pub fn record_closed_tab(page: &gtk::Widget, custom_title: Option<String>) {
    let (cwd, cmd) = if let Some(term) = find_terminal_in_widget(page) {
        if let Some(pty) = term.pty() {
            let fd = pty.fd().as_raw_fd();
            let shell = unsafe { libc::tcgetsid(fd) };
            let fg = unsafe { libc::tcgetpgrp(fd) };
            let cwd = crate::platform::process_cwd(fg).or_else(|| crate::platform::process_cwd(shell));
            let cmd = if fg > 0 && fg != shell {
                crate::platform::process_command(fg)
                    .and_then(|args| crate::platform::build_resume_command(fg, &args, &[]))
            } else {
                None
            };
            (cwd, cmd)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    CLOSED_TABS_MEM.with(|s| s.borrow_mut().push((cwd, cmd, custom_title)));
}

/// Pops the most recently closed tab snapshot from memory for `Ctrl+Shift+Z` undo.
pub fn pop_closed_tab() -> Option<(Option<String>, Option<String>, Option<String>)> {
    CLOSED_TABS_MEM.with(|s| s.borrow_mut().pop())
}

/// Peeks the autohide tab bar for 1.15s on tab-switching hotkeys or undo.
pub fn peek_tab_bar(notebook: &gtk::Notebook) {
    if notebook.n_pages() <= 1 {
        notebook.set_show_tabs(false);
        return;
    }
    let gen = TABBAR_PEEK_GEN.with(|g| {
        let next = g.get().wrapping_add(1);
        g.set(next);
        next
    });
    notebook.set_show_tabs(true);
    let nb = notebook.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(1150), move || {
        let still_latest = TABBAR_PEEK_GEN.with(|g| g.get() == gen);
        let hovered = TABBAR_HOVERED.with(|h| h.get());
        if still_latest && !hovered {
            nb.set_show_tabs(false);
        }
    });
}

pub fn register_app_context(config: &Rc<RefCell<Config>>, counter: &Rc<Cell<u32>>) {
    APP_CTX.with(|ctx| {
        *ctx.borrow_mut() = Some((Rc::clone(config), Rc::clone(counter)));
    });
}

fn with_app_context<F: FnOnce(&Rc<RefCell<Config>>, &Rc<Cell<u32>>)>(f: F) {
    APP_CTX.with(|ctx| {
        if let Some((config, counter)) = ctx.borrow().as_ref() {
            f(config, counter);
        }
    });
}

/// Parametric cubic-bezier evaluator (`x1, y1, x2, y2`) using Newton-Raphson.
/// Default Apple spring-out curve: `cubic_bezier(t, 0.22, 1.0, 0.36, 1.0)`.
fn cubic_bezier(t: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let sample_x = |u: f64| ((1.0 - 3.0 * x2 + 3.0 * x1) * u + (3.0 * x2 - 6.0 * x1)) * u * u + 3.0 * x1 * u;
    let sample_y = |u: f64| ((1.0 - 3.0 * y2 + 3.0 * y1) * u + (3.0 * y2 - 6.0 * y1)) * u * u + 3.0 * y1 * u;
    let sample_dx = |u: f64| (3.0 * (1.0 - 3.0 * x2 + 3.0 * x1) * u + 2.0 * (3.0 * x2 - 6.0 * x1)) * u + 3.0 * x1;

    let mut u = t;
    for _ in 0..6 {
        let err = sample_x(u) - t;
        if err.abs() < 1e-5 {
            break;
        }
        let dx = sample_dx(u);
        if dx.abs() < 1e-6 {
            break;
        }
        u = (u - err / dx).clamp(0.0, 1.0);
    }
    sample_y(u)
}

fn apple_ease(t: f64) -> f64 {
    cubic_bezier(t, 0.22, 1.0, 0.36, 1.0)
}

/// Smoothly animates a `gtk::Paned` divider from `from` to `to` using an Apple cubic-bezier curve.
fn animate_paned_position(
    paned: &gtk::Paned,
    from: i32,
    to: i32,
    duration_ms: f64,
    on_done: impl Fn() + 'static,
) {
    let paned = paned.clone();
    let start = std::time::Instant::now();
    paned.set_position(from);

    glib::timeout_add_local(std::time::Duration::from_millis(8), move || {
        if paned.root().is_none() {
            return glib::ControlFlow::Break;
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        let t = (elapsed / duration_ms).clamp(0.0, 1.0);
        let ease = apple_ease(t);
        let cur = (from as f64 + (to - from) as f64 * ease).round() as i32;
        paned.set_position(cur);
        if t >= 1.0 {
            on_done();
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// Animates a newly created split from the edge into a balanced 50/50 split.
fn animate_new_split_open(paned: &gtk::Paned, new_first: bool) {
    let paned = paned.clone();
    paned.set_shrink_start_child(true);
    paned.set_shrink_end_child(true);

    glib::idle_add_local_once(move || {
        let extent = if paned.orientation() == gtk::Orientation::Horizontal {
            paned.width()
        } else {
            paned.height()
        };
        if extent <= 40 {
            return;
        }
        let from = if new_first { 1 } else { extent - 1 };
        let to = extent / 2;
        animate_paned_position(&paned, from, to, 210.0, || {});
    });
}

/// Default Apple-styled dark theme matched to `#101215`.
pub fn default_apple_theme() -> Theme {
    Theme {
        background: rgba(APPLE_BG_HEX),
        foreground: rgba("#E6E8EC"),
        cursor: rgba("#E6E8EC"),
        palette: [
            rgba("#2C3038"), // black
            rgba("#FF6961"), // red
            rgba("#32D74B"), // green
            rgba("#FFD60A"), // yellow
            rgba("#64D2FF"), // blue
            rgba("#BF5AF2"), // magenta
            rgba("#5AC8FA"), // cyan
            rgba("#D1D5DB"), // white
            rgba("#545B66"), // bright black
            rgba("#FF8982"), // bright red
            rgba("#5DE372"), // bright green
            rgba("#FFE14D"), // bright yellow
            rgba("#8EE0FF"), // bright blue
            rgba("#D48CF8"), // bright magenta
            rgba("#8CE0FF"), // bright cyan
            rgba("#FFFFFF"), // bright white
        ],
        ssh_tab_bg: Some(rgba("#1F2A36")),
        split_resizer_hover_bg: Some(rgba("#0A84FF")),
        tab_active_bg: Some(rgba("#1C1F24")),
        tab_active_fg: Some(rgba("#F0F2F5")),
        tab_inactive_bg: Some(rgba(APPLE_BG_HEX)),
        tab_inactive_fg: Some(rgba("#7D8590")),
    }
}

fn collect_panes(widget: &gtk::Widget, out: &mut Vec<gtk::Overlay>) {
    if widget.has_css_class("terminal-pane") {
        if let Ok(ov) = widget.clone().downcast::<gtk::Overlay>() {
            out.push(ov);
            return;
        }
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        collect_panes(&node, out);
        child = node.next_sibling();
    }
}

fn set_dashes_visible(widget: &gtk::Widget, visible: bool) {
    if widget.has_css_class("pane-position-dash") {
        widget.set_visible(visible);
        return;
    }
    let mut child = widget.first_child();
    while let Some(node) = child {
        set_dashes_visible(&node, visible);
        child = node.next_sibling();
    }
}

fn find_dash_in_pane(pane: &gtk::Overlay) -> Option<gtk::Widget> {
    let mut child = pane.first_child();
    while let Some(node) = child {
        if node.has_css_class("pane-position-dash") {
            return Some(node);
        }
        child = node.next_sibling();
    }
    None
}

fn short_pane_title(pane: &gtk::Overlay, idx: usize) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    if let Some(term) = find_terminal_in_widget(pane.upcast_ref()) {
        let dir_short = terminal_cwd(&term)
            .map(|cwd| {
                if !home.is_empty() && cwd == home {
                    "~".to_string()
                } else {
                    cwd.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("~")
                        .to_string()
                }
            })
            .unwrap_or_else(|| "~".to_string());

        if let Some(pty) = term.pty() {
            let fg_pid = unsafe { libc::tcgetpgrp(pty.fd().as_raw_fd()) };
            if fg_pid > 0 {
                if let Some(args) = crate::platform::process_command(fg_pid) {
                    if let Some(bin_raw) = args.first() {
                        let bin = crate::platform::normalize_ps_comm(bin_raw);
                        if !matches!(bin, "zsh" | "bash" | "sh" | "fish" | "login") && !bin.is_empty() {
                            return match bin {
                                "agy" | "antigravity" => format!("Antigravity · {dir_short}"),
                                "claude" => format!("Claude · {dir_short}"),
                                "ssh" => args
                                    .iter()
                                    .skip(1)
                                    .find(|a| !a.starts_with('-'))
                                    .map(|h| format!("ssh {h}"))
                                    .unwrap_or_else(|| "ssh".to_string()),
                                "nvim" | "vim" => args
                                    .iter()
                                    .skip(1)
                                    .find(|a| !a.starts_with('-'))
                                    .and_then(|f| f.rsplit('/').next())
                                    .map(|f| format!("{bin} {f}"))
                                    .unwrap_or_else(|| format!("{bin} · {dir_short}")),
                                "cargo" => args
                                    .get(1)
                                    .map(|sub| format!("cargo {sub} · {dir_short}"))
                                    .unwrap_or_else(|| format!("cargo · {dir_short}")),
                                other => format!("{other} · {dir_short}"),
                            };
                        }
                    }
                }
            }
        }
        return dir_short;
    }
    format!("Split {}", idx + 1)
}

/// Rebuilds grouped split chips inside multi-pane tabs and updates dash visibility.
/// - Single-pane tabs render as clean individual tabs (`Terminal 1  ×`).
/// - Multi-pane tabs render as a unified Grouped Tab Capsule with each split individually
///   clickable, closeable, hover-previewable, and draggable just like an individual tab!
pub fn refresh_split_tab_indicators(notebook: &gtk::Notebook) {
    SPLIT_CHIP_MAP.with(|m| {
        m.borrow_mut().retain(|(w, _)| w.root().is_some());
    });

    let n = notebook.n_pages();
    for i in 0..n {
        let Some(page) = notebook.nth_page(Some(i)) else { continue };
        let mut panes = Vec::new();
        collect_panes(&page, &mut panes);
        let pane_count = panes.len();
        set_dashes_visible(&page, true);

        let Some(tab_widget) = notebook.tab_label(&page) else { continue };
        let Ok(tab_box) = tab_widget.downcast::<gtk::Box>() else { continue };

        // Locate original single-tab children (label + close button) and our group container
        let mut single_label: Option<gtk::Widget> = None;
        let mut single_close: Option<gtk::Widget> = None;
        let mut group_box: Option<gtk::Box> = None;

        let mut child = tab_box.first_child();
        while let Some(node) = child {
            if node.has_css_class("terminal-tab-label") {
                single_label = Some(node.clone());
            } else if node.has_css_class("tab-group-chips") {
                group_box = node.clone().downcast::<gtk::Box>().ok();
            } else if node.clone().downcast::<gtk::Button>().is_ok() {
                single_close = Some(node.clone());
            }
            child = node.next_sibling();
        }

        let is_active_page = notebook.current_page() == Some(i);
        // Dim unfocused split pane text by 15% (text-only via CSS)
        for p in &panes {
            let focused = find_terminal_in_widget(p.upcast_ref()).is_some_and(|t| t.has_focus());
            if pane_count > 1 && !focused {
                p.add_css_class("pane-unfocused");
            } else {
                p.remove_css_class("pane-unfocused");
            }
        }

        // Update window title to the focused tab's live task name
        if is_active_page {
            if let Some(root) = notebook.root().and_then(|r| r.downcast::<gtk::Window>().ok()) {
                let focus_pane = panes
                    .iter()
                    .find(|p| find_terminal_in_widget(p.upcast_ref()).is_some_and(|t| t.has_focus()))
                    .or_else(|| panes.first());
                if let Some(fp) = focus_pane {
                    let task_title = short_pane_title(fp, i as usize);
                    if !task_title.is_empty() {
                        root.set_title(Some(&task_title));
                    }
                }
            }
        }

        // Collapse to single "Group Tab" card when unfocused or >3 tiles; expand 2-3 chips when focused
        let show_chips = pane_count >= 2 && pane_count <= 3 && is_active_page;
        if !show_chips {
            // Attach middle-click to kill the entire tab / unfocused group tab (once per tab_box)
            if unsafe { tab_box.data::<bool>("tm_midclick_bound") }.is_none() {
                unsafe { tab_box.set_data("tm_midclick_bound", true); }
                let mid = gtk::GestureClick::new();
                mid.set_button(2);
                let nb_mid = notebook.clone();
                let page_mid = page.clone();
                mid.connect_pressed(move |g, _, _, _| {
                    g.set_state(gtk::EventSequenceState::Claimed);
                    record_closed_tab(&page_mid, None);
                    if let Some(idx) = nb_mid.page_num(&page_mid) {
                        nb_mid.remove_page(Some(idx));
                    }
                });
                tab_box.add_controller(mid);
            }
            tab_box.remove_css_class("tab-group-capsule");
            if let Some(l) = single_label {
                if pane_count > 1 {
                    if let Ok(lbl) = l.clone().downcast::<gtk::Label>() {
                        if lbl.text().starts_with("Terminal") || lbl.text().is_empty() {
                            lbl.set_text("Group Tab");
                        }
                    }
                }
                l.set_visible(true);
            }
            if let Some(c) = single_close {
                c.set_visible(true);
            }
            if let Some(gb) = group_box {
                gb.set_visible(false);
            }
            continue;
        }

        // Multi-pane grouped tab capsule!
        tab_box.add_css_class("tab-group-capsule");
        if let Some(l) = single_label {
            l.set_visible(false);
        }
        if let Some(c) = single_close {
            c.set_visible(false);
        }

        let gb = match group_box {
            Some(existing) => {
                while let Some(c) = existing.first_child() {
                    existing.remove(&c);
                }
                existing.set_visible(true);
                existing
            }
            None => {
                let b = gtk::Box::new(gtk::Orientation::Horizontal, 3);
                b.add_css_class("tab-group-chips");
                b.set_hexpand(true);
                tab_box.append(&b);
                b
            }
        };

        for (idx, pane) in panes.iter().enumerate() {
            let chip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            chip.add_css_class("tab-split-chip");
            chip.set_hexpand(true);

            let focused = find_terminal_in_widget(pane.upcast_ref())
                .is_some_and(|t| t.has_focus());
            if focused {
                chip.add_css_class("chip-focused");
            }

            let title = short_pane_title(pane, idx);
            let lbl = gtk::Label::new(Some(&title));
            lbl.add_css_class("tab-split-chip-label");
            lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
            lbl.set_max_width_chars(14);
            lbl.set_xalign(0.0);
            lbl.set_hexpand(true);
            chip.append(&lbl);

            let close_btn = gtk::Button::from_icon_name("window-close-symbolic");
            close_btn.add_css_class("flat");
            close_btn.add_css_class("tab-split-chip-close");
            close_btn.set_focusable(false);

            let pane_for_mid = pane.clone();
            let mid_chip = gtk::GestureClick::new();
            mid_chip.set_button(2);
            mid_chip.set_propagation_phase(gtk::PropagationPhase::Capture);
            mid_chip.connect_pressed(move |g, _, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
                record_closed_tab(pane_for_mid.upcast_ref(), None);
                if let Some(term) = find_terminal_in_widget(pane_for_mid.upcast_ref()) {
                    term.feed_child(b"\x04");
                }
            });
            chip.add_controller(mid_chip);

            let pane_for_close = pane.clone();
            let nb_for_close = notebook.clone();
            close_btn.connect_clicked(move |_| {
                if let Some(win) = find_root_window(pane_for_close.upcast_ref()) {
                    close_scrolled_widget(&win, &nb_for_close, &pane_for_close);
                    sync_dynamic_tab_bar(&nb_for_close);
                }
            });
            chip.append(&close_btn);

            // Clicking the chip switches to this tab & focuses this exact split pane
            let click = gtk::GestureClick::new();
            click.set_button(1);
            let nb_c = notebook.clone();
            let page_c = page.clone();
            let pane_c = pane.clone();
            click.connect_released(move |_, _, _, _| {
                if let Some(pnum) = nb_c.page_num(&page_c) {
                    nb_c.set_current_page(Some(pnum));
                }
                if let Some(term) = find_terminal_in_widget(pane_c.upcast_ref()) {
                    term.grab_focus();
                }
                refresh_split_tab_indicators(&nb_c);
            });
            chip.add_controller(click);

            // Register chip -> pane for root-level drag & hover previews
            let chip_w = chip.clone().upcast::<gtk::Widget>();
            SPLIT_CHIP_MAP.with(|m| {
                m.borrow_mut().push((chip_w, pane.clone()));
            });

            gb.append(&chip);
        }
    }
}

/// Keeps the bottom tab bar hidden when only 1 tab exists, and visible for 2+ tabs.
pub fn sync_dynamic_tab_bar(notebook: &gtk::Notebook) {
    notebook.set_show_tabs(notebook.n_pages() > 1);
    refresh_split_tab_indicators(notebook);
}

pub fn attach_dynamic_tab_bar(notebook: &gtk::Notebook) {
    notebook.set_scrollable(true);
    notebook.set_show_border(false);
    sync_dynamic_tab_bar(notebook);

    notebook.connect_page_added(|nb, _, _| {
        sync_dynamic_tab_bar(nb);
    });
    notebook.connect_page_removed(|nb, _, _| {
        sync_dynamic_tab_bar(nb);
        crate::platform::reclaim_heap_memory();
    });
}

/// Wraps `notebook` in a root `gtk::Overlay` that hosts:
/// - The 60fps Apple-style 50% vertical/horizontal tile preview
/// - The floating animated ghost dash pill (cubic-bezier eased)
/// - The floating live terminal hover preview card above bottom tabs
pub fn wrap_notebook_with_unsplit_bar(notebook: &gtk::Notebook) -> gtk::Overlay {
    let root_overlay = gtk::Overlay::new();
    root_overlay.set_hexpand(true);
    root_overlay.set_vexpand(true);
    root_overlay.set_child(Some(notebook));

    let tile_preview = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tile_preview.add_css_class("pane-tile-preview");
    tile_preview.set_can_target(false);
    tile_preview.set_visible(false);
    root_overlay.add_overlay(&tile_preview);

    let hover_card = gtk::Box::new(gtk::Orientation::Vertical, 4);
    hover_card.add_css_class("tab-hover-preview");
    hover_card.set_can_target(false);
    hover_card.set_visible(false);
    root_overlay.add_overlay(&hover_card);

    let ctx_menu: Rc<RefCell<Option<CachedContextMenu>>> = Rc::new(RefCell::new(None));

    let ghost_dash = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    ghost_dash.add_css_class("pane-ghost-dash");
    ghost_dash.set_can_target(false);
    ghost_dash.set_visible(false);
    root_overlay.add_overlay(&ghost_dash);

    let tile_rect = Rc::new(Cell::new(None::<gdk::Rectangle>));
    let ghost_pos = Rc::new(Cell::new(None::<(f64, f64, f64, f64)>));
    let anim_gen = Rc::new(Cell::new(0u64));
    let hover_rect = Rc::new(Cell::new(None::<gdk::Rectangle>));
    let hover_gen = Rc::new(Cell::new(0u64));

    let tile_w = tile_preview.clone().upcast::<gtk::Widget>();
    let ghost_w = ghost_dash.clone().upcast::<gtk::Widget>();
    let hover_w = hover_card.clone().upcast::<gtk::Widget>();
    let tile_rect_cb = Rc::clone(&tile_rect);
    let ghost_pos_cb = Rc::clone(&ghost_pos);
    let hover_rect_cb = Rc::clone(&hover_rect);
    let ctx_menu_cb = Rc::clone(&ctx_menu);

    root_overlay.connect_get_child_position(move |_, child| {
        if child == &tile_w {
            return tile_rect_cb.get();
        }
        if child == &hover_w {
            return hover_rect_cb.get();
        }
        if let Some(m) = ctx_menu_cb.borrow().as_ref() {
            if child == m.card.upcast_ref::<gtk::Widget>() {
                return m.rect.get();
            }
        }
        if child == &ghost_w {
            let (x, y, w, h) = ghost_pos_cb.get()?;
            return Some(gdk::Rectangle::new(
                x.round() as i32,
                y.round() as i32,
                w.round().max(1.0) as i32,
                h.round().max(1.0) as i32,
            ));
        }
        None
    });

    let ui = RootUi {
        overlay: root_overlay.clone(),
        notebook: notebook.clone(),
        tile_preview,
        tile_rect,
        ghost_dash,
        ghost_pos,
        anim_gen,
        hover_card,
        hover_rect,
        hover_gen,
        ctx_menu,
    };

    attach_root_dash_drag_controller(&ui);
    attach_tab_hover_preview_controller(&ui);
    attach_ctx_menu_dismiss_controller(&ui);

    // Autohide tab bar: show only when hovering over the bottom 32px of the terminal
    let hover_motion = gtk::EventControllerMotion::new();
    let nb_hover = notebook.clone();
    let ov_hover = root_overlay.clone();
    hover_motion.connect_motion(move |_, _x, y| {
        let h = ov_hover.height() as f64;
        if h <= 0.0 || nb_hover.n_pages() <= 1 {
            TABBAR_HOVERED.with(|b| b.set(false));
            nb_hover.set_show_tabs(false);
            return;
        }
        let in_bottom = y >= h - 32.0;
        let prev = TABBAR_HOVERED.with(|b| b.replace(in_bottom));
        if in_bottom && !prev {
            nb_hover.set_show_tabs(true);
        } else if !in_bottom && prev {
            nb_hover.set_show_tabs(false);
        }
    });
    let nb_leave = notebook.clone();
    hover_motion.connect_leave(move |_| {
        TABBAR_HOVERED.with(|b| b.set(false));
        nb_leave.set_show_tabs(false);
    });
    root_overlay.add_controller(hover_motion);

    ROOT_UIS.with(|slot| {
        slot.borrow_mut().push(ui);
    });

    root_overlay
}

fn hide_context_menu(ui: &RootUi) {
    if let Some(m) = ui.ctx_menu.borrow().as_ref() {
        if m.card.is_visible() {
            m.card.set_visible(false);
            m.rect.set(None);
        }
    }
}

fn attach_ctx_menu_dismiss_controller(ui: &RootUi) {
    let click = gtk::GestureClick::new();
    click.set_button(0);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let ui_c = ui.clone();
    click.connect_pressed(move |_, _, x, y| {
        let rect = {
            let borrow = ui_c.ctx_menu.borrow();
            let Some(m) = borrow.as_ref() else { return };
            if !m.card.is_visible() {
                return;
            }
            m.rect.get()
        };
        if let Some(r) = rect {
            let inside = x >= r.x() as f64
                && x <= (r.x() + r.width()) as f64
                && y >= r.y() as f64
                && y <= (r.y() + r.height()) as f64;
            if !inside {
                hide_context_menu(&ui_c);
            }
        } else {
            hide_context_menu(&ui_c);
        }
    });
    ui.overlay.add_controller(click);

    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let ui_k = ui.clone();
    key.connect_key_pressed(move |_, k, _, _| {
        let visible = ui_k
            .ctx_menu
            .borrow()
            .as_ref()
            .is_some_and(|m| m.card.is_visible());
        if k == gdk::Key::Escape && visible {
            hide_context_menu(&ui_k);
            return gtk::glib::Propagation::Stop;
        }
        gtk::glib::Propagation::Proceed
    });
    ui.overlay.add_controller(key);
}

fn make_cached_item<F: Fn() + 'static>(
    card: &gtk::Box,
    icon_name: &str,
    label: &str,
    danger: bool,
    on_click: F,
) -> (gtk::Button, gtk::Image, gtk::Label) {
    let btn = gtk::Button::new();
    btn.add_css_class("apple-menu-item");
    if danger {
        btn.add_css_class("apple-menu-danger");
    }
    btn.set_focusable(false);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let ic = gtk::Image::from_icon_name(icon_name);
    ic.set_pixel_size(14);
    ic.add_css_class("apple-menu-icon");
    row.append(&ic);

    let lbl = gtk::Label::new(Some(label));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    row.append(&lbl);
    btn.set_child(Some(&row));

    let card_c = card.clone();
    btn.connect_clicked(move |_| {
        card_c.set_visible(false);
        on_click();
    });
    card.append(&btn);
    (btn, ic, lbl)
}

fn make_cached_sep(card: &gtk::Box) -> gtk::Box {
    let sep = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    sep.add_css_class("apple-menu-sep");
    card.append(&sep);
    sep
}

/// Pre-builds the entire right-click menu ONCE at window creation inside `root_overlay`
/// (no native NSPopover/NSWindow allocation on macOS -> <1ms instant popup!).
fn build_cached_context_menu(root_overlay: &gtk::Overlay) -> CachedContextMenu {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 1);
    card.add_css_class("instant-apple-menu");
    card.set_size_request(216, -1);
    card.set_visible(false);
    root_overlay.add_overlay(&card);

    let rect = Rc::new(Cell::new(None::<gdk::Rectangle>));
    let target: Rc<RefCell<Option<(gtk::Overlay, Terminal)>>> = Rc::new(RefCell::new(None));

    let t = Rc::clone(&target);
    let (copy_btn, _, _) = make_cached_item(&card, "edit-copy-symbolic", "Copy", false, move || {
        if let Some((_, term)) = t.borrow().as_ref() {
            term.copy_clipboard_format(Format::Text);
        }
    });

    let t = Rc::clone(&target);
    let (paste_btn, _, _) = make_cached_item(&card, "edit-paste-symbolic", "Paste", false, move || {
        if let Some((_, term)) = t.borrow().as_ref() {
            term.paste_clipboard();
        }
    });

    make_cached_sep(&card);

    let t = Rc::clone(&target);
    make_cached_item(&card, "pan-end-symbolic", "Split Right", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            split_pane_direction(ov, gtk::Orientation::Horizontal, false);
        }
    });
    let t = Rc::clone(&target);
    make_cached_item(&card, "pan-start-symbolic", "Split Left", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            split_pane_direction(ov, gtk::Orientation::Horizontal, true);
        }
    });
    let t = Rc::clone(&target);
    make_cached_item(&card, "pan-down-symbolic", "Split Down", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            split_pane_direction(ov, gtk::Orientation::Vertical, false);
        }
    });
    let t = Rc::clone(&target);
    make_cached_item(&card, "pan-up-symbolic", "Split Up", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            split_pane_direction(ov, gtk::Orientation::Vertical, true);
        }
    });

    let split_sep = make_cached_sep(&card);

    let t = Rc::clone(&target);
    let (detach_btn, _, _) =
        make_cached_item(&card, "window-new-symbolic", "Detach to Tab", false, move || {
            if let Some((ov, _)) = t.borrow().as_ref() {
                if let Some(nb) = find_parent_notebook(ov.upcast_ref()) {
                    unsplit_pane_to_new_tab(&nb, ov);
                }
            }
        });

    let t = Rc::clone(&target);
    let (close_split_btn, _, _) =
        make_cached_item(&card, "window-close-symbolic", "Close Split", true, move || {
            if let Some((ov, _)) = t.borrow().as_ref() {
                if let (Some(win), Some(nb)) = (
                    find_root_window(ov.upcast_ref()),
                    find_parent_notebook(ov.upcast_ref()),
                ) {
                    close_scrolled_widget(&win, &nb, ov);
                    sync_dynamic_tab_bar(&nb);
                }
            }
        });

    make_cached_sep(&card);

    let t = Rc::clone(&target);
    make_cached_item(&card, "view-refresh-symbolic", "Clear & Reset", false, move || {
        if let Some((_, term)) = t.borrow().as_ref() {
            term.reset(true, true);
        }
    });

    let t = Rc::clone(&target);
    let (_, ro_icon, ro_label) = make_cached_item(
        &card,
        "changes-prevent-symbolic",
        "Lock Input (Read-Only)",
        false,
        move || {
            if let Some((ov, term)) = t.borrow().as_ref() {
                let next_enabled = !term.is_input_enabled();
                term.set_input_enabled(next_enabled);
                set_readonly_badge(ov, !next_enabled);
            }
        },
    );

    let t = Rc::clone(&target);
    make_cached_item(
        &card,
        "dialog-information-symbolic",
        "Pane Info…",
        false,
        move || {
            if let Some((ov, term)) = t.borrow().as_ref() {
                show_pane_info_popover(ov, term);
            }
        },
    );

    make_cached_sep(&card);

    let t = Rc::clone(&target);
    make_cached_item(&card, "view-grid-symbolic", "Sessions…", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            if let (Some(win), Some(nb)) = (
                find_root_window(ov.upcast_ref()),
                find_parent_notebook(ov.upcast_ref()),
            ) {
                if let Ok(app_win) = win.downcast::<gtk::ApplicationWindow>() {
                    with_app_context(|cfg, counter| {
                        crate::session::show_session_manager_dialog(&app_win, &nb, cfg, counter);
                    });
                }
            }
        }
    });

    let t = Rc::clone(&target);
    make_cached_item(&card, "network-server-symbolic", "SSH Servers…", false, move || {
        if let Some((ov, term)) = t.borrow().as_ref() {
            if let Some(win) = find_root_window(ov.upcast_ref()) {
                if let Ok(app_win) = win.downcast::<gtk::ApplicationWindow>() {
                    crate::show_ssh_manager_dialog(&app_win, Some(term.clone()));
                }
            }
        }
    });

    let t = Rc::clone(&target);
    make_cached_item(&card, "dialog-password-symbolic", "Passwords…", false, move || {
        if let Some((ov, term)) = t.borrow().as_ref() {
            if let Some(win) = find_root_window(ov.upcast_ref()) {
                if let Ok(app_win) = win.downcast::<gtk::ApplicationWindow>() {
                    with_app_context(|cfg, _| {
                        let secret = cfg.borrow().secret.clone();
                        crate::show_password_manager_dialog(&app_win, secret, Some(term.clone()));
                    });
                }
            }
        }
    });

    make_cached_sep(&card);

    let t = Rc::clone(&target);
    make_cached_item(&card, "list-add-symbolic", "New Tab", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            if let Some(nb) = find_parent_notebook(ov.upcast_ref()) {
                with_app_context(|cfg, counter| {
                    create_tab(&nb, cfg, counter);
                });
            }
        }
    });

    let t = Rc::clone(&target);
    make_cached_item(&card, "open-menu-symbolic", "Rename Tab…", false, move || {
        if let Some((ov, _)) = t.borrow().as_ref() {
            if let (Some(win), Some(nb)) = (
                find_root_window(ov.upcast_ref()),
                find_parent_notebook(ov.upcast_ref()),
            ) {
                if let Ok(app_win) = win.downcast::<gtk::ApplicationWindow>() {
                    rename_current_tab(&app_win, &nb);
                }
            }
        }
    });

    let t = Rc::clone(&target);
    let (close_tab_btn, _, _) =
        make_cached_item(&card, "window-close-symbolic", "Close Tab", true, move || {
            if let Some((ov, _)) = t.borrow().as_ref() {
                if let Some(nb) = find_parent_notebook(ov.upcast_ref()) {
                    with_app_context(|cfg, counter| close_current_tab(&nb, cfg, counter));
                }
            }
        });

    CachedContextMenu {
        card,
        rect,
        target,
        copy_btn,
        paste_btn,
        split_sep,
        detach_btn,
        close_split_btn,
        ro_icon,
        ro_label,
        close_tab_btn,
    }
}

fn show_instant_context_menu(overlay: &gtk::Overlay, terminal: &Terminal, x: f64, y: f64) {
    let target_root = overlay.root();
    ROOT_UIS.with(|slot| {
        let list = slot.borrow();
        let Some(ui) = list.iter().find(|u| u.overlay.root() == target_root) else {
            return;
        };
        hide_hover_preview(ui);

        let Some(pt) = terminal.compute_point(&ui.overlay, &graphene::Point::new(x as f32, y as f32))
        else {
            return;
        };

        // Lazy-build the cached context menu on first right-click (0 widgets allocated on startup)
        {
            let mut slot = ui.ctx_menu.borrow_mut();
            if slot.is_none() {
                *slot = Some(build_cached_context_menu(&ui.overlay));
            }
        }
        let ctx_borrow = ui.ctx_menu.borrow();
        let Some(m) = ctx_borrow.as_ref() else { return };
        *m.target.borrow_mut() = Some((overlay.clone(), terminal.clone()));

        let has_sel = terminal.has_selection();
        let is_locked = !terminal.is_input_enabled();
        let in_split = overlay
            .parent()
            .is_some_and(|p| p.downcast::<gtk::Paned>().is_ok());
        let n_tabs = ui.notebook.n_pages();

        m.copy_btn.set_visible(has_sel);
        m.paste_btn.set_sensitive(!is_locked);
        m.split_sep.set_visible(in_split);
        m.detach_btn.set_visible(in_split);
        m.close_split_btn.set_visible(in_split);
        m.close_tab_btn.set_visible(n_tabs > 1);

        if is_locked {
            m.ro_icon.set_icon_name(Some("changes-allow-symbolic"));
            m.ro_label.set_text("Unlock Input");
        } else {
            m.ro_icon.set_icon_name(Some("changes-prevent-symbolic"));
            m.ro_label.set_text("Lock Input (Read-Only)");
        }

        // Show BEFORE measuring so GTK4 computes true natural height for all visible rows
        m.card.set_visible(true);
        let (min_w, nat_w, _, _) = m.card.measure(gtk::Orientation::Horizontal, -1);
        let mw = min_w.max(nat_w).max(216);
        let (min_h, nat_h, _, _) = m.card.measure(gtk::Orientation::Vertical, mw);
        let mh = min_h.max(nat_h).max(40);
        let win_w = ui.overlay.width().max(mw + 16);
        let win_h = ui.overlay.height().max(mh + 16);

        let mx = (pt.x() as i32).clamp(8, (win_w - mw - 8).max(8));
        let my = (pt.y() as i32).clamp(8, (win_h - mh - 8).max(8));

        m.rect.set(Some(gdk::Rectangle::new(mx, my, mw, mh)));
        ui.overlay.queue_allocate();
    });
}

fn hide_hover_preview(ui: &RootUi) {
    ui.hover_gen.set(ui.hover_gen.get().wrapping_add(1));
    if ui.hover_card.is_visible() {
        ui.hover_card.set_visible(false);
        ui.hover_rect.set(None);
        // Immediately drop live WidgetPaintable / Picture snapshot to release surface memory
        while let Some(c) = ui.hover_card.first_child() {
            ui.hover_card.remove(&c);
        }
    }
}

fn show_terminal_hover_preview(
    ui: &RootUi,
    pane: &gtk::Overlay,
    anchor_rect: (f64, f64, f64, f64),
    title: &str,
) {
    while let Some(c) = ui.hover_card.first_child() {
        ui.hover_card.remove(&c);
    }

    let hdr = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    hdr.add_css_class("tab-hover-header");
    let title_lbl = gtk::Label::new(Some(title));
    title_lbl.add_css_class("tab-hover-title");
    title_lbl.set_xalign(0.0);
    title_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_lbl.set_hexpand(true);
    hdr.append(&title_lbl);

    if let Some(term) = find_terminal_in_widget(pane.upcast_ref()) {
        if let Some(cwd) = terminal_cwd(&term) {
            let short = cwd
                .strip_prefix(&std::env::var("HOME").unwrap_or_default())
                .map(|rest| format!("~{rest}"))
                .unwrap_or(cwd);
            let cwd_lbl = gtk::Label::new(Some(&short));
            cwd_lbl.add_css_class("tab-hover-cwd");
            cwd_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Start);
            cwd_lbl.set_max_width_chars(20);
            hdr.append(&cwd_lbl);
        }

        ui.hover_card.append(&hdr);

        // Live GPU snapshot if mapped; sleek miniature session card for unmapped background tabs
        if pane.is_mapped() && term.width() > 20 && term.height() > 20 {
            let paintable = gtk::WidgetPaintable::new(Some(&term));
            let pic = gtk::Picture::for_paintable(&paintable);
            pic.add_css_class("tab-hover-picture");
            pic.set_size_request(236, 132);
            pic.set_can_shrink(true);
            ui.hover_card.append(&pic);
        } else {
            let tty = terminal_tty_name(&term).unwrap_or_else(|| "tty".to_string());
            let dir = terminal_cwd(&term)
                .map(|c| {
                    c.strip_prefix(&std::env::var("HOME").unwrap_or_default())
                        .map(|r| format!("~{r}"))
                        .unwrap_or(c)
                })
                .unwrap_or_else(|| "~".to_string());
            let proc_line = term
                .pty()
                .map(|p| unsafe { libc::tcgetpgrp(p.fd().as_raw_fd()) })
                .filter(|&pid| pid > 0)
                .and_then(crate::platform::process_command)
                .map(|args| args.join(" "))
                .unwrap_or_else(|| "zsh (idle)".to_string());
            let grid = format!("{}×{}", term.column_count(), term.row_count());
            let snippet = format!("{dir}\n$ {proc_line}\n\n[{tty}  •  {grid}]");
            let screen = gtk::Label::new(Some(&snippet));
            screen.add_css_class("tab-hover-screen");
            screen.set_xalign(0.0);
            screen.set_yalign(0.0);
            screen.set_wrap(true);
            screen.set_size_request(236, 128);
            screen.set_ellipsize(gtk::pango::EllipsizeMode::End);
            ui.hover_card.append(&screen);
        }
    } else {
        ui.hover_card.append(&hdr);
    }

    let card_w = 252.0;
    let card_h = 166.0;
    let win_w = ui.overlay.width() as f64;
    let cx = anchor_rect.0 + anchor_rect.2 / 2.0 - card_w / 2.0;
    let x = cx.clamp(10.0, (win_w - card_w - 10.0).max(10.0));
    let y = (anchor_rect.1 - card_h - 10.0).max(10.0);

    ui.hover_rect.set(Some(gdk::Rectangle::new(
        x.round() as i32,
        y.round() as i32,
        card_w as i32,
        card_h as i32,
    )));
    ui.hover_card.set_visible(true);
    ui.overlay.queue_allocate();
}

fn hit_test_split_chip_at(ui: &RootUi, rx: f64, ry: f64) -> Option<(gtk::Widget, gtk::Overlay, (f64, f64, f64, f64))> {
    if !ui.notebook.shows_tabs() {
        return None;
    }
    SPLIT_CHIP_MAP.with(|m| {
        for (chip_w, pane) in m.borrow().iter() {
            if !chip_w.is_mapped() || chip_w.root() != ui.overlay.root() {
                continue;
            }
            if let Some((cx, cy, cw, ch)) = widget_bounds_in_root(chip_w, &ui.overlay) {
                if rx >= cx && rx <= cx + cw && ry >= cy - 4.0 && ry <= cy + ch + 4.0 {
                    // Don't hijack clicks on chip close button (rightmost 18px)
                    if rx > cx + cw - 18.0 {
                        return None;
                    }
                    return Some((chip_w.clone(), pane.clone(), (cx, cy, cw, ch)));
                }
            }
        }
        None
    })
}

fn update_dash_proximity_opacity(ui: &RootUi, mouse: Option<(f64, f64)>) {
    let Some(cur_page) = ui.notebook.current_page() else { return };
    let Some(page) = ui.notebook.nth_page(Some(cur_page)) else { return };
    let mut panes = Vec::new();
    collect_panes(&page, &mut panes);

    let radius = 96.0_f64;
    for pane in panes {
        let Some(dash) = find_dash_in_pane(&pane) else { continue };
        if !dash.is_visible() {
            continue;
        }
        let opacity = if let Some((mx, my)) = mouse {
            if let Some((dx, dy, dw, dh)) = widget_bounds_in_root(&dash, &ui.overlay) {
                let cx = dx + dw * 0.5;
                let cy = dy + dh * 0.5;
                let dist = (mx - cx).hypot(my - cy);
                if dist < radius {
                    let p = (1.0 - dist / radius).clamp(0.0, 1.0);
                    // Smooth quadratic approach curve: 0% at 96px -> 55% right on the dash
                    p * p * 0.55
                } else {
                    0.0
                }
            } else {
                0.0
            }
        } else {
            0.0
        };
        dash.set_opacity(opacity);
    }
}

fn attach_tab_hover_preview_controller(ui: &RootUi) {
    let motion = gtk::EventControllerMotion::new();
    let last_target: Rc<RefCell<Option<gtk::Overlay>>> = Rc::new(RefCell::new(None));

    let ui_m = ui.clone();
    let last_m = Rc::clone(&last_target);
    motion.connect_motion(move |_, x, y| {
        // Update 96px proximity fade on all visible top-center dashes
        if !ui_m.ghost_dash.is_visible() {
            update_dash_proximity_opacity(&ui_m, Some((x, y)));
        }

        // Don't show hover preview while actively dragging
        if ui_m.ghost_dash.is_visible() || !ui_m.notebook.shows_tabs() {
            *last_m.borrow_mut() = None;
            hide_hover_preview(&ui_m);
            return;
        }

        if !hit_test_bottom_bar(&ui_m, x, y) {
            if last_m.borrow().is_some() {
                *last_m.borrow_mut() = None;
                hide_hover_preview(&ui_m);
            }
            return;
        }

        // First check individual split chip inside a grouped tab
        let candidate: Option<(gtk::Overlay, (f64, f64, f64, f64), String)> =
            if let Some((_, pane, rect)) = hit_test_split_chip_at(&ui_m, x, y) {
                let title = short_pane_title(&pane, 0);
                Some((pane, rect, title))
            } else if let Some((idx, page, _, rect)) = hit_test_tab_widget_at(&ui_m, x, y) {
                let mut panes = Vec::new();
                collect_panes(&page, &mut panes);
                panes.into_iter().next().map(|pane| {
                    let title = format!("Tab {}", idx + 1);
                    (pane, rect, title)
                })
            } else {
                None
            };

        let Some((pane, rect, title)) = candidate else {
            if last_m.borrow().is_some() {
                *last_m.borrow_mut() = None;
                hide_hover_preview(&ui_m);
            }
            return;
        };

        if last_m.borrow().as_ref() == Some(&pane) && ui_m.hover_card.is_visible() {
            return;
        }
        *last_m.borrow_mut() = Some(pane.clone());

        let hover_id = ui_m.hover_gen.get().wrapping_add(1);
        ui_m.hover_gen.set(hover_id);

        let ui_t = ui_m.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(190), move || {
            if ui_t.hover_gen.get() != hover_id || ui_t.ghost_dash.is_visible() {
                return;
            }
            show_terminal_hover_preview(&ui_t, &pane, rect, &title);
        });
    });

    let ui_l = ui.clone();
    let last_l = Rc::clone(&last_target);
    motion.connect_leave(move |_| {
        *last_l.borrow_mut() = None;
        hide_hover_preview(&ui_l);
        update_dash_proximity_opacity(&ui_l, None);
    });

    ui.overlay.add_controller(motion);
}

fn hit_test_dash_at(
    ui: &RootUi,
    rx: f64,
    ry: f64,
) -> Option<(gtk::Overlay, gtk::Widget, (f64, f64, f64, f64))> {
    let cur_page = ui.notebook.current_page()?;
    let page = ui.notebook.nth_page(Some(cur_page))?;
    let mut panes = Vec::new();
    collect_panes(&page, &mut panes);

    for pane in panes {
        if !pane.is_visible() {
            continue;
        }
        if let Some(dash) = find_dash_in_pane(&pane) {
            if !dash.is_visible() {
                continue;
            }
            if let Some((dx, dy, dw, dh)) = widget_bounds_in_root(&dash, &ui.overlay) {
                if rx >= dx - 10.0 && rx <= dx + dw + 10.0 && ry >= dy - 8.0 && ry <= dy + dh + 8.0
                {
                    return Some((pane, dash, (dx, dy, dw, dh)));
                }
            }
        }
    }
    None
}

fn hit_test_tab_widget_at(
    ui: &RootUi,
    rx: f64,
    ry: f64,
) -> Option<(u32, gtk::Widget, gtk::Widget, (f64, f64, f64, f64))> {
    if !ui.notebook.shows_tabs() {
        return None;
    }
    let n = ui.notebook.n_pages();
    for i in 0..n {
        let Some(page) = ui.notebook.nth_page(Some(i)) else { continue };
        let Some(tab_w) = ui.notebook.tab_label(&page) else { continue };
        if let Some((tx, ty, tw, th)) = widget_bounds_in_root(&tab_w, &ui.overlay) {
            if rx >= tx - 8.0 && rx <= tx + tw + 8.0 && ry >= ty - 6.0 && ry <= ty + th + 6.0 {
                if rx > tx + tw - 22.0 && !tab_w.has_css_class("tab-group-capsule") {
                    return None;
                }
                return Some((i, page, tab_w, (tx, ty, tw, th)));
            }
        }
    }
    None
}

fn pick_random_tile_direction() -> (gtk::Orientation, bool) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    match (nanos / 13) % 4 {
        0 => (gtk::Orientation::Horizontal, false),
        1 => (gtk::Orientation::Horizontal, true),
        2 => (gtk::Orientation::Vertical, false),
        _ => (gtk::Orientation::Vertical, true),
    }
}

/// Owns dash dragging, split-chip dragging (from grouped tabs), and tab dragging at the
/// `root_overlay` level (`Capture` phase) with cubic-bezier split collapse/expand animations!
fn attach_root_dash_drag_controller(ui: &RootUi) {
    let drag = gtk::GestureDrag::new();
    drag.set_button(1);
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);

    let active: Rc<RefCell<Option<ActiveRootDrag>>> = Rc::new(RefCell::new(None));

    let ui_b = ui.clone();
    let active_b = Rc::clone(&active);
    drag.connect_drag_begin(move |_, x, y| {
        *active_b.borrow_mut() = None;
        hide_hover_preview(&ui_b);

        // 1. Top-center pane dash
        if let Some((pane, dash, orig_dash_rect)) = hit_test_dash_at(&ui_b, x, y) {
            ui_b.anim_gen.set(ui_b.anim_gen.get().wrapping_add(1));
            let in_split = pane
                .parent()
                .is_some_and(|p| p.downcast::<gtk::Paned>().is_ok());
            *active_b.borrow_mut() = Some(ActiveRootDrag::Dash(ActiveDashDrag {
                pane,
                dash: Some(dash),
                start_root: (x, y),
                orig_dash_rect,
                in_split,
                started: false,
                morph_started_at: None,
                collapsed: None,
            }));
            return;
        }

        // 2. Individual split chip inside a grouped tab capsule (manages that split directly!)
        if let Some((_, pane, chip_rect)) = hit_test_split_chip_at(&ui_b, x, y) {
            ui_b.anim_gen.set(ui_b.anim_gen.get().wrapping_add(1));
            let in_split = pane
                .parent()
                .is_some_and(|p| p.downcast::<gtk::Paned>().is_ok());
            *active_b.borrow_mut() = Some(ActiveRootDrag::Dash(ActiveDashDrag {
                pane,
                dash: None,
                start_root: (x, y),
                orig_dash_rect: (
                    chip_rect.0 + chip_rect.2 / 2.0 - 20.0,
                    chip_rect.1 + chip_rect.3 / 2.0 - 2.0,
                    40.0,
                    4.0,
                ),
                in_split,
                started: false,
                morph_started_at: None,
                collapsed: None,
            }));
            return;
        }

        // 3. Regular tab in bottom bar
        if ui_b.notebook.n_pages() > 1 {
            if let Some((idx, src_page, src_tab_widget, orig_tab_rect)) =
                hit_test_tab_widget_at(&ui_b, x, y)
            {
                ui_b.anim_gen.set(ui_b.anim_gen.get().wrapping_add(1));
                *active_b.borrow_mut() = Some(ActiveRootDrag::Tab(ActiveTabDrag {
                    src_page,
                    src_tab_widget,
                    orig_page_idx: idx,
                    start_root: (x, y),
                    orig_tab_rect,
                    started: false,
                    hovered_tab: None,
                }));
            }
        }
    });

    let ui_u = ui.clone();
    let active_u = Rc::clone(&active);
    drag.connect_drag_update(move |gesture, dx, dy| {
        let mut slot = active_u.borrow_mut();
        let Some(drag_kind) = slot.as_mut() else { return };

        match drag_kind {
            ActiveRootDrag::Dash(state) => {
                if !state.started {
                    if dx.hypot(dy) < 6.0 {
                        return;
                    }
                    state.started = true;
                    state.morph_started_at = Some(std::time::Instant::now());
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    hide_hover_preview(&ui_u);
                    update_dash_proximity_opacity(&ui_u, None);
                    if let Some(ref d) = state.dash {
                        d.add_css_class("dash-hidden-during-drag");
                    }

                    // Run a smooth 160ms cubic-bezier ticker so the pill morphs into a
                    // volume-matched 14x14 circle even if the pointer holds still after grabbing!
                    let ui_morph = ui_u.clone();
                    let active_morph = Rc::clone(&active_u);
                    let morph_start = std::time::Instant::now();
                    glib::timeout_add_local(std::time::Duration::from_millis(8), move || {
                        let slot_m = active_morph.borrow();
                        let Some(ActiveRootDrag::Dash(st)) = slot_m.as_ref() else {
                            return glib::ControlFlow::Break;
                        };
                        if !st.started {
                            return glib::ControlFlow::Break;
                        }
                        let t = (morph_start.elapsed().as_secs_f64() * 1000.0 / 160.0).clamp(0.0, 1.0);
                        let e = apple_ease(t);
                        if let Some((gx, gy, gw, gh)) = ui_morph.ghost_pos.get() {
                            let cx = gx + gw * 0.5;
                            let cy = gy + gh * 0.5;
                            // 40x4 pill (area 156.6 px²) <-> 14x14 circle (area 153.9 px²)
                            let nw = 40.0 + (14.0 - 40.0) * e;
                            let nh = 4.0 + (14.0 - 4.0) * e;
                            set_ghost_rect(&ui_morph, Some((cx - nw * 0.5, cy - nh * 0.5, nw, nh)));
                        }
                        if t >= 1.0 {
                            glib::ControlFlow::Break
                        } else {
                            glib::ControlFlow::Continue
                        }
                    });

                    // Cubic-bezier smooth collapse of the dragged split so remaining splits
                    // glide into 100% alignment while held!
                    if state.in_split {
                        if let Some(parent) = state.pane.parent() {
                            if let Ok(paned) = parent.downcast::<gtk::Paned>() {
                                let was_start =
                                    paned.start_child().as_ref() == Some(state.pane.upcast_ref());
                                let saved_pos = paned.position();
                                let saved_shrink_start = paned.shrinks_start_child();
                                let saved_shrink_end = paned.shrinks_end_child();
                                paned.set_shrink_start_child(true);
                                paned.set_shrink_end_child(true);
                                paned.add_css_class("paned-collapsed-drag");
                                let extent = if paned.orientation() == gtk::Orientation::Horizontal {
                                    paned.width().max(1)
                                } else {
                                    paned.height().max(1)
                                };
                                let target_pos = if was_start { 0 } else { extent };
                                state.collapsed = Some(CollapsedPaned {
                                    paned: paned.clone(),
                                    saved_pos,
                                    saved_shrink_start,
                                    saved_shrink_end,
                                    was_start,
                                });
                                animate_paned_position(&paned, saved_pos, target_pos, 180.0, || {});
                            }
                        }
                    } else {
                        state.pane.add_css_class("pane-dragging");
                    }
                }

                let rx = state.start_root.0 + dx;
                let ry = state.start_root.1 + dy;
                // Same-area morph: 40x4 pill -> 14x14 circle over 160ms with Apple cubic-bezier
                let morph_t = state
                    .morph_started_at
                    .map(|t0| (t0.elapsed().as_secs_f64() * 1000.0 / 160.0).clamp(0.0, 1.0))
                    .unwrap_or(1.0);
                let me = apple_ease(morph_t);
                let dw = 40.0 + (14.0 - 40.0) * me;
                let dh = 4.0 + (14.0 - 4.0) * me;

                set_ghost_rect(&ui_u, Some((rx - dw / 2.0, ry - dh / 2.0, dw, dh)));

                let outside_strict = rx < 0.0
                    || rx > ui_u.overlay.width() as f64
                    || ry < 0.0
                    || ry > ui_u.overlay.height() as f64;
                if outside_strict {
                    if let Some((target_ui, tx, ty)) = find_other_window_at_cursor(&ui_u) {
                        set_tile_preview(&ui_u, None);
                        set_ghost_rect(&ui_u, None);
                        ui_u.notebook.remove_css_class("tabbar-drop-active");
                        ui_u.notebook.set_show_tabs(ui_u.notebook.n_pages() > 1);
                        crate::platform::hide_macos_drag_preview();
                        clear_other_window_drop_previews(&ui_u, Some(&target_ui.overlay));
                        update_cross_window_drop_preview(&target_ui, tx, ty);
                        return;
                    }
                }

                if is_outside_window(&ui_u, rx, ry) {
                    set_tile_preview(&ui_u, None);
                    set_ghost_rect(&ui_u, None);
                    ui_u.notebook.remove_css_class("tabbar-drop-active");
                    ui_u.notebook.set_show_tabs(ui_u.notebook.n_pages() > 1);
                    clear_other_window_drop_previews(&ui_u, None);
                    crate::platform::update_macos_drag_preview();
                    return;
                } else {
                    clear_other_window_drop_previews(&ui_u, None);
                    crate::platform::hide_macos_drag_preview();
                }

                if state.in_split && hit_test_bottom_bar(&ui_u, rx, ry) {
                    ui_u.notebook.set_show_tabs(true);
                    ui_u.notebook.add_css_class("tabbar-drop-active");
                    set_tile_preview(&ui_u, None);
                    return;
                } else {
                    ui_u.notebook.remove_css_class("tabbar-drop-active");
                    ui_u.notebook.set_show_tabs(ui_u.notebook.n_pages() > 1);
                }

                if let Some((target, bounds)) = hit_test_pane_at(&ui_u, rx, ry) {
                    if target != state.pane {
                        let zone = compute_drop_zone(
                            bounds.2,
                            bounds.3,
                            rx - bounds.0,
                            ry - bounds.1,
                            false,
                        );
                        set_tile_preview(&ui_u, Some(tile_rect_for_zone(bounds, zone)));
                        return;
                    }
                }
                set_tile_preview(&ui_u, None);
            }
            ActiveRootDrag::Tab(state) => {
                if !state.started {
                    if dx.hypot(dy) < 6.0 {
                        return;
                    }
                    state.started = true;
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    hide_hover_preview(&ui_u);
                    state.src_tab_widget.add_css_class("tab-dragging");

                    if ui_u.notebook.current_page() == ui_u.notebook.page_num(&state.src_page) {
                        let n = ui_u.notebook.n_pages();
                        if n > 1 {
                            let alt = if state.orig_page_idx > 0 {
                                state.orig_page_idx - 1
                            } else {
                                1
                            };
                            ui_u.notebook.set_current_page(Some(alt));
                        }
                    }
                }

                let rx = state.start_root.0 + dx;
                let ry = state.start_root.1 + dy;
                let gw = state.orig_tab_rect.2.clamp(48.0, 96.0);
                set_ghost_rect(&ui_u, Some((rx - gw / 2.0, ry - 3.0, gw, 5.0)));

                if let Some(prev) = state.hovered_tab.take() {
                    prev.remove_css_class("tab-drop-hover");
                }

                if is_outside_window(&ui_u, rx, ry) {
                    set_tile_preview(&ui_u, None);
                    set_ghost_rect(&ui_u, None);
                    if let Some((target_ui, tx, ty)) = find_other_window_at_cursor(&ui_u) {
                        crate::platform::hide_macos_drag_preview();
                        clear_other_window_drop_previews(&ui_u, Some(&target_ui.overlay));
                        update_cross_window_drop_preview(&target_ui, tx, ty);
                    } else {
                        clear_other_window_drop_previews(&ui_u, None);
                        crate::platform::update_macos_drag_preview();
                    }
                    return;
                } else {
                    clear_other_window_drop_previews(&ui_u, None);
                    crate::platform::hide_macos_drag_preview();
                }

                if hit_test_bottom_bar(&ui_u, rx, ry) {
                    set_tile_preview(&ui_u, None);
                    if let Some((_, target_page, target_tab_w, _)) =
                        hit_test_tab_widget_at(&ui_u, rx, ry)
                    {
                        if target_page != state.src_page {
                            target_tab_w.add_css_class("tab-drop-hover");
                            state.hovered_tab = Some(target_tab_w);
                        }
                    }
                    return;
                }

                if let Some((target, bounds)) = hit_test_pane_at(&ui_u, rx, ry) {
                    if !is_ancestor(&state.src_page, target.upcast_ref()) {
                        let zone = compute_drop_zone(
                            bounds.2,
                            bounds.3,
                            rx - bounds.0,
                            ry - bounds.1,
                            true,
                        );
                        set_tile_preview(&ui_u, Some(tile_rect_for_zone(bounds, zone)));
                        return;
                    }
                }
                set_tile_preview(&ui_u, None);
            }
        }
    });

    let ui_e = ui.clone();
    let active_e = Rc::clone(&active);
    drag.connect_drag_end(move |_, dx, dy| {
        let Some(drag_kind) = active_e.borrow_mut().take() else { return };

        match drag_kind {
            ActiveRootDrag::Dash(state) => {
                if !state.started {
                    return;
                }

                let rx = state.start_root.0 + dx;
                let ry = state.start_root.1 + dy;
                let morph_t = state
                    .morph_started_at
                    .map(|t0| (t0.elapsed().as_secs_f64() * 1000.0 / 160.0).clamp(0.0, 1.0))
                    .unwrap_or(1.0);
                let me = apple_ease(morph_t);
                let dw = 40.0 + (14.0 - 40.0) * me;
                let dh = 4.0 + (14.0 - 4.0) * me;
                let from_rect = (rx - dw / 2.0, ry - dh / 2.0, dw, dh);

                set_tile_preview(&ui_e, None);
                clear_other_window_drop_previews(&ui_e, None);
                crate::platform::hide_macos_drag_preview();
                ui_e.notebook.remove_css_class("tabbar-drop-active");
                state.pane.remove_css_class("pane-dragging");

                if let Some(ref c) = state.collapsed {
                    c.paned.remove_css_class("paned-collapsed-drag");
                }

                // Case 1: Dropped outside window -> merge into another Termilyon window OR tear off
                let outside_strict = rx < 0.0
                    || rx > ui_e.overlay.width() as f64
                    || ry < 0.0
                    || ry > ui_e.overlay.height() as f64;
                if outside_strict {
                    // 1a. Dropped over ANOTHER Termilyon window -> merge (tile or tab) into it!
                    if let Some((target_ui, tx, ty)) = find_other_window_at_cursor(&ui_e) {
                        set_ghost_rect(&ui_e, None);
                        if let Some(ref d) = state.dash {
                            d.remove_css_class("dash-hidden-during-drag");
                        }
                        let src_win = find_root_window(ui_e.overlay.upcast_ref());
                        if let Some(close_src) =
                            detach_pane_from_window(&ui_e, &state.pane, state.collapsed)
                        {
                            merge_pane_into_window(&target_ui, &state.pane, tx, ty);
                            if close_src {
                                if let Some(w) = src_win {
                                    w.close();
                                }
                            }
                            return;
                        }
                        return;
                    }
                }
                if is_outside_window(&ui_e, rx, ry) {
                    set_ghost_rect(&ui_e, None);
                    if let Some(ref d) = state.dash {
                        d.remove_css_class("dash-hidden-during-drag");
                    }

                    // 1b. Dropped on empty desktop -> tear off live terminal session into NEW window
                    if let Some(app) = gtk::gio::Application::default()
                        .and_then(|a| a.downcast::<gtk::Application>().ok())
                    {
                        if let Some(c) = state.collapsed {
                            collapse_paned(c.paned, &state.pane);
                            sync_dynamic_tab_bar(&ui_e.notebook);
                            crate::open_pane_in_new_window(&app, state.pane);
                            return;
                        } else if ui_e.notebook.n_pages() > 1 {
                            if let Some(page_root) =
                                find_notebook_page_root(&ui_e.notebook, state.pane.upcast_ref())
                            {
                                if let Ok(page_box) = page_root.clone().downcast::<gtk::Box>() {
                                    if let Some(page_num) = ui_e.notebook.page_num(&page_root) {
                                        page_box.remove(&state.pane);
                                        ui_e.notebook.remove_page(Some(page_num));
                                        sync_dynamic_tab_bar(&ui_e.notebook);
                                        crate::open_pane_in_new_window(&app, state.pane);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }

                // Case 2: Dropped on bottom border / tab bar
                if state.in_split && hit_test_bottom_bar(&ui_e, rx, ry) {
                    // Dropped onto another tab card -> auto-tile into that tab!
                    if let Some((_, target_page, _, _)) = hit_test_tab_widget_at(&ui_e, rx, ry) {
                        if !is_ancestor(&target_page, state.pane.upcast_ref()) {
                            let mut target_panes = Vec::new();
                            collect_panes(&target_page, &mut target_panes);
                            if let Some(target_pane) = target_panes.into_iter().last() {
                                let (orientation, source_first) = pick_random_tile_direction();
                                move_pane_to_edge(&state.pane, &target_pane, orientation, source_first);
                                if let Some(pnum) = ui_e.notebook.page_num(&target_page) {
                                    ui_e.notebook.set_current_page(Some(pnum));
                                }
                                sync_dynamic_tab_bar(&ui_e.notebook);
                                set_ghost_rect(&ui_e, None);
                                if let Some(ref d) = state.dash {
                                    d.remove_css_class("dash-hidden-during-drag");
                                }
                                return;
                            }
                        }
                    }

                    // Otherwise unsplit into a standalone new tab
                    let target_tab_idx = hit_test_tab_at(&ui_e, rx, ry);
                    if unsplit_pane_to_new_tab(&ui_e.notebook, &state.pane) {
                        if let Some(idx) = target_tab_idx {
                            if let Some(cur) = ui_e.notebook.current_page() {
                                if let Some(page) = ui_e.notebook.nth_page(Some(cur)) {
                                    ui_e.notebook.reorder_child(&page, Some(idx));
                                    ui_e.notebook.set_current_page(Some(idx));
                                }
                            }
                        }
                        let dash_restore = state.dash;
                        let dest = (
                            ui_e.overlay.width() as f64 / 2.0 - 20.0,
                            16.0,
                            40.0,
                            4.0,
                        );
                        animate_ghost_to(&ui_e, from_rect, dest, move || {
                            if let Some(ref d) = dash_restore {
                                d.remove_css_class("dash-hidden-during-drag");
                            }
                        });
                        return;
                    }
                }

                // Case 3: Dropped onto another pane -> tile (Left/Right/Top/Bottom) with cubic-bezier
                if !is_outside_window(&ui_e, rx, ry) {
                    if let Some((target, bounds)) = hit_test_pane_at(&ui_e, rx, ry) {
                        if target != state.pane {
                            let zone = compute_drop_zone(
                                bounds.2,
                                bounds.3,
                                rx - bounds.0,
                                ry - bounds.1,
                                false,
                            );
                            let dest_preview = tile_rect_for_zone(bounds, zone);
                            match zone {
                                DropZone::Left => move_pane_to_edge(
                                    &state.pane,
                                    &target,
                                    gtk::Orientation::Horizontal,
                                    true,
                                ),
                                DropZone::Right => move_pane_to_edge(
                                    &state.pane,
                                    &target,
                                    gtk::Orientation::Horizontal,
                                    false,
                                ),
                                DropZone::Top => move_pane_to_edge(
                                    &state.pane,
                                    &target,
                                    gtk::Orientation::Vertical,
                                    true,
                                ),
                                DropZone::Bottom => move_pane_to_edge(
                                    &state.pane,
                                    &target,
                                    gtk::Orientation::Vertical,
                                    false,
                                ),
                            }
                            sync_dynamic_tab_bar(&ui_e.notebook);
                            if let Some(term) = find_terminal_in_widget(state.pane.upcast_ref()) {
                                term.grab_focus();
                            }

                            let dash_restore = state.dash;
                            // Target the exact final 50% tile top-center (not the 1px mid-animation frame!)
                            let final_dest = (
                                dest_preview.x() as f64 + dest_preview.width() as f64 / 2.0 - 20.0,
                                dest_preview.y() as f64 + 16.0 - 8.0,
                                40.0,
                                4.0,
                            );
                            animate_ghost_to(&ui_e, from_rect, final_dest, move || {
                                if let Some(ref d) = dash_restore {
                                    d.remove_css_class("dash-hidden-during-drag");
                                }
                            });
                            return;
                        }
                    }
                }

                // Case 4: Cancelled -> cubic-bezier restore collapsed split & glide dash back
                if let Some(c) = state.collapsed {
                    let cur_pos = c.paned.position();
                    let paned_done = c.paned.clone();
                    let ss = c.saved_shrink_start;
                    let se = c.saved_shrink_end;
                    let _ = c.was_start;
                    animate_paned_position(&c.paned, cur_pos, c.saved_pos, 180.0, move || {
                        paned_done.set_shrink_start_child(ss);
                        paned_done.set_shrink_end_child(se);
                    });
                }
                ui_e.notebook.set_show_tabs(ui_e.notebook.n_pages() > 1);
                let dash_restore = state.dash;
                let orig = state.orig_dash_rect;
                animate_ghost_to(&ui_e, from_rect, orig, move || {
                    if let Some(ref d) = dash_restore {
                        d.remove_css_class("dash-hidden-during-drag");
                    }
                });
            }
            ActiveRootDrag::Tab(mut state) => {
                if let Some(prev) = state.hovered_tab.take() {
                    prev.remove_css_class("tab-drop-hover");
                }
                if !state.started {
                    return;
                }
                state.src_tab_widget.remove_css_class("tab-dragging");
                set_tile_preview(&ui_e, None);
                clear_other_window_drop_previews(&ui_e, None);
                crate::platform::hide_macos_drag_preview();

                let rx = state.start_root.0 + dx;
                let ry = state.start_root.1 + dy;
                let gw = state.orig_tab_rect.2.clamp(48.0, 96.0);
                let from_rect = (rx - gw / 2.0, ry - 3.0, gw, 5.0);

                // Case 1: Dropped outside window -> merge into another window OR pop into new window
                if is_outside_window(&ui_e, rx, ry) && ui_e.notebook.n_pages() > 1 {
                    set_ghost_rect(&ui_e, None);
                    if let Some((target_ui, tx, ty)) = find_other_window_at_cursor(&ui_e) {
                        if let Ok(page_box) = state.src_page.clone().downcast::<gtk::Box>() {
                            if let Some(first_child) = page_box.first_child() {
                                if let Ok(pane) = first_child.downcast::<gtk::Overlay>() {
                                    if let Some(page_num) = ui_e.notebook.page_num(&state.src_page) {
                                        page_box.remove(&pane);
                                        ui_e.notebook.remove_page(Some(page_num));
                                        sync_dynamic_tab_bar(&ui_e.notebook);
                                        merge_pane_into_window(&target_ui, &pane, tx, ty);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    if let Some(app) = gtk::gio::Application::default()
                        .and_then(|a| a.downcast::<gtk::Application>().ok())
                    {
                        if let Ok(page_box) = state.src_page.clone().downcast::<gtk::Box>() {
                            if let Some(first_child) = page_box.first_child() {
                                if let Ok(pane) = first_child.downcast::<gtk::Overlay>() {
                                    if let Some(page_num) = ui_e.notebook.page_num(&state.src_page)
                                    {
                                        page_box.remove(&pane);
                                        ui_e.notebook.remove_page(Some(page_num));
                                        sync_dynamic_tab_bar(&ui_e.notebook);
                                        crate::open_pane_in_new_window(&app, pane);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }

                // Case 2: Dropped onto ANOTHER tab card -> auto-pick random tiling & send there!
                if hit_test_bottom_bar(&ui_e, rx, ry) {
                    if let Some((_, target_page, _, _)) = hit_test_tab_widget_at(&ui_e, rx, ry) {
                        if target_page != state.src_page {
                            let mut panes = Vec::new();
                            collect_panes(&target_page, &mut panes);
                            if let Some(target_pane) = panes.into_iter().last() {
                                let (orientation, source_first) = pick_random_tile_direction();
                                if tile_tab_into_pane(
                                    &state.src_page,
                                    &target_pane,
                                    orientation,
                                    source_first,
                                ) {
                                    set_ghost_rect(&ui_e, None);
                                    return;
                                }
                            }
                        }
                    }
                }

                // Case 3: Dropped onto terminal area -> tile in the exact previewed 50% half!
                if !hit_test_bottom_bar(&ui_e, rx, ry) && !is_outside_window(&ui_e, rx, ry) {
                    if let Some((target, bounds)) = hit_test_pane_at(&ui_e, rx, ry) {
                        if !is_ancestor(&state.src_page, target.upcast_ref()) {
                            let zone = compute_drop_zone(
                                bounds.2,
                                bounds.3,
                                rx - bounds.0,
                                ry - bounds.1,
                                true,
                            );
                            let dest_preview = tile_rect_for_zone(bounds, zone);
                            let (orientation, source_first) = match zone {
                                DropZone::Left => (gtk::Orientation::Horizontal, true),
                                DropZone::Right => (gtk::Orientation::Horizontal, false),
                                DropZone::Top => (gtk::Orientation::Vertical, true),
                                DropZone::Bottom => (gtk::Orientation::Vertical, false),
                            };
                            if tile_tab_into_pane(
                                &state.src_page,
                                &target,
                                orientation,
                                source_first,
                            ) {
                                let dest = (
                                    dest_preview.x() as f64 + dest_preview.width() as f64 / 2.0
                                        - 20.0,
                                    dest_preview.y() as f64 + 16.0,
                                    40.0,
                                    4.0,
                                );
                                animate_ghost_to(&ui_e, from_rect, dest, || {});
                                return;
                            }
                        }
                    }
                }

                // Case 4: Cancelled -> switch back to original tab and glide ghost pill back
                if let Some(p) = ui_e.notebook.page_num(&state.src_page) {
                    ui_e.notebook.set_current_page(Some(p));
                }
                let to_rect = (
                    state.orig_tab_rect.0 + state.orig_tab_rect.2 * 0.25,
                    state.orig_tab_rect.1 + state.orig_tab_rect.3 / 2.0 - 2.0,
                    gw,
                    4.0,
                );
                animate_ghost_to(&ui_e, from_rect, to_rect, || {});
            }
        }
    });

    ui.overlay.add_controller(drag);
}

fn widget_bounds_in_root(widget: &gtk::Widget, root: &gtk::Overlay) -> Option<(f64, f64, f64, f64)> {
    let pt = widget.compute_point(root, &graphene::Point::new(0.0, 0.0))?;
    let w = widget.width() as f64;
    let h = widget.height() as f64;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some((pt.x() as f64, pt.y() as f64, w, h))
}

fn set_tile_preview(ui: &RootUi, rect: Option<gdk::Rectangle>) {
    if ui.tile_rect.get() != rect {
        ui.tile_rect.set(rect);
        ui.tile_preview.set_visible(rect.is_some());
        ui.overlay.queue_allocate();
    }
}

fn set_ghost_rect(ui: &RootUi, rect: Option<(f64, f64, f64, f64)>) {
    ui.ghost_pos.set(rect);
    if rect.is_some() {
        ui.ghost_dash.set_opacity(1.0);
    }
    ui.ghost_dash.set_visible(rect.is_some());
    ui.overlay.queue_allocate();
}

/// Smoothly glides the floating ghost pill from `from` to `to` over `180ms` using Apple
/// cubic-bezier, then smoothly dissolves its opacity over the landing settle so it never pops out.
fn animate_ghost_to(
    ui: &RootUi,
    from: (f64, f64, f64, f64),
    to: (f64, f64, f64, f64),
    on_done: impl Fn() + 'static,
) {
    let anim_id = ui.anim_gen.get().wrapping_add(1);
    ui.anim_gen.set(anim_id);

    let ui_clone = ui.clone();
    let start = std::time::Instant::now();
    let move_ms = 170.0_f64;
    let fade_start_ms = 120.0_f64;
    let total_ms = 270.0_f64;

    set_ghost_rect(ui, Some(from));
    glib::timeout_add_local(std::time::Duration::from_millis(8), move || {
        if ui_clone.anim_gen.get() != anim_id {
            return glib::ControlFlow::Break;
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        let t_move = (elapsed / move_ms).clamp(0.0, 1.0);
        let ease = apple_ease(t_move);
        let cur = (
            from.0 + (to.0 - from.0) * ease,
            from.1 + (to.1 - from.1) * ease,
            from.2 + (to.2 - from.2) * ease,
            from.3 + (to.3 - from.3) * ease,
        );
        ui_clone.ghost_pos.set(Some(cur));
        ui_clone.ghost_dash.set_visible(true);
        ui_clone.overlay.queue_allocate();

        if elapsed >= fade_start_ms {
            let t_fade = ((elapsed - fade_start_ms) / (total_ms - fade_start_ms)).clamp(0.0, 1.0);
            let fade_ease = apple_ease(t_fade);
            ui_clone.ghost_dash.set_opacity((1.0 - fade_ease).max(0.0));
        } else {
            ui_clone.ghost_dash.set_opacity(1.0);
        }

        if elapsed >= total_ms {
            ui_clone.ghost_dash.set_opacity(1.0);
            set_ghost_rect(&ui_clone, None);
            on_done();
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

fn hit_test_pane_at(ui: &RootUi, rx: f64, ry: f64) -> Option<(gtk::Overlay, (f64, f64, f64, f64))> {
    let cur_page = ui.notebook.current_page()?;
    let page = ui.notebook.nth_page(Some(cur_page))?;
    let mut panes = Vec::new();
    collect_panes(&page, &mut panes);

    for pane in panes {
        if !pane.is_visible() {
            continue;
        }
        if let Some((px, py, pw, ph)) = widget_bounds_in_root(pane.upcast_ref(), &ui.overlay) {
            if pw < 8.0 || ph < 8.0 {
                continue;
            }
            if rx >= px && rx <= px + pw && ry >= py && ry <= py + ph {
                return Some((pane, (px, py, pw, ph)));
            }
        }
    }
    None
}

fn is_outside_window(ui: &RootUi, rx: f64, ry: f64) -> bool {
    let w = ui.overlay.width() as f64;
    let h = ui.overlay.height() as f64;
    let margin = 24.0;
    rx < -margin || rx > w + margin || ry < -margin || ry > h + margin
}

fn find_other_window_at_cursor(src_ui: &RootUi) -> Option<(RootUi, f64, f64)> {
    use gtk::glib::translate::ToGlibPtr;

    let src_root = src_ui.overlay.root();
    let mut candidates: Vec<RootUi> = Vec::new();
    let mut surfaces: Vec<*mut std::ffi::c_void> = Vec::new();

    ROOT_UIS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|u| u.overlay.root().is_some());
        for u in list.iter() {
            if u.overlay.root() == src_root {
                continue;
            }
            if let Some(win) = find_root_window(u.overlay.upcast_ref()) {
                if let Some(surface) = win.surface() {
                    let sptr: *mut gtk::gdk::ffi::GdkSurface = surface.to_glib_none().0;
                    candidates.push(u.clone());
                    surfaces.push(sptr.cast::<std::ffi::c_void>());
                }
            }
        }
    });

    let (idx, lx, ly) = crate::platform::macos_hit_test_surfaces(&surfaces)?;
    candidates.into_iter().nth(idx).map(|u| (u, lx, ly))
}

fn clear_other_window_drop_previews(src_ui: &RootUi, keep: Option<&gtk::Overlay>) {
    let src_root = src_ui.overlay.root();
    ROOT_UIS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|u| u.overlay.root().is_some());
        for u in list.iter() {
            if u.overlay.root() == src_root {
                continue;
            }
            if keep.is_some_and(|k| k == &u.overlay) {
                continue;
            }
            set_tile_preview(u, None);
            u.notebook.remove_css_class("tabbar-drop-active");
            u.notebook.set_show_tabs(u.notebook.n_pages() > 1);
        }
    });
}

fn update_cross_window_drop_preview(target_ui: &RootUi, tx: f64, ty: f64) {
    if hit_test_bottom_bar(target_ui, tx, ty) {
        target_ui.notebook.set_show_tabs(true);
        target_ui.notebook.add_css_class("tabbar-drop-active");
        set_tile_preview(target_ui, None);
        return;
    }
    target_ui.notebook.remove_css_class("tabbar-drop-active");
    target_ui
        .notebook
        .set_show_tabs(target_ui.notebook.n_pages() > 1);

    if let Some((_, bounds)) = hit_test_pane_at(target_ui, tx, ty) {
        let zone = compute_drop_zone(bounds.2, bounds.3, tx - bounds.0, ty - bounds.1, false);
        set_tile_preview(target_ui, Some(tile_rect_for_zone(bounds, zone)));
    } else {
        set_tile_preview(target_ui, None);
    }
}

/// Detaches `pane` from `src_ui`. Returns `Some(should_close_src_window)` on success.
fn detach_pane_from_window(
    src_ui: &RootUi,
    pane: &gtk::Overlay,
    collapsed: Option<CollapsedPaned>,
) -> Option<bool> {
    if let Some(c) = collapsed {
        collapse_paned(c.paned, pane);
        sync_dynamic_tab_bar(&src_ui.notebook);
        return Some(false);
    }
    let page_root = find_notebook_page_root(&src_ui.notebook, pane.upcast_ref())?;
    let page_box = page_root.clone().downcast::<gtk::Box>().ok()?;
    let page_num = src_ui.notebook.page_num(&page_root)?;
    page_box.remove(pane);
    src_ui.notebook.remove_page(Some(page_num));
    if src_ui.notebook.n_pages() == 0 {
        Some(true)
    } else {
        sync_dynamic_tab_bar(&src_ui.notebook);
        Some(false)
    }
}

/// Merges an already-detached `pane` into `target_ui` (as a new tab when dropped on the
/// bottom bar, or tiled 50/50 against the hovered pane with cubic-bezier open animation).
fn merge_pane_into_window(target_ui: &RootUi, pane: &gtk::Overlay, tx: f64, ty: f64) {
    let mut merged_as_split = false;

    if !hit_test_bottom_bar(target_ui, tx, ty) {
        if let Some((target_pane, bounds)) = hit_test_pane_at(target_ui, tx, ty) {
            let zone = compute_drop_zone(bounds.2, bounds.3, tx - bounds.0, ty - bounds.1, false);
            let (orientation, source_first) = match zone {
                DropZone::Left => (gtk::Orientation::Horizontal, true),
                DropZone::Right => (gtk::Orientation::Horizontal, false),
                DropZone::Top => (gtk::Orientation::Vertical, true),
                DropZone::Bottom => (gtk::Orientation::Vertical, false),
            };
            let new_paned = new_split(orientation);
            let target_widget: gtk::Widget = target_pane.clone().upcast();
            let source_widget: gtk::Widget = pane.clone().upcast();
            replace_widget_in_parent(&target_widget, new_paned.upcast_ref());
            if source_first {
                new_paned.set_start_child(Some(&source_widget));
                new_paned.set_end_child(Some(&target_widget));
            } else {
                new_paned.set_start_child(Some(&target_widget));
                new_paned.set_end_child(Some(&source_widget));
            }
            animate_new_split_open(&new_paned, source_first);
            merged_as_split = true;
        }
    }

    if !merged_as_split {
        with_app_context(|cfg, counter| {
            append_tab(&target_ui.notebook, cfg, counter, pane.upcast_ref());
        });
    }

    sync_dynamic_tab_bar(&target_ui.notebook);
    update_dash_proximity_opacity(target_ui, None);
    if let Some(win) = find_root_window(target_ui.overlay.upcast_ref()) {
        win.present();
    }
    if let Some(term) = find_terminal_in_widget(pane.upcast_ref()) {
        term.grab_focus();
    }
}

fn hit_test_bottom_bar(ui: &RootUi, rx: f64, ry: f64) -> bool {
    let w = ui.overlay.width() as f64;
    let h = ui.overlay.height() as f64;
    rx >= 0.0 && rx <= w && ry >= (h - 46.0).max(0.0) && ry <= h + 16.0
}

fn hit_test_tab_at(ui: &RootUi, rx: f64, ry: f64) -> Option<u32> {
    let n = ui.notebook.n_pages();
    for i in 0..n {
        let Some(page) = ui.notebook.nth_page(Some(i)) else { continue };
        let Some(tab_w) = ui.notebook.tab_label(&page) else { continue };
        if let Some((tx, ty, tw, th)) = widget_bounds_in_root(&tab_w, &ui.overlay) {
            if rx >= tx - 10.0 && rx <= tx + tw + 10.0 && ry >= ty - 8.0 && ry <= ty + th + 8.0 {
                return Some(i);
            }
        }
    }
    None
}

fn compute_drop_zone(width: f64, height: f64, x: f64, y: f64, _tab_drag: bool) -> DropZone {
    let w = width.max(1.0);
    let h = height.max(1.0);
    let nx = (x / w).clamp(0.0, 1.0);
    let ny = (y / h).clamp(0.0, 1.0);

    let d_left = nx;
    let d_right = 1.0 - nx;
    let d_top = ny;
    let d_bottom = 1.0 - ny;
    let min_edge = d_left.min(d_right).min(d_top).min(d_bottom);

    if (d_left - min_edge).abs() < f64::EPSILON {
        DropZone::Left
    } else if (d_right - min_edge).abs() < f64::EPSILON {
        DropZone::Right
    } else if (d_top - min_edge).abs() < f64::EPSILON {
        DropZone::Top
    } else {
        DropZone::Bottom
    }
}

fn tile_rect_for_zone(pane_bounds: (f64, f64, f64, f64), zone: DropZone) -> gdk::Rectangle {
    let (px, py, pw, ph) = pane_bounds;
    let pad = 8.0;
    let (x, y, w, h) = match zone {
        DropZone::Left => (px + pad, py + pad, (pw / 2.0 - pad - 4.0).max(1.0), (ph - pad * 2.0).max(1.0)),
        DropZone::Right => (
            px + pw / 2.0 + 4.0,
            py + pad,
            (pw / 2.0 - pad - 4.0).max(1.0),
            (ph - pad * 2.0).max(1.0),
        ),
        DropZone::Top => (px + pad, py + pad, (pw - pad * 2.0).max(1.0), (ph / 2.0 - pad - 4.0).max(1.0)),
        DropZone::Bottom => (
            px + pad,
            py + ph / 2.0 + 4.0,
            (pw - pad * 2.0).max(1.0),
            (ph / 2.0 - pad - 4.0).max(1.0),
        ),
    };
    gdk::Rectangle::new(x.round() as i32, y.round() as i32, w.round() as i32, h.round() as i32)
}

/// Initializes a bottom tab widget (grouping & dragging are managed centrally).
pub fn attach_tab_drag_and_drop(
    notebook: &gtk::Notebook,
    tab_box: &gtk::Box,
    _page_content: &gtk::Box,
) {
    tab_box.set_hexpand(true);
    tab_box.set_halign(gtk::Align::Fill);
    if let Some(first) = tab_box.first_child() {
        first.set_halign(gtk::Align::Start);
        first.set_hexpand(true);
    }
    refresh_split_tab_indicators(notebook);
}

/// Additional Apple-styled CSS rules layered on top of Termilyon's theme CSS.
pub fn apple_chrome_css(
    background: &gdk::RGBA,
    active_bg: &gdk::RGBA,
    active_fg: &gdk::RGBA,
    inactive_fg: &gdk::RGBA,
) -> String {
    let bg = background.to_str();
    let act_bg = active_bg.to_str();
    let act_fg = active_fg.to_str();
    let inact_fg = inactive_fg.to_str();

    format!(
        r#"
window,
window.csd,
window.background,
headerbar.apple-seamless-headerbar,
headerbar.apple-seamless-headerbar:backdrop,
.terminal-tabs,
.terminal-tabs > stack,
scrolledwindow {{
    background-color: {bg};
    background-image: none;
    border: none;
    box-shadow: none;
}}

scrolledwindow {{
    padding: 12px 20px 20px 20px;
}}

.terminal-pane.pane-unfocused vte-terminal {{
    opacity: 0.85;
}}

headerbar.apple-seamless-headerbar {{
    min-height: 28px;
    padding: 0 8px;
    border-bottom: none;
    box-shadow: none;
}}

headerbar.apple-seamless-headerbar > windowhandle > box {{
    padding: 0;
    margin: 0;
}}

/* Apple-styled minimal bottom tab bar */
.terminal-tabs > header {{
    background-color: {bg};
    background-image: none;
    border-top: 1px solid rgba(255, 255, 255, 0.06);
    border-bottom: none;
    border-left: none;
    border-right: none;
    padding: 5px 8px;
    min-height: 32px;
    transition: background-color 140ms ease, border-color 140ms ease;
}}

.terminal-tabs.tabbar-drop-active > header {{
    background-color: rgba(10, 132, 255, 0.16);
    border-top-color: rgba(10, 132, 255, 0.72);
}}

.terminal-tabs > header > tabs {{
    background-color: transparent;
}}

.terminal-tabs tab {{
    background-color: transparent;
    background-image: none;
    border: none;
    border-radius: 999px;
    margin: 0 3px;
    padding: 3px 10px;
    min-height: 24px;
    box-shadow: none;
    outline: none;
    transition: background-color 160ms cubic-bezier(0.22, 1.0, 0.36, 1.0), color 160ms ease;
}}

.terminal-tabs tab:hover {{
    background-color: rgba(255, 255, 255, 0.07);
}}

.terminal-tabs tab:checked {{
    background-color: #252930;
    border: none;
    box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.14);
}}

.terminal-tabs tab label {{
    font-size: 12px;
    font-weight: 500;
    color: #E6E8EC;
    letter-spacing: 0.1px;
}}

.terminal-tabs tab:checked label {{
    color: #F5F7FA;
}}

/* Grouped split-terminal tab capsule containing individual Safari sub-pills */
.tab-group-capsule {{
    background-color: transparent;
    border: none;
    border-radius: 999px;
    padding: 1px 2px;
}}

.tab-split-chip {{
    border-radius: 999px;
    padding: 1px 8px;
    min-height: 20px;
    transition: background-color 120ms ease;
}}

.tab-split-chip:hover {{
    background-color: rgba(255, 255, 255, 0.08);
}}

.tab-split-chip.chip-focused {{
    background-color: rgba(255, 255, 255, 0.11);
}}

.tab-split-chip-label {{
    font-size: 11.5px;
    font-weight: 500;
    color: #D8DCE3;
}}

.tab-split-chip-close {{
    min-width: 14px;
    min-height: 14px;
    padding: 0;
    opacity: 0.0;
    transition: opacity 120ms ease;
}}

.tab-split-chip:hover .tab-split-chip-close {{
    opacity: 0.7;
}}

.tab-split-chip-close:hover {{
    opacity: 1.0;
}}

.tab-dragging {{
    opacity: 0.35;
}}

.tab-drop-hover {{
    background-color: rgba(10, 132, 255, 0.30);
    border-radius: 6px;
    box-shadow: inset 0 0 0 1px rgba(10, 132, 255, 0.85);
}}

.terminal-tabs tab button {{
    min-width: 16px;
    min-height: 16px;
    padding: 0 2px;
    border: none;
    border-radius: 4px;
    background-color: transparent;
    opacity: 0.0;
    color: {inact_fg};
    transition: opacity 120ms ease, background-color 120ms ease;
}}

.terminal-tabs tab:checked button {{
    opacity: 0.42;
}}

.terminal-tabs tab:hover button {{
    opacity: 0.65;
}}

.terminal-tabs tab button:hover {{
    opacity: 1.0;
    background-color: rgba(255, 255, 255, 0.12);
    color: {act_fg};
}}

/* Floating live terminal preview card above hovered tabs */
.tab-hover-preview {{
    background-color: rgba(20, 23, 28, 0.97);
    border: 1px solid rgba(255, 255, 255, 0.14);
    border-radius: 10px;
    padding: 6px;
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.60);
}}

.tab-hover-header {{
    padding: 0 2px 3px 2px;
}}

.tab-hover-title {{
    font-size: 11px;
    font-weight: 600;
    color: #F0F2F5;
}}

.tab-hover-cwd {{
    font-size: 10.5px;
    color: rgba(230, 232, 236, 0.50);
}}

.tab-hover-picture {{
    border-radius: 6px;
    background-color: {bg};
    border: 1px solid rgba(255, 255, 255, 0.07);
}}

.tab-hover-screen {{
    font-family: Menlo, monospace;
    font-size: 8.5px;
    color: rgba(230, 232, 236, 0.85);
    background-color: {bg};
    border: 1px solid rgba(255, 255, 255, 0.07);
    border-radius: 6px;
    padding: 6px;
}}

/* Crisp vertical and horizontal divider lines fading smoothly near outer edges */
paned.horizontal > separator {{
    background-color: transparent;
    background-image: linear-gradient(to bottom, transparent 0px, rgba(255, 255, 255, 0.14) 24px, rgba(255, 255, 255, 0.14) calc(100% - 48px), transparent 100%);
    min-width: 1px;
    min-height: 1px;
    transition: background-color 140ms ease;
}}

paned.vertical > separator {{
    background-color: transparent;
    background-image: linear-gradient(to right, transparent 0px, rgba(255, 255, 255, 0.14) 48px, rgba(255, 255, 255, 0.14) calc(100% - 48px), transparent 100%);
    min-width: 1px;
    min-height: 1px;
    transition: background-color 140ms ease;
}}

paned > separator:hover {{
    background-color: rgba(10, 132, 255, 0.78);
    background-image: none;
}}

paned.paned-collapsed-drag > separator {{
    background-color: transparent;
    min-width: 0;
    min-height: 0;
}}

.pane-position-dash {{
    min-width: 40px;
    min-height: 4px;
    padding: 0;
    margin-top: 16px;
    border: none;
    border-radius: 999px;
    background-color: rgba(255, 255, 255, 0.85);
    background-image: none;
    box-shadow: none;
    transition: opacity 110ms ease, min-width 140ms ease;
}}

.pane-position-dash:hover {{
    min-width: 46px;
}}

.pane-position-dash.dash-hidden-during-drag {{
    opacity: 0.0;
}}

.pane-ghost-dash {{
    border-radius: 999px;
    background-color: rgba(255, 255, 255, 0.65);
    box-shadow: 0 2px 10px rgba(0, 0, 0, 0.45);
}}

.pane-dragging {{
    opacity: 0.55;
}}

.pane-tile-preview {{
    background-color: rgba(10, 132, 255, 0.22);
    border: 1.5px solid rgba(10, 132, 255, 0.85);
    border-radius: 10px;
    box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.10);
}}

/* Inline centered rename card with smooth appear transition */
.inline-rename-card {{
    background-color: rgba(26, 30, 37, 0.98);
    border: 1.25px solid rgba(10, 132, 255, 0.92);
    border-radius: 10px;
    padding: 4px 10px;
    box-shadow: 0 10px 28px rgba(0, 0, 0, 0.50);
    transition: opacity 160ms cubic-bezier(0.22, 1.0, 0.36, 1.0);
}}

.inline-rename-entry {{
    background: transparent;
    border: none;
    box-shadow: none;
    color: #F5F7FA;
    font-size: 13px;
    font-weight: 500;
    min-width: 200px;
    min-height: 24px;
}}

/* Tab color tints (matching macOS Safari capsule palette) */
.tab-color-blue   {{ background-color: rgba(10, 132, 255, 0.24); box-shadow: inset 0 0 0 1px rgba(10, 132, 255, 0.65); border-radius: 999px; }}
.tab-color-purple {{ background-color: rgba(191, 90, 242, 0.24); box-shadow: inset 0 0 0 1px rgba(191, 90, 242, 0.65); border-radius: 999px; }}
.tab-color-pink   {{ background-color: rgba(255, 55, 95, 0.24);  box-shadow: inset 0 0 0 1px rgba(255, 55, 95, 0.65);  border-radius: 999px; }}
.tab-color-red    {{ background-color: rgba(255, 69, 58, 0.24);  box-shadow: inset 0 0 0 1px rgba(255, 69, 58, 0.65);  border-radius: 999px; }}
.tab-color-orange {{ background-color: rgba(255, 159, 10, 0.24); box-shadow: inset 0 0 0 1px rgba(255, 159, 10, 0.65); border-radius: 999px; }}
.tab-color-yellow {{ background-color: rgba(255, 214, 10, 0.24); box-shadow: inset 0 0 0 1px rgba(255, 214, 10, 0.65); border-radius: 999px; }}
.tab-color-green  {{ background-color: rgba(48, 209, 88, 0.24);  box-shadow: inset 0 0 0 1px rgba(48, 209, 88, 0.65);  border-radius: 999px; }}
.tab-color-teal   {{ background-color: rgba(90, 200, 250, 0.24); box-shadow: inset 0 0 0 1px rgba(90, 200, 250, 0.65); border-radius: 999px; }}

popover.apple-menu > contents,
.instant-apple-menu {{
    background-color: rgba(24, 27, 32, 0.97);
    background-image: none;
    border: 1px solid rgba(255, 255, 255, 0.13);
    border-radius: 10px;
    padding: 5px;
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.58);
}}

.apple-menu-item {{
    background-color: transparent;
    background-image: none;
    border: none;
    border-radius: 6px;
    padding: 5px 10px;
    min-height: 24px;
    color: #E6E8EC;
    font-size: 12.5px;
    font-weight: 400;
    box-shadow: none;
}}

.apple-menu-item:hover {{
    background-color: rgba(10, 132, 255, 0.88);
    color: #FFFFFF;
}}

.apple-menu-item:disabled {{
    color: rgba(230, 232, 236, 0.32);
}}

.apple-menu-danger:hover {{
    background-color: rgba(255, 69, 58, 0.85);
    color: #FFFFFF;
}}

.apple-menu-sep {{
    min-height: 1px;
    margin: 4px 6px;
    background-color: rgba(255, 255, 255, 0.09);
}}

.apple-menu-header {{
    font-size: 10.5px;
    font-weight: 600;
    color: rgba(230, 232, 236, 0.45);
    padding: 3px 10px 2px 10px;
}}

.apple-menu-icon {{
    min-width: 16px;
    color: rgba(230, 232, 236, 0.78);
}}

.apple-menu-item:hover .apple-menu-icon {{
    color: #FFFFFF;
}}

.pane-info-key {{
    font-size: 11px;
    font-weight: 600;
    color: rgba(230, 232, 236, 0.50);
    min-width: 72px;
}}

.pane-info-val {{
    font-size: 11.5px;
    color: #E6E8EC;
}}

.pane-readonly-badge {{
    font-size: 10px;
    font-weight: 600;
    color: rgba(255, 214, 10, 0.92);
    background-color: rgba(255, 214, 10, 0.14);
    border: 1px solid rgba(255, 214, 10, 0.32);
    border-radius: 999px;
    padding: 1px 8px;
    margin-top: 12px;
    margin-right: 12px;
}}
"#
    )
}

/// Shows a sleek centered inline rename overlay card on Linux (no modal dialog).
pub fn show_inline_rename_overlay(notebook: &gtk::Notebook, label: &gtk::Label) {
    let target_root = notebook.root();
    let root_ov = ROOT_UIS.with(|slot| {
        slot.borrow()
            .iter()
            .find(|u| u.overlay.root() == target_root)
            .map(|u| u.overlay.clone())
    });
    let Some(root_ov) = root_ov else { return };

    let card = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    card.add_css_class("inline-rename-card");
    card.set_halign(gtk::Align::Center);
    card.set_valign(gtk::Align::Center);
    card.set_opacity(0.0);

    let entry = gtk::Entry::new();
    entry.add_css_class("inline-rename-entry");
    entry.set_alignment(0.5);
    entry.set_text(&label.text());
    card.append(&entry);
    root_ov.add_overlay(&card);

    // Smooth appear fade-in
    let card_anim = card.clone();
    glib::idle_add_local_once(move || {
        card_anim.set_opacity(1.0);
    });
    entry.grab_focus();
    entry.select_region(0, -1);

    let label_c = label.clone();
    let card_c = card.clone();
    let root_c = root_ov.clone();
    let nb_c = notebook.clone();
    entry.connect_activate(move |e| {
        let t = e.text();
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            label_c.set_text(trimmed);
        }
        root_c.remove_overlay(&card_c);
        if let Some(p) = nb_c.current_page().and_then(|i| nb_c.nth_page(Some(i))) {
            if let Some(term) = find_terminal_in_widget(&p) {
                term.grab_focus();
            }
        }
    });

    let key = gtk::EventControllerKey::new();
    let card_k = card.clone();
    let root_k = root_ov.clone();
    let nb_k = notebook.clone();
    key.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            root_k.remove_overlay(&card_k);
            if let Some(p) = nb_k.current_page().and_then(|i| nb_k.nth_page(Some(i))) {
                if let Some(term) = find_terminal_in_widget(&p) {
                    term.grab_focus();
                }
            }
            return gtk::glib::Propagation::Stop;
        }
        gtk::glib::Propagation::Proceed
    });
    entry.add_controller(key);
}

fn apply_tab_color_class(tab_widget: &gtk::Widget, color_rgb: Option<u32>) {
    for cls in [
        "tab-color-blue",
        "tab-color-purple",
        "tab-color-pink",
        "tab-color-red",
        "tab-color-orange",
        "tab-color-yellow",
        "tab-color-green",
        "tab-color-teal",
    ] {
        tab_widget.remove_css_class(cls);
    }
    let cls = match color_rgb {
        Some(0x0A84FF) => Some("tab-color-blue"),
        Some(0xBF5AF2) => Some("tab-color-purple"),
        Some(0xFF375F) => Some("tab-color-pink"),
        Some(0xFF453A) => Some("tab-color-red"),
        Some(0xFF9F0A) => Some("tab-color-orange"),
        Some(0xFFD60A) => Some("tab-color-yellow"),
        Some(0x30D158) => Some("tab-color-green"),
        Some(0x5AC8FA) => Some("tab-color-teal"),
        _ => None,
    };
    if let Some(c) = cls {
        tab_widget.add_css_class(c);
    }
}

/// Dispatches runtime `termilyon tab / split / rename / send / close` CLI commands on Linux.
pub fn dispatch_linux_ipc(cmd: crate::ipc::IpcCommand) {
    let ui = ROOT_UIS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|u| u.overlay.root().is_some());
        list.last().cloned()
    });
    let Some(ui) = ui else { return };

    match cmd {
        crate::ipc::IpcCommand::Tab { title, color, cmd, .. } => {
            with_app_context(|cfg, counter| {
                let term = create_tab(&ui.notebook, cfg, counter);
                if let Some(page) = ui.notebook.current_page().and_then(|i| ui.notebook.nth_page(Some(i))) {
                    if let Some(tab_w) = ui.notebook.tab_label(&page) {
                        if let Some(t) = title {
                            if let Some(lbl) = tab_w.first_child().and_then(|w| w.downcast::<gtk::Label>().ok()) {
                                lbl.set_text(&t);
                            }
                        }
                        if color.is_some() {
                            apply_tab_color_class(&tab_w, color);
                        }
                    }
                }
                if let Some(c) = cmd {
                    let line = format!("{c}\n");
                    glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
                        term.feed_child(line.as_bytes());
                    });
                }
            });
        }
        crate::ipc::IpcCommand::Split { dir, cmd, .. } => {
            let Some(page) = ui.notebook.current_page().and_then(|i| ui.notebook.nth_page(Some(i))) else {
                return;
            };
            let mut panes = Vec::new();
            collect_panes(&page, &mut panes);
            let target = panes
                .iter()
                .find(|p| find_terminal_in_widget(p.upcast_ref()).is_some_and(|t| t.has_focus()))
                .or_else(|| panes.first())
                .cloned();
            if let Some(ov) = target {
                let (orient, new_first) = match dir {
                    crate::ipc::IpcSplitDir::Right => (gtk::Orientation::Horizontal, false),
                    crate::ipc::IpcSplitDir::Left => (gtk::Orientation::Horizontal, true),
                    crate::ipc::IpcSplitDir::Down => (gtk::Orientation::Vertical, false),
                    crate::ipc::IpcSplitDir::Up => (gtk::Orientation::Vertical, true),
                };
                split_pane_direction(&ov, orient, new_first);
                if let Some(c) = cmd {
                    let nb_c = ui.notebook.clone();
                    let line = format!("{c}\n");
                    glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
                        if let Some(p) = nb_c.current_page().and_then(|i| nb_c.nth_page(Some(i))) {
                            let mut ps = Vec::new();
                            collect_panes(&p, &mut ps);
                            if let Some(t) = ps.iter().rev().find_map(|o| find_terminal_in_widget(o.upcast_ref())) {
                                t.feed_child(line.as_bytes());
                            }
                        }
                    });
                }
            }
        }
        crate::ipc::IpcCommand::Rename { title, color } => {
            if let Some(page) = ui.notebook.current_page().and_then(|i| ui.notebook.nth_page(Some(i))) {
                if let Some(tab_w) = ui.notebook.tab_label(&page) {
                    if let Some(t) = title {
                        if let Some(lbl) = tab_w.first_child().and_then(|w| w.downcast::<gtk::Label>().ok()) {
                            lbl.set_text(&t);
                        }
                    }
                    if let Some(c) = color {
                        apply_tab_color_class(&tab_w, if c == 0 { None } else { Some(c) });
                    }
                }
            }
        }
        crate::ipc::IpcCommand::Send { text, .. } => {
            if let Some(page) = ui.notebook.current_page().and_then(|i| ui.notebook.nth_page(Some(i))) {
                if let Some(term) = find_terminal_in_widget(&page) {
                    term.feed_child(text.as_bytes());
                }
            }
        }
        crate::ipc::IpcCommand::Close { .. } => {
            with_app_context(|cfg, counter| close_current_tab(&ui.notebook, cfg, counter));
        }
    }
}

/// Wraps a terminal's ScrolledWindow in a `gtk::Overlay` with the 10% opacity top-center
/// position dash (`16px` below top edge), read-only badge, and right-click menu.
pub fn wrap_terminal_pane(scrolled: &gtk::ScrolledWindow, terminal: &Terminal) -> gtk::Overlay {
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("terminal-pane");
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    overlay.set_child(Some(scrolled));

    let dash = gtk::Button::new();
    dash.add_css_class("pane-position-dash");
    dash.set_halign(gtk::Align::Center);
    dash.set_valign(gtk::Align::Start);
    dash.set_focusable(false);
    dash.set_visible(true);
    dash.set_opacity(0.0);
    dash.set_cursor_from_name(Some("grab"));
    dash.set_tooltip_text(Some(
        "Drag to tile/unsplit/detach • Click for options",
    ));
    overlay.add_overlay(&dash);

    let ro_badge = gtk::Label::new(Some("Read-Only"));
    ro_badge.add_css_class("pane-readonly-badge");
    ro_badge.set_halign(gtk::Align::End);
    ro_badge.set_valign(gtk::Align::Start);
    ro_badge.set_can_target(false);
    ro_badge.set_visible(false);
    overlay.add_overlay(&ro_badge);

    attach_dash_drag_and_click(&dash, &overlay, terminal);
    attach_right_click_menu(terminal, &overlay);
    overlay
}

fn attach_dash_drag_and_click(dash: &gtk::Button, overlay: &gtk::Overlay, terminal: &Terminal) {
    let term_click = terminal.clone();
    let ov_click = overlay.clone();
    dash.connect_clicked(move |btn| {
        term_click.grab_focus();
        show_position_popover(btn.upcast_ref(), &ov_click, &term_click);
    });
}

fn is_ancestor(ancestor: &gtk::Widget, descendant: &gtk::Widget) -> bool {
    let mut cur = Some(descendant.clone());
    while let Some(node) = cur {
        if &node == ancestor {
            return true;
        }
        cur = node.parent();
    }
    false
}

/// Detaches a split pane from its parent `gtk::Paned` and appends it as a brand-new tab.
fn unsplit_pane_to_new_tab(notebook: &gtk::Notebook, source: &gtk::Overlay) -> bool {
    let Some(parent) = source.parent() else { return false };
    let Ok(paned) = parent.downcast::<gtk::Paned>() else {
        return false;
    };

    collapse_paned(paned, source);

    let mut created = false;
    with_app_context(|cfg, counter| {
        append_tab(notebook, cfg, counter, source.upcast_ref());
        created = true;
    });

    if created {
        sync_dynamic_tab_bar(notebook);
        if let Some(term) = find_terminal_in_widget(source.upcast_ref()) {
            term.grab_focus();
        }
    }
    created
}

/// Moves an entire tab's root widget out of the notebook and tiles it vertically or horizontally
/// against `target` pane with a cubic-bezier open animation, removing the now-empty source tab.
fn tile_tab_into_pane(
    src_page: &gtk::Widget,
    target: &gtk::Overlay,
    orientation: gtk::Orientation,
    source_first: bool,
) -> bool {
    let Some(nb) = find_parent_notebook(target.upcast_ref()) else { return false };
    let Some(src_page_num) = nb.page_num(src_page) else { return false };
    let Ok(src_box) = src_page.clone().downcast::<gtk::Box>() else { return false };
    let Some(src_child) = src_box.first_child() else { return false };

    src_box.remove(&src_child);
    nb.remove_page(Some(src_page_num));

    let new_paned = new_split(orientation);
    let target_widget: gtk::Widget = target.clone().upcast();
    replace_widget_in_parent(&target_widget, new_paned.upcast_ref());

    if source_first {
        new_paned.set_start_child(Some(&src_child));
        new_paned.set_end_child(Some(&target_widget));
    } else {
        new_paned.set_start_child(Some(&target_widget));
        new_paned.set_end_child(Some(&src_child));
    }
    animate_new_split_open(&new_paned, source_first);

    if let Some(target_page_root) = find_notebook_page_root(&nb, target.upcast_ref()) {
        if let Some(page_num) = nb.page_num(&target_page_root) {
            nb.set_current_page(Some(page_num));
        }
    }
    sync_dynamic_tab_bar(&nb);
    if let Some(term) = find_terminal_in_widget(&src_child) {
        term.grab_focus();
    }
    true
}

fn find_notebook_page_root(notebook: &gtk::Notebook, widget: &gtk::Widget) -> Option<gtk::Widget> {
    let n = notebook.n_pages();
    for i in 0..n {
        if let Some(page) = notebook.nth_page(Some(i)) {
            if is_ancestor(&page, widget) {
                return Some(page);
            }
        }
    }
    None
}

fn move_pane_to_edge(
    source: &gtk::Overlay,
    target: &gtk::Overlay,
    orientation: gtk::Orientation,
    source_first: bool,
) {
    let Some(parent) = source.parent() else { return };
    let Ok(paned) = parent.downcast::<gtk::Paned>() else {
        return;
    };

    collapse_paned(paned, source);

    let new_paned = new_split(orientation);
    let target_widget: gtk::Widget = target.clone().upcast();
    let source_widget: gtk::Widget = source.clone().upcast();
    replace_widget_in_parent(&target_widget, new_paned.upcast_ref());

    if source_first {
        new_paned.set_start_child(Some(&source_widget));
        new_paned.set_end_child(Some(&target_widget));
    } else {
        new_paned.set_start_child(Some(&target_widget));
        new_paned.set_end_child(Some(&source_widget));
    }
    animate_new_split_open(&new_paned, source_first);
}

fn attach_right_click_menu(terminal: &Terminal, overlay: &gtk::Overlay) {
    let click = gtk::GestureClick::new();
    click.set_button(3);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);

    let term_clone = terminal.clone();
    let overlay_clone = overlay.clone();
    click.connect_pressed(move |gesture, _, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        term_clone.grab_focus();
        show_instant_context_menu(&overlay_clone, &term_clone, x, y);
    });

    terminal.add_controller(click);
}

fn make_popover(parent: &gtk::Widget) -> (gtk::Popover, gtk::Box) {
    let popover = gtk::Popover::new();
    popover.add_css_class("apple-menu");
    popover.set_has_arrow(false);
    popover.set_autohide(true);
    popover.set_parent(parent);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 1);
    vbox.set_size_request(196, -1);
    popover.set_child(Some(&vbox));

    popover.connect_closed(|p| {
        p.unparent();
    });

    (popover, vbox)
}

fn add_menu_item<F: Fn() + 'static>(
    vbox: &gtk::Box,
    popover: &gtk::Popover,
    label: &str,
    enabled: bool,
    danger: bool,
    on_click: F,
) {
    add_icon_menu_item(vbox, popover, "", label, enabled, danger, on_click);
}

fn add_icon_menu_item<F: Fn() + 'static>(
    vbox: &gtk::Box,
    popover: &gtk::Popover,
    icon_name: &str,
    label: &str,
    enabled: bool,
    danger: bool,
    on_click: F,
) {
    let btn = gtk::Button::new();
    btn.add_css_class("apple-menu-item");
    if danger {
        btn.add_css_class("apple-menu-danger");
    }
    btn.set_sensitive(enabled);
    btn.set_focusable(false);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    if !icon_name.is_empty() {
        let ic = gtk::Image::from_icon_name(icon_name);
        ic.set_pixel_size(14);
        ic.add_css_class("apple-menu-icon");
        row.append(&ic);
    }
    let lbl = gtk::Label::new(Some(label));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    row.append(&lbl);
    btn.set_child(Some(&row));

    let pop = popover.clone();
    btn.connect_clicked(move |_| {
        pop.popdown();
        on_click();
    });

    vbox.append(&btn);
}

fn split_pane_direction(
    overlay: &gtk::Overlay,
    orientation: gtk::Orientation,
    new_first: bool,
) {
    let Some(nb) = find_parent_notebook(overlay.upcast_ref()) else { return };
    let active_cwd = find_terminal_in_widget(overlay.upcast_ref()).and_then(|t| terminal_cwd(&t));

    with_app_context(|cfg, _| {
        let new_term = create_terminal_widget(&cfg.borrow(), active_cwd);
        let paned = new_split(orientation);
        let existing_w: gtk::Widget = overlay.clone().upcast();
        let new_w: gtk::Widget = new_term.scrolled.clone().upcast();
        replace_widget_in_parent(&existing_w, paned.upcast_ref());
        if new_first {
            paned.set_start_child(Some(&new_w));
            paned.set_end_child(Some(&existing_w));
        } else {
            paned.set_start_child(Some(&existing_w));
            paned.set_end_child(Some(&new_w));
        }
        animate_new_split_open(&paned, new_first);
        new_term.terminal.grab_focus();
        attach_font_scroll_handler(&new_term.terminal, cfg);
    });
    sync_dynamic_tab_bar(&nb);
}

fn set_readonly_badge(overlay: &gtk::Overlay, locked: bool) {
    let mut child = overlay.first_child();
    while let Some(node) = child {
        if node.has_css_class("pane-readonly-badge") {
            node.set_visible(locked);
            return;
        }
        child = node.next_sibling();
    }
}

fn show_pane_info_popover(overlay: &gtk::Overlay, terminal: &Terminal) {
    let (popover, vbox) = make_popover(overlay.upcast_ref());
    popover.set_pointing_to(Some(&gdk::Rectangle::new(
        (overlay.width() / 2).max(1),
        32,
        1,
        1,
    )));
    vbox.set_size_request(280, -1);

    add_menu_header(&vbox, "Terminal Pane Info");
    add_menu_sep(&vbox);

    let tty = terminal_tty_name(terminal).unwrap_or_else(|| "—".to_string());
    let cwd = terminal_cwd(terminal).unwrap_or_else(|| "—".to_string());
    let grid = format!("{} × {}", terminal.column_count(), terminal.row_count());
    let font = terminal
        .font()
        .map(|f| f.to_str().to_string())
        .unwrap_or_else(|| "Default".to_string());
    let mode = if terminal.is_input_enabled() {
        "Interactive"
    } else {
        "Read-Only (Locked)"
    };

    for (k, v) in [
        ("TTY", tty),
        ("Directory", cwd),
        ("Grid", grid),
        ("Font", font),
        ("Input", mode.to_string()),
    ] {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_margin_start(8);
        row.set_margin_end(8);
        row.set_margin_top(3);
        row.set_margin_bottom(3);

        let kl = gtk::Label::new(Some(k));
        kl.add_css_class("pane-info-key");
        kl.set_xalign(0.0);

        let vl = gtk::Label::new(Some(&v));
        vl.add_css_class("pane-info-val");
        vl.set_xalign(0.0);
        vl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        vl.set_hexpand(true);

        row.append(&kl);
        row.append(&vl);
        vbox.append(&row);
    }

    popover.popup();
}

fn add_menu_sep(vbox: &gtk::Box) {
    let sep = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    sep.add_css_class("apple-menu-sep");
    vbox.append(&sep);
}

fn add_menu_header(vbox: &gtk::Box, text: &str) {
    let lbl = gtk::Label::new(Some(text));
    lbl.set_xalign(0.0);
    lbl.add_css_class("apple-menu-header");
    vbox.append(&lbl);
}

fn swap_with_sibling_split(overlay: &gtk::Overlay) -> bool {
    let Some(parent) = overlay.parent() else { return false };
    let Ok(paned) = parent.downcast::<gtk::Paned>() else { return false };
    let Some(start) = paned.start_child() else { return false };
    let Some(end) = paned.end_child() else { return false };
    let pos = paned.position();
    paned.set_start_child(None::<&gtk::Widget>);
    paned.set_end_child(None::<&gtk::Widget>);
    paned.set_start_child(Some(&end));
    paned.set_end_child(Some(&start));
    paned.set_position(pos);
    true
}

fn reorder_current_tab(notebook: &gtk::Notebook, delta: i32) {
    let Some(cur) = notebook.current_page() else { return };
    let n = notebook.n_pages();
    if n <= 1 {
        return;
    }
    let next = (cur as i32 + delta).clamp(0, (n - 1) as i32);
    if next as u32 == cur {
        return;
    }
    if let Some(page) = notebook.nth_page(Some(cur)) {
        notebook.reorder_child(&page, Some(next as u32));
        notebook.set_current_page(Some(next as u32));
    }
}

fn show_context_popover(overlay: &gtk::Overlay, terminal: &Terminal, x: f64, y: f64) {
    let (popover, vbox) = make_popover(overlay.upcast_ref());
    popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    vbox.set_size_request(214, -1);

    let has_sel = terminal.has_selection();
    let is_locked = !terminal.is_input_enabled();
    let in_split = overlay
        .parent()
        .is_some_and(|p| p.downcast::<gtk::Paned>().is_ok());

    let notebook = find_parent_notebook(overlay.upcast_ref());
    let n_tabs = notebook.as_ref().map(|n| n.n_pages()).unwrap_or(1);

    if has_sel {
        let t_copy = terminal.clone();
        add_icon_menu_item(&vbox, &popover, "edit-copy-symbolic", "Copy", true, false, move || {
            t_copy.copy_clipboard_format(Format::Text);
        });
    }
    let t_paste = terminal.clone();
    add_icon_menu_item(&vbox, &popover, "edit-paste-symbolic", "Paste", !is_locked, false, move || {
        t_paste.paste_clipboard();
    });

    add_menu_sep(&vbox);

    let ov_sr = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "pan-end-symbolic", "Split Right", true, false, move || {
        split_pane_direction(&ov_sr, gtk::Orientation::Horizontal, false);
    });
    let ov_sl = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "pan-start-symbolic", "Split Left", true, false, move || {
        split_pane_direction(&ov_sl, gtk::Orientation::Horizontal, true);
    });
    let ov_sd = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "pan-down-symbolic", "Split Down", true, false, move || {
        split_pane_direction(&ov_sd, gtk::Orientation::Vertical, false);
    });
    let ov_su = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "pan-up-symbolic", "Split Up", true, false, move || {
        split_pane_direction(&ov_su, gtk::Orientation::Vertical, true);
    });

    if in_split {
        add_menu_sep(&vbox);
        let ov_un = overlay.clone();
        add_icon_menu_item(&vbox, &popover, "window-new-symbolic", "Detach to Tab", true, false, move || {
            if let Some(nb) = find_parent_notebook(ov_un.upcast_ref()) {
                unsplit_pane_to_new_tab(&nb, &ov_un);
            }
        });
        let ov_cl = overlay.clone();
        add_icon_menu_item(&vbox, &popover, "window-close-symbolic", "Close Split", true, true, move || {
            if let (Some(win), Some(nb)) = (
                find_root_window(ov_cl.upcast_ref()),
                find_parent_notebook(ov_cl.upcast_ref()),
            ) {
                close_scrolled_widget(&win, &nb, &ov_cl);
                sync_dynamic_tab_bar(&nb);
            }
        });
    }

    add_menu_sep(&vbox);

    let t_rst = terminal.clone();
    add_icon_menu_item(&vbox, &popover, "view-refresh-symbolic", "Clear & Reset", true, false, move || {
        t_rst.reset(true, true);
    });
    let t_ro = terminal.clone();
    let ov_ro = overlay.clone();
    let ro_label = if is_locked {
        "Unlock Input"
    } else {
        "Lock Input (Read-Only)"
    };
    let ro_icon = if is_locked {
        "changes-allow-symbolic"
    } else {
        "changes-prevent-symbolic"
    };
    add_icon_menu_item(&vbox, &popover, ro_icon, ro_label, true, false, move || {
        let next_enabled = !t_ro.is_input_enabled();
        t_ro.set_input_enabled(next_enabled);
        set_readonly_badge(&ov_ro, !next_enabled);
    });
    let t_info = terminal.clone();
    let ov_info = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "dialog-information-symbolic", "Pane Info…", true, false, move || {
        show_pane_info_popover(&ov_info, &t_info);
    });

    add_menu_sep(&vbox);

    let ov_nt = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "tab-new-symbolic", "New Tab", true, false, move || {
        if let Some(nb) = find_parent_notebook(ov_nt.upcast_ref()) {
            with_app_context(|cfg, counter| {
                create_tab(&nb, cfg, counter);
            });
        }
    });
    let ov_rn = overlay.clone();
    add_icon_menu_item(&vbox, &popover, "document-edit-symbolic", "Rename Tab…", true, false, move || {
        if let (Some(win), Some(nb)) = (
            find_root_window(ov_rn.upcast_ref()),
            find_parent_notebook(ov_rn.upcast_ref()),
        ) {
            if let Ok(app_win) = win.downcast::<gtk::ApplicationWindow>() {
                rename_current_tab(&app_win, &nb);
            }
        }
    });
    if n_tabs > 1 {
        let ov_ct = overlay.clone();
        add_icon_menu_item(&vbox, &popover, "window-close-symbolic", "Close Tab", true, true, move || {
            if let Some(nb) = find_parent_notebook(ov_ct.upcast_ref()) {
                with_app_context(|cfg, counter| close_current_tab(&nb, cfg, counter));
            }
        });
    }

    popover.popup();
}

fn show_position_popover(anchor: &gtk::Widget, overlay: &gtk::Overlay, terminal: &Terminal) {
    let (popover, vbox) = make_popover(anchor);
    popover.set_position(gtk::PositionType::Bottom);

    let notebook = find_parent_notebook(overlay.upcast_ref());
    let n_tabs = notebook.as_ref().map(|n| n.n_pages()).unwrap_or(1);
    let cur_tab = notebook.as_ref().and_then(|n| n.current_page()).unwrap_or(0);
    let in_split = overlay
        .parent()
        .is_some_and(|p| p.downcast::<gtk::Paned>().is_ok());

    add_menu_header(&vbox, "Tab Position");

    let ov_ml = overlay.clone();
    add_menu_item(&vbox, &popover, "Move Tab Left", cur_tab > 0, false, move || {
        if let Some(nb) = find_parent_notebook(ov_ml.upcast_ref()) {
            reorder_current_tab(&nb, -1);
        }
    });
    let ov_mr = overlay.clone();
    add_menu_item(
        &vbox,
        &popover,
        "Move Tab Right",
        cur_tab + 1 < n_tabs,
        false,
        move || {
            if let Some(nb) = find_parent_notebook(ov_mr.upcast_ref()) {
                reorder_current_tab(&nb, 1);
            }
        },
    );

    if in_split || n_tabs > 1 {
        add_menu_sep(&vbox);
        add_menu_header(&vbox, "Pane Placement");
    }

    if in_split {
        let ov_sw = overlay.clone();
        let t_sw = terminal.clone();
        add_menu_item(&vbox, &popover, "Swap Split Position", true, false, move || {
            swap_with_sibling_split(&ov_sw);
            t_sw.grab_focus();
        });

        let ov_nt = overlay.clone();
        add_menu_item(&vbox, &popover, "Unsplit to New Tab", true, false, move || {
            if let Some(nb) = find_parent_notebook(ov_nt.upcast_ref()) {
                unsplit_pane_to_new_tab(&nb, &ov_nt);
            }
        });
    }

    if n_tabs > 1 {
        for idx in 0..n_tabs.min(9) {
            if idx == cur_tab {
                continue;
            }
            let ov_mv = overlay.clone();
            let title = format!("Move Pane to Tab {}", idx + 1);
            add_menu_item(&vbox, &popover, &title, true, false, move || {
                if let (Some(win), Some(nb)) = (
                    find_root_window(ov_mv.upcast_ref()),
                    find_parent_notebook(ov_mv.upcast_ref()),
                ) {
                    with_app_context(|cfg, counter| {
                        move_focused_panel_to_tab(&win, &nb, cfg, counter, idx);
                    });
                    refresh_split_tab_indicators(&nb);
                }
            });
        }
    }

    add_menu_sep(&vbox);
    let ov_new = overlay.clone();
    add_menu_item(&vbox, &popover, "New Tab", true, false, move || {
        if let Some(nb) = find_parent_notebook(ov_new.upcast_ref()) {
            with_app_context(|cfg, counter| {
                create_tab(&nb, cfg, counter);
            });
        }
    });

    let _ = find_scrolled_ancestor(terminal.upcast_ref());

    popover.popup();
}
