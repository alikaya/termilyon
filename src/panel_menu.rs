// Terminalde sağ tık menüsü. Menüyü VTE açar: fareyi kullanan programlar (nvim, htop)
// sağ tıkı kendileri alır, Shift+sağ tık menüyü her zaman açar.
// Fikir: Desp4le, https://github.com/alikaya/termilyon/pull/1

use gtk4 as gtk;
use gtk::gio;
use gtk::glib;
use vte4::prelude::*;
use vte4::{Format, Terminal};

use crate::panels::{self, Side};
use crate::ui::{self, Ui};
use crate::{session, tab_bar};

const LOCKED_CLASS: &str = "panel-locked";

pub const CSS: &str = "scrolledwindow.panel-locked { outline: 2px solid #FFD60A; outline-offset: -2px; }";

fn model() -> gio::Menu {
    let section = |items: &[(&str, &str)]| {
        let menu = gio::Menu::new();
        for (label, action) in items {
            menu.append(Some(label), Some(&format!("panel.{action}")));
        }
        menu
    };
    let menu = gio::Menu::new();
    menu.append_section(None, &section(&[("Copy", "copy"), ("Paste", "paste")]));
    let split = section(&[
        ("Right", "split-right"),
        ("Left", "split-left"),
        ("Down", "split-down"),
        ("Up", "split-up"),
    ]);
    let place = section(&[
        ("Swap with Neighbor", "swap"),
        ("To New Tab", "to-tab"),
        ("To New Window", "to-window"),
        ("To Other Window", "to-other-window"),
    ]);
    let layout = gio::Menu::new();
    layout.append_submenu(Some("Split"), &split);
    layout.append_submenu(Some("Move Panel"), &place);
    layout.append(Some("Close Panel"), Some("panel.close"));
    menu.append_section(None, &layout);
    menu.append_section(
        None,
        &section(&[("Lock Input", "lock"), ("Clear and Reset", "reset"), ("Panel Info", "info")]),
    );
    menu.append_section(
        None,
        &section(&[("New Tab", "new-tab"), ("Rename Tab", "rename-tab"), ("Close Tab", "close-tab")]),
    );
    menu
}

pub fn attach(terminal: &Terminal) {
    let actions = gio::SimpleActionGroup::new();
    let add = |name: &str, run: fn(&Ui, &Terminal, &gtk::ScrolledWindow)| {
        let action = gio::SimpleAction::new(name, None);
        let terminal = terminal.downgrade();
        action.connect_activate(move |_, _| {
            let terminal = terminal.clone();
            // Menü kapanırken paneli yerinden oynatma.
            glib::idle_add_local_once(move || {
                let Some(terminal) = terminal.upgrade() else { return };
                if let (Some(ui), Some(panel)) = (ui::of(&terminal), panels::panel_of(&terminal)) {
                    run(&ui, &terminal, &panel);
                }
            });
        });
        actions.add_action(&action);
    };
    add("copy", |_, terminal, _| terminal.copy_clipboard_format(Format::Text));
    add("paste", |_, terminal, _| terminal.paste_clipboard());
    add("split-right", |ui, _, panel| drop(panels::split(ui, panel, Side::Right, None)));
    add("split-left", |ui, _, panel| drop(panels::split(ui, panel, Side::Left, None)));
    add("split-down", |ui, _, panel| drop(panels::split(ui, panel, Side::Down, None)));
    add("split-up", |ui, _, panel| drop(panels::split(ui, panel, Side::Up, None)));
    add("swap", |_, _, panel| panels::swap(panel));
    add("to-tab", |ui, _, panel| panels::move_to_new_tab(ui, panel));
    add("to-window", |ui, _, panel| panels::move_to_new_window(ui, panel));
    add("to-other-window", |ui, _, panel| panels::move_to_other_window(ui, panel));
    add("close", |ui, _, panel| panels::close(ui, panel));
    add("reset", |_, terminal, _| {
        terminal.reset(true, true);
        // Kabuk istemini yeniden çizsin
        terminal.feed_child(b"\x0c");
    });
    add("info", |ui, terminal, _| show_info(ui, terminal));
    add("new-tab", |ui, _, _| {
        crate::create_tab(&ui.notebook, &ui.config, &ui.counter);
    });
    add("rename-tab", |ui, _, panel| {
        if let Some(page) = panels::page_of(&ui.notebook, panel) {
            tab_bar::rename(ui, &page);
        }
    });
    add("close-tab", |ui, _, panel| {
        if let Some(page) = panels::page_of(&ui.notebook, panel) {
            crate::close_tab(&ui.notebook, &ui.config, &ui.counter, &page);
        }
    });

    let lock = gio::SimpleAction::new_stateful("lock", None, &false.to_variant());
    let weak = terminal.downgrade();
    lock.connect_activate(move |action, _| {
        let Some(terminal) = weak.upgrade() else { return };
        let locked = terminal.is_input_enabled();
        terminal.set_input_enabled(!locked);
        action.set_state(&locked.to_variant());
        if let Some(panel) = panels::panel_of(&terminal) {
            if locked {
                panel.add_css_class(LOCKED_CLASS);
            } else {
                panel.remove_css_class(LOCKED_CLASS);
            }
        }
    });
    actions.add_action(&lock);
    terminal.insert_action_group("panel", Some(&actions));

    terminal.set_context_menu_model(Some(&model()));
    // vte4 bu sinyali sarmıyor; menü kapanırken de (boş bağlamla) gelir.
    terminal.connect_local("setup-context-menu", false, move |values| {
        let terminal = &values[0].get::<Terminal>().ok()?;
        let enable = |name: &str, enabled: bool| {
            if let Some(action) = actions.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                action.set_enabled(enabled);
            }
        };
        let split = panels::panel_of(terminal).is_some_and(|panel| panels::is_split(&panel));
        let ui = ui::of(terminal);
        enable("copy", terminal.has_selection());
        enable("paste", terminal.is_input_enabled());
        enable("swap", split);
        enable("to-tab", split);
        enable("to-window", split || ui.as_ref().is_some_and(|ui| ui.notebook.n_pages() > 1));
        enable("to-other-window", ui.as_ref().is_some_and(|ui| panels::other_window(ui).is_some()));
        None
    });
}

fn show_info(ui: &Ui, terminal: &Terminal) {
    let (folder, program) = session::panel_summary(terminal);
    let rows = [
        ("Folder", folder),
        ("Program", if program.is_empty() { "Shell".to_string() } else { program }),
        ("TTY", crate::terminal_tty_name(terminal).unwrap_or_default()),
        ("Size", format!("{} × {}", terminal.column_count(), terminal.row_count())),
        ("Font", terminal.font().map(|font| font.to_string()).unwrap_or_default()),
        ("Input", if terminal.is_input_enabled() { "Enabled" } else { "Locked" }.to_string()),
    ];
    let grid = gtk::Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(16);
    for (index, (name, value)) in rows.iter().enumerate() {
        let name = gtk::Label::new(Some(name));
        name.set_xalign(0.0);
        name.add_css_class("dim-label");
        let value = gtk::Label::new(Some(value));
        value.set_xalign(0.0);
        value.set_selectable(true);
        value.set_can_focus(false);
        value.set_wrap(true);
        grid.attach(&name, 0, index as i32, 1, 1);
        grid.attach(&value, 1, index as i32, 1, 1);
    }

    let dialog = gtk::Dialog::new();
    dialog.set_title(Some("Panel Info"));
    dialog.set_modal(true);
    dialog.set_transient_for(Some(&ui.window));
    let content = dialog.content_area();
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.set_spacing(12);
    content.append(&grid);
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}
