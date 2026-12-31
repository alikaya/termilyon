// Sekme çubuğu: sekme menüsü, yerinde adlandırma, panel düğmeleri, önizleme ve
// ayarların [look] bölümündeki isteğe bağlı görünüm.
// Fikir: Desp4le, https://github.com/alikaya/termilyon/pull/1

use std::cell::{Cell, RefCell};
use std::time::Duration;

use gtk4 as gtk;
use gtk::glib;
use vte4::Format;
use vte4::prelude::*;

use crate::drag::{self, Source};
use crate::panels;
use crate::session;
use crate::tab_color;
use crate::ui::{self, Ui};

pub const CSS: &str = "\
    .terminal-tabs.capsules > header tab { border-radius: 999px; margin: 4px 3px; padding: 1px 10px; border: none; }\
    .terminal-tabs.animated > header tab { transition: background-color 160ms ease-out; }\
    .terminal-tabs.dim-inactive paned scrolledwindow { transition: opacity 120ms ease-out; }\
    .terminal-tabs.dim-inactive paned scrolledwindow.panel-inactive { opacity: 0.6; }\
    .panel-chip { border-radius: 6px; padding: 0 2px 0 8px; background-color: alpha(#808080, 0.22); }\
    .panel-chip:hover { background-color: alpha(#808080, 0.4); }\
    .panel-chip button { min-width: 18px; min-height: 18px; padding: 0; }\
    .tab-preview { background-color: @theme_bg_color; color: @theme_fg_color; border-radius: 10px; \
      border: 1px solid alpha(#808080, 0.5); padding: 10px; }\
    .tab-preview .output { font-family: monospace; font-size: 8pt; }";

const PREVIEW_DELAY: Duration = Duration::from_millis(350);
const PREVIEW_PANELS: usize = 4;
const PREVIEW_LINES: usize = 8;
const PREVIEW_WIDTH: i32 = 64;

pub fn header(notebook: &gtk::Notebook) -> Option<gtk::Widget> {
    let mut child = notebook.first_child();
    while let Some(widget) = child {
        if widget.css_name() == "header" {
            return Some(widget);
        }
        child = widget.next_sibling();
    }
    None
}

// ── Sekme ──────────────────────────────────────────────────────────────────

// Yeni eklenen sekmenin fare işlemleri.
pub fn attach(notebook: &gtk::Notebook, page: &gtk::Widget) {
    let Some(shell) = notebook.tab_label(page).and_then(|label| label.parent()) else { return };
    tab_color::attach_menu(notebook, page);

    let weak = page.downgrade();
    drag::attach(&shell, move || weak.upgrade().map(Source::Tab));

    let middle = gtk::GestureClick::new();
    middle.set_button(gtk::gdk::BUTTON_MIDDLE);
    let weak = page.downgrade();
    middle.connect_released(move |_, _, _, _| {
        let Some(page) = weak.upgrade() else { return };
        let Some(ui) = ui::of(&page) else { return };
        if ui.config.borrow().look.middle_click_close {
            glib::idle_add_local_once(move || crate::close_tab(&ui.notebook, &ui.config, &ui.counter, &page));
        }
    });
    shell.add_controller(middle);

    let motion = gtk::EventControllerMotion::new();
    let weak = page.downgrade();
    motion.connect_enter(move |_, _, _| {
        if let Some(page) = weak.upgrade() {
            schedule_preview(&page);
        }
    });
    motion.connect_leave(|_| hide_preview());
    shell.add_controller(motion);
}

// Sekme menüsünde renklerin altındaki işlemler.
pub fn append_actions(
    menu: &gtk::Box,
    popover: &gtk::Popover,
    notebook: &gtk::Notebook,
    page: &gtk::Widget,
) {
    let index = notebook.page_num(page).unwrap_or(0);
    let last = notebook.n_pages().saturating_sub(1);
    let actions: [(&str, bool, fn(&Ui, &gtk::Widget)); 5] = [
        ("Rename", true, rename),
        ("Move Left", index > 0, |ui, page| shift(ui, page, -1)),
        ("Move Right", index < last, |ui, page| shift(ui, page, 1)),
        ("Move to New Window", last > 0, panels::move_tab_to_new_window),
        ("Close", true, |ui, page| crate::close_tab(&ui.notebook, &ui.config, &ui.counter, page)),
    ];
    for (label, enabled, run) in actions {
        let button = gtk::Button::with_label(label);
        button.add_css_class("flat");
        button.set_sensitive(enabled);
        if let Some(label) = button.child().and_downcast::<gtk::Label>() {
            label.set_xalign(0.0);
        }
        let popover = popover.downgrade();
        let page = page.downgrade();
        button.connect_clicked(move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
            let page = page.clone();
            glib::idle_add_local_once(move || {
                if let Some(page) = page.upgrade() {
                    if let Some(ui) = ui::of(&page) {
                        run(&ui, &page);
                    }
                }
            });
        });
        menu.append(&button);
    }
}

fn shift(ui: &Ui, page: &gtk::Widget, by: i32) {
    let Some(index) = ui.notebook.page_num(page) else { return };
    if let Some(target) = index.checked_add_signed(by).filter(|target| *target < ui.notebook.n_pages()) {
        ui.notebook.reorder_child(page, Some(target));
    }
}

// Sekmenin üzerinde açılan küçük alanda adlandırma. Enter uygular, Esc vazgeçer.
pub fn rename(ui: &Ui, page: &gtk::Widget) {
    let Some(tab) = ui.notebook.tab_label(page) else { return };
    let Some(label) = crate::find_tab_label(&tab) else { return };
    let entry = gtk::Entry::new();
    entry.set_text(&label.text());
    entry.set_width_chars(24);
    let popover = gtk::Popover::new();
    popover.set_child(Some(&entry));
    if tab.is_mapped() {
        popover.set_parent(&tab);
    } else {
        // Sekme çubuğu gizli
        popover.set_parent(&ui.overlay);
        popover.set_has_arrow(false);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(ui.overlay.width() / 2, 0, 1, 1)));
    }
    {
        let popover = popover.downgrade();
        entry.connect_activate(move |entry| {
            let text = entry.text();
            if !text.trim().is_empty() {
                label.set_text(text.trim());
            }
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
        });
    }
    let page = page.downgrade();
    popover.connect_closed(move |popover| {
        let popover = popover.clone();
        let page = page.clone();
        glib::idle_add_local_once(move || {
            popover.unparent();
            if let Some(page) = page.upgrade() {
                if let Some(ui) = ui::of(&page) {
                    if let Some(index) = ui.notebook.page_num(&page) {
                        crate::focus_last_active_in_page(&ui.notebook, index);
                    }
                }
            }
        });
    });
    popover.popup();
    entry.grab_focus();
}

// ── Görünüm ────────────────────────────────────────────────────────────────

// Sekme çubuğunu ayarlarla ve panellerin son durumuyla eşitler.
pub fn refresh(ui: &Ui) {
    if drag::is_active() {
        return;
    }
    let look = ui.config.borrow().look.clone();
    ui.notebook.set_show_tabs(!look.autohide_tab_bar || ui.notebook.n_pages() > 1);
    for (class, enabled) in [
        ("capsules", look.capsule_tabs),
        ("dim-inactive", look.dim_inactive_panels),
        ("animated", look.animations),
    ] {
        if enabled {
            ui.notebook.add_css_class(class);
        } else {
            ui.notebook.remove_css_class(class);
        }
    }
    for index in 0..ui.notebook.n_pages() {
        if let Some(page) = ui.notebook.nth_page(Some(index)) {
            refresh_chips(ui, &page, look.panel_buttons);
        }
    }
}

fn find_chips(tab: &gtk::Box) -> Option<gtk::Widget> {
    let mut child = tab.first_child();
    while let Some(widget) = child {
        if widget.has_css_class("panel-chips") {
            return Some(widget);
        }
        child = widget.next_sibling();
    }
    None
}

fn refresh_chips(ui: &Ui, page: &gtk::Widget, enabled: bool) {
    let Some(tab) = ui.notebook.tab_label(page).and_downcast::<gtk::Box>() else { return };
    let panels = if enabled { panels::panels_in(page) } else { Vec::new() };
    let old = find_chips(&tab);
    if panels.len() < 2 {
        if let Some(old) = old {
            tab.remove(&old);
        }
        return;
    }
    let titles: Vec<String> = panels.iter().map(chip_title).collect();
    // Değişmeyen düğmeler yeniden kurulmaz; fare altındaki düğme kaybolmasın.
    let state = panels
        .iter()
        .zip(&titles)
        .map(|(panel, title)| format!("{:p} {title}", panel.as_ptr()))
        .collect::<Vec<_>>()
        .join("|");
    if let Some(old) = old {
        if old.widget_name() == state {
            return;
        }
        tab.remove(&old);
    }
    let chips = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    chips.add_css_class("panel-chips");
    chips.set_widget_name(&state);
    for (panel, title) in panels.iter().zip(&titles) {
        chips.append(&chip(panel, title));
    }
    let label = crate::find_tab_label(tab.upcast_ref());
    tab.insert_child_after(&chips, label.as_ref());
}

fn chip_title(panel: &gtk::ScrolledWindow) -> String {
    let Some(terminal) = panels::terminal_of(panel) else { return String::new() };
    let (folder, program) = session::panel_summary(&terminal);
    if program.is_empty() {
        folder.rsplit('/').next().unwrap_or(&folder).to_string()
    } else {
        program
    }
}

fn chip(panel: &gtk::ScrolledWindow, title: &str) -> gtk::Box {
    let chip = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    chip.add_css_class("panel-chip");
    chip.set_valign(gtk::Align::Center);
    let label = gtk::Label::new(Some(title));
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_width_chars(title.chars().count().min(14) as i32);
    label.set_max_width_chars(14);
    chip.append(&label);

    let close = gtk::Button::from_icon_name("window-close-symbolic");
    close.set_focusable(false);
    close.add_css_class("flat");
    close.set_tooltip_text(Some("Close panel"));
    let weak = panel.downgrade();
    close.connect_clicked(move |_| {
        let weak = weak.clone();
        glib::idle_add_local_once(move || {
            if let Some(panel) = weak.upgrade() {
                if let Some(ui) = ui::of(&panel) {
                    panels::close(&ui, &panel);
                }
            }
        });
    });
    chip.append(&close);

    let click = gtk::GestureClick::new();
    let weak = panel.downgrade();
    click.connect_released(move |_, _, _, _| {
        let Some(panel) = weak.upgrade() else { return };
        let Some(ui) = ui::of(&panel) else { return };
        if let Some(page) = panels::page_of(&ui.notebook, &panel) {
            ui.notebook.set_current_page(ui.notebook.page_num(&page));
        }
        if let Some(terminal) = panels::terminal_of(&panel) {
            terminal.grab_focus();
        }
    });
    chip.add_controller(click);

    let weak = panel.downgrade();
    drag::attach(&chip, move || weak.upgrade().map(Source::Panel));
    chip
}

// Odaktaki panelin sekmesinde öbür panelleri işaretler; görünüm CSS'tedir.
pub fn mark_active_panel(terminal: &vte4::Terminal) {
    let Some(active) = panels::panel_of(terminal) else { return };
    let Some(page) = ui::of(terminal).and_then(|ui| panels::page_of(&ui.notebook, terminal)) else { return };
    for panel in panels::panels_in(&page) {
        if panel == active {
            panel.remove_css_class("panel-inactive");
        } else {
            panel.add_css_class("panel-inactive");
        }
    }
}

// ── Önizleme ───────────────────────────────────────────────────────────────

thread_local! {
    static PREVIEW_TURN: Cell<u32> = const { Cell::new(0) };
    static PREVIEW: RefCell<Option<(gtk::Overlay, gtk::Box)>> = const { RefCell::new(None) };
}

pub fn hide_preview() {
    PREVIEW_TURN.set(PREVIEW_TURN.get().wrapping_add(1));
    let shown = PREVIEW.with_borrow_mut(Option::take);
    if let Some((overlay, card)) = shown {
        overlay.remove_overlay(&card);
    }
}

fn schedule_preview(page: &gtk::Widget) {
    hide_preview();
    let turn = PREVIEW_TURN.get();
    let page = page.downgrade();
    glib::timeout_add_local_once(PREVIEW_DELAY, move || {
        if PREVIEW_TURN.get() != turn || drag::is_active() {
            return;
        }
        let Some(page) = page.upgrade() else { return };
        let Some(ui) = ui::of(&page) else { return };
        // Açık sekme zaten görünüyor.
        if ui.config.borrow().look.tab_preview && ui.notebook.page_num(&page) != ui.notebook.current_page() {
            show_preview(&ui, &page);
        }
    });
}

fn show_preview(ui: &Ui, page: &gtk::Widget) {
    let Some(tab) = ui.notebook.tab_label(page) else { return };
    let Some(bounds) = tab.compute_bounds(&ui.overlay) else { return };
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("tab-preview");
    card.set_can_target(false);
    let panels = panels::panels_in(page);
    for terminal in panels.iter().take(PREVIEW_PANELS).filter_map(panels::terminal_of) {
        let (folder, program) = session::panel_summary(&terminal);
        let title = if program.is_empty() { folder } else { format!("{program} · {folder}") };
        let title = gtk::Label::new(Some(&title));
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_max_width_chars(PREVIEW_WIDTH);
        title.add_css_class("heading");
        card.append(&title);
        let text = terminal.text_format(Format::Text).unwrap_or_default();
        let output = gtk::Label::new(Some(&last_lines(&text, PREVIEW_LINES)));
        output.set_xalign(0.0);
        output.set_ellipsize(gtk::pango::EllipsizeMode::End);
        output.set_width_chars(PREVIEW_WIDTH);
        output.set_max_width_chars(PREVIEW_WIDTH);
        output.add_css_class("output");
        card.append(&output);
    }
    if panels.len() > PREVIEW_PANELS {
        card.append(&gtk::Label::new(Some(&format!("+{} more", panels.len() - PREVIEW_PANELS))));
    }
    let (_, width, _, _) = card.measure(gtk::Orientation::Horizontal, -1);
    let room = (ui.overlay.width() - width - 8).max(0);
    card.set_halign(gtk::Align::Start);
    card.set_margin_start((bounds.x() as i32).clamp(0, room));
    if ui.notebook.tab_pos() == gtk::PositionType::Bottom {
        card.set_valign(gtk::Align::End);
        card.set_margin_bottom(ui.overlay.height() - bounds.y() as i32 + 8);
    } else {
        card.set_valign(gtk::Align::Start);
        card.set_margin_top((bounds.y() + bounds.height()) as i32 + 8);
    }
    ui.overlay.add_overlay(&card);
    PREVIEW.set(Some((ui.overlay.clone(), card)));
}

// Ekrandaki metnin son dolu satırları.
fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().map(str::trim_end).collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_shows_the_last_filled_lines() {
        assert_eq!(last_lines("a\nb  \nc\n\n\n", 2), "b\nc");
        assert_eq!(last_lines("\n\n", 2), "");
    }
}
