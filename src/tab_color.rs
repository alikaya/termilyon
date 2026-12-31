// Sekme renkleri ve sekmeye sağ tıklayınca açılan menü.
// Fikir: Desp4le, https://github.com/alikaya/termilyon/pull/1

use gtk4 as gtk;
use gtk::prelude::*;

const COLORS: [(&str, &str); 8] = [
    ("blue", "#0A84FF"),
    ("purple", "#BF5AF2"),
    ("pink", "#FF375F"),
    ("red", "#FF453A"),
    ("orange", "#FF9F0A"),
    ("yellow", "#FFD60A"),
    ("green", "#30D158"),
    ("teal", "#5AC8FA"),
];

fn class_name(name: &str) -> String {
    format!("tab-color-{name}")
}

pub fn css() -> String {
    let mut css = String::from(
        ".tab-color-choice { min-width: 20px; min-height: 20px; padding: 0; border-radius: 10px; }",
    );
    for (name, hex) in COLORS {
        let class = class_name(name);
        // Renk, sekmenin kendi arka planının üstüne serilir; etkin sekme daha koyu görünür.
        css.push_str(&format!(
            ".terminal-tabs tab.{class} {{ box-shadow: inset 0 -3px {hex}; \
               background-image: linear-gradient(alpha({hex}, 0.18), alpha({hex}, 0.18)); }}\
             .terminal-tabs tab.{class}:checked {{ \
               background-image: linear-gradient(alpha({hex}, 0.42), alpha({hex}, 0.42)); }}\
             .tab-color-choice.{class} {{ background-image: none; background-color: {hex}; }}"
        ));
    }
    css
}

pub fn is_known(name: &str) -> bool {
    COLORS.iter().any(|(known, _)| *known == name)
}

// Renk, etiketin içinde durduğu `tab` düğümüne verilir; etiket kutusu sekmeyi doldurmaz.
fn tab_shell(notebook: &gtk::Notebook, page: &gtk::Widget) -> Option<gtk::Widget> {
    notebook.tab_label(page)?.parent()
}

pub fn get(notebook: &gtk::Notebook, page: &gtk::Widget) -> Option<String> {
    let shell = tab_shell(notebook, page)?;
    COLORS
        .iter()
        .find(|(name, _)| shell.has_css_class(&class_name(name)))
        .map(|(name, _)| name.to_string())
}

// None ya da tanınmayan ad rengi kaldırır.
pub fn set(notebook: &gtk::Notebook, page: &gtk::Widget, color: Option<&str>) {
    let Some(shell) = tab_shell(notebook, page) else { return };
    for (name, _) in COLORS {
        if color == Some(name) {
            shell.add_css_class(&class_name(name));
        } else {
            shell.remove_css_class(&class_name(name));
        }
    }
}

pub fn attach_menu(notebook: &gtk::Notebook, page: &gtk::Widget) {
    let Some(shell) = tab_shell(notebook, page) else { return };
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
    let notebook = notebook.downgrade();
    let page = page.downgrade();
    gesture.connect_pressed(move |gesture, _, _, _| {
        let (Some(notebook), Some(page)) = (notebook.upgrade(), page.upgrade()) else { return };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        show_menu(&notebook, &page);
    });
    shell.add_controller(gesture);
}

fn show_menu(notebook: &gtk::Notebook, page: &gtk::Widget) {
    let Some(tab) = notebook.tab_label(page) else { return };
    let popover = gtk::Popover::new();
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (name, _) in COLORS {
        let button = gtk::Button::new();
        button.add_css_class("tab-color-choice");
        button.add_css_class(&class_name(name));
        button.set_valign(gtk::Align::Center);
        button.set_tooltip_text(Some(name));
        connect_choice(&button, &popover, notebook, page, Some(name));
        row.append(&button);
    }
    let clear = gtk::Button::with_label("None");
    clear.add_css_class("flat");
    connect_choice(&clear, &popover, notebook, page, None);
    row.append(&clear);
    let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
    row.set_margin_bottom(6);
    menu.append(&row);
    crate::tab_bar::append_actions(&menu, &popover, notebook, page);

    popover.set_child(Some(&menu));
    popover.set_parent(&tab);
    popover.connect_closed(|popover| {
        // Kapanış sürerken ayrılırsa düğmenin tıklaması yarım kalır.
        let popover = popover.clone();
        gtk::glib::idle_add_local_once(move || popover.unparent());
    });
    popover.popup();
}

fn connect_choice(
    button: &gtk::Button,
    popover: &gtk::Popover,
    notebook: &gtk::Notebook,
    page: &gtk::Widget,
    color: Option<&'static str>,
) {
    let popover = popover.downgrade();
    let notebook = notebook.downgrade();
    let page = page.downgrade();
    button.connect_clicked(move |_| {
        if let (Some(notebook), Some(page)) = (notebook.upgrade(), page.upgrade()) {
            set(&notebook, &page, color);
        }
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
    });
}
