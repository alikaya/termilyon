// Panel ağacı üzerindeki işlemler: bölme, yerinden alma, taşıma, yer değiştirme.
// Ağaç: sekme sayfası (Box) → Paned → … → panel (ScrolledWindow + Terminal)

use gtk4 as gtk;
use gtk::glib;
use gtk::prelude::*;
use serde::{Deserialize, Serialize};
use vte4::Terminal;

use crate::session;
use crate::ui::{self, Ui};

#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

pub fn panel_of(terminal: &Terminal) -> Option<gtk::ScrolledWindow> {
    crate::find_scrolled_ancestor(terminal.upcast_ref())
}

pub fn terminal_of(panel: &gtk::ScrolledWindow) -> Option<Terminal> {
    crate::find_terminal_in_widget(panel.upcast_ref())
}

pub fn panels_in(widget: &gtk::Widget) -> Vec<gtk::ScrolledWindow> {
    let mut terminals = Vec::new();
    crate::collect_terminals(widget, &mut terminals);
    terminals.iter().filter_map(panel_of).collect()
}

// Widget'ı içeren sekme sayfası.
pub fn page_of(notebook: &gtk::Notebook, widget: &impl IsA<gtk::Widget>) -> Option<gtk::Widget> {
    let mut current = Some(widget.clone().upcast::<gtk::Widget>());
    while let Some(node) = current {
        if notebook.page_num(&node).is_some() {
            return Some(node);
        }
        current = node.parent();
    }
    None
}

// `new` ağacını `anchor`un `side` tarafına yerleştirir; alan eşit bölünür.
pub fn split_at(anchor: &gtk::Widget, new: &gtk::Widget, side: Side) -> gtk::Paned {
    let paned = crate::new_split(match side {
        Side::Left | Side::Right => gtk::Orientation::Horizontal,
        Side::Up | Side::Down => gtk::Orientation::Vertical,
    });
    session::apply_ratio_when_sized(&paned, 0.5);
    crate::replace_widget_in_parent(anchor, paned.upcast_ref());
    let (start, end) = match side {
        Side::Left | Side::Up => (new, anchor),
        Side::Right | Side::Down => (anchor, new),
    };
    paned.set_start_child(Some(start));
    paned.set_end_child(Some(end));
    paned
}

// Paneli böler ve yeni terminali döndürür. Klasör verilmezse panelinki kullanılır.
pub fn split(ui: &Ui, panel: &gtk::ScrolledWindow, side: Side, cwd: Option<String>) -> Terminal {
    let cwd = cwd.or_else(|| terminal_of(panel).and_then(|terminal| crate::terminal_cwd(&terminal)));
    let new = crate::create_terminal_widget(&ui.config.borrow(), cwd);
    crate::attach_font_scroll_handler(&new.terminal, &ui.config);
    let paned = split_at(panel.upcast_ref(), new.scrolled.upcast_ref(), side);
    if ui.config.borrow().look.animations {
        animate_open(&paned, matches!(side, Side::Left | Side::Up));
    }
    new.terminal.grab_focus();
    crate::tab_bar::refresh(ui);
    new.terminal
}

// Yeni paneli kenardan yarıya kadar açar. Sistemde animasyonlar kapalıysa bir şey yapmaz.
fn animate_open(paned: &gtk::Paned, new_first: bool) {
    const MICROSECONDS: f64 = 160_000.0;
    if !paned.settings().is_gtk_enable_animations() {
        return;
    }
    let from = if new_first { 0.0 } else { 1.0 };
    let started = std::cell::Cell::new(None);
    paned.add_tick_callback(move |paned, clock| {
        if !session::has_size(paned) || session::pending_ratio(paned).is_some() {
            return glib::ControlFlow::Continue;
        }
        let now = clock.frame_time();
        let start = started.get().unwrap_or(now);
        started.set(Some(start));
        let progress = ((now - start) as f64 / MICROSECONDS).min(1.0);
        let ratio = from + (0.5 - from) * (1.0 - (1.0 - progress).powi(3));
        paned.set_position((ratio * f64::from(paned.max_position())).round() as i32);
        if progress < 1.0 { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
    });
}

// Paneli ağaçtan çıkarır. Sekmede başka panel kalmazsa sekme de kaldırılır.
pub fn take(ui: &Ui, panel: &gtk::ScrolledWindow) -> bool {
    let Some(parent) = panel.parent() else { return false };
    match parent.downcast::<gtk::Paned>() {
        Ok(paned) => crate::collapse_paned(paned, panel),
        Err(parent) => {
            let Ok(page) = parent.downcast::<gtk::Box>() else { return false };
            let Some(index) = ui.notebook.page_num(&page) else { return false };
            page.remove(panel);
            ui.notebook.remove_page(Some(index));
        }
    }
    true
}

// Sekmenin bütün panellerini tek ağaç olarak alır ve sekmeyi kaldırır.
pub fn take_tab(ui: &Ui, page: &gtk::Widget) -> Option<gtk::Widget> {
    let page = page.downcast_ref::<gtk::Box>()?;
    let content = page.first_child()?;
    let index = ui.notebook.page_num(page)?;
    page.remove(&content);
    ui.notebook.remove_page(Some(index));
    Some(content)
}

pub fn is_split(panel: &gtk::ScrolledWindow) -> bool {
    panel.parent().is_some_and(|parent| parent.is::<gtk::Paned>())
}

// Taşımadan sonra: sekmeyi göster, terminale odaklan, boşalan pencereyi kapat.
fn settle(target: &Ui, content: &gtk::Widget, source: &Ui) {
    if let Some(index) = page_of(&target.notebook, content).and_then(|page| target.notebook.page_num(&page)) {
        target.notebook.set_current_page(Some(index));
    }
    if let Some(terminal) = crate::find_terminal_in_widget(content) {
        terminal.grab_focus();
    }
    crate::tab_bar::refresh(target);
    if source.notebook.n_pages() == 0 {
        source.window.close();
    } else {
        crate::tab_bar::refresh(source);
    }
}

pub fn move_beside(ui: &Ui, panel: &gtk::ScrolledWindow, target: &gtk::ScrolledWindow, side: Side) {
    if panel == target || !take(ui, panel) {
        return;
    }
    split_at(target.upcast_ref(), panel.upcast_ref(), side);
    settle(ui, panel.upcast_ref(), ui);
}

pub fn move_tab_beside(ui: &Ui, page: &gtk::Widget, target: &gtk::ScrolledWindow, side: Side) {
    if target.is_ancestor(page) {
        return;
    }
    let Some(content) = take_tab(ui, page) else { return };
    split_at(target.upcast_ref(), &content, side);
    settle(ui, &content, ui);
}

// Paneli sekmenin son aktif panelinin altına taşır.
pub fn move_to_tab(ui: &Ui, panel: &gtk::ScrolledWindow, page: &gtk::Widget) {
    if panel.is_ancestor(page) {
        return;
    }
    let anchor = ui
        .notebook
        .page_num(page)
        .and_then(|index| crate::last_active_in_page(&ui.notebook, index))
        .and_then(|terminal| panel_of(&terminal))
        .or_else(|| panels_in(page).into_iter().next());
    if let Some(anchor) = anchor {
        move_beside(ui, panel, &anchor, Side::Down);
    }
}

pub fn move_to_new_tab(ui: &Ui, panel: &gtk::ScrolledWindow) {
    if is_split(panel) && take(ui, panel) {
        crate::append_tab(&ui.notebook, &ui.config, &ui.counter, panel.upcast_ref());
        settle(ui, panel.upcast_ref(), ui);
    }
}

pub fn move_to_new_window(ui: &Ui, panel: &gtk::ScrolledWindow) {
    if is_split(panel) {
        if take(ui, panel) {
            open_window(ui, panel.upcast_ref());
        }
    } else if let Some(page) = page_of(&ui.notebook, panel) {
        // Tek paneli taşımak sekmeyi taşımaktır; adı ve rengi korunur.
        move_tab_to_new_window(ui, &page);
    }
}

pub fn move_tab_to_new_window(ui: &Ui, page: &gtk::Widget) {
    if ui.notebook.n_pages() < 2 {
        return;
    }
    let style = session::tab_style(&ui.notebook, page, &ui.config.borrow());
    let Some(content) = take_tab(ui, page) else { return };
    if let Some(target) = open_window(ui, &content) {
        if let Some(page) = page_of(&target.notebook, &content) {
            session::set_tab_style(&target.notebook, &page, &style);
        }
    }
}

fn open_window(ui: &Ui, content: &gtk::Widget) -> Option<Ui> {
    let app = ui.window.application()?;
    let target = crate::build_window(&app, ui.theme_override.clone(), Some(content));
    crate::tab_bar::refresh(ui);
    Some(target)
}

// Paneli bu süreçteki öbür pencereye yeni sekme olarak taşır.
pub fn move_to_other_window(ui: &Ui, panel: &gtk::ScrolledWindow) {
    let Some(target) = other_window(ui) else { return };
    let style = (!is_split(panel))
        .then(|| page_of(&ui.notebook, panel))
        .flatten()
        .map(|page| session::tab_style(&ui.notebook, &page, &ui.config.borrow()));
    if take(ui, panel) {
        let page = crate::append_tab(&target.notebook, &target.config, &target.counter, panel.upcast_ref());
        if let Some(style) = &style {
            session::set_tab_style(&target.notebook, page.upcast_ref(), style);
        }
        settle(&target, panel.upcast_ref(), ui);
        target.window.present();
    }
}

pub fn other_window(ui: &Ui) -> Option<Ui> {
    let windows = ui::all();
    let index = windows.iter().position(|other| other.window == ui.window)?;
    (windows.len() > 1).then(|| windows[(index + 1) % windows.len()].clone())
}

// Paneli bölmedeki komşusuyla yer değiştirir; bölme çizgisi yerinde kalır.
pub fn swap(panel: &gtk::ScrolledWindow) {
    let Some(paned) = panel.parent().and_then(|parent| parent.downcast::<gtk::Paned>().ok()) else { return };
    let (start, end) = (paned.start_child(), paned.end_child());
    let position = paned.position();
    paned.set_start_child(None::<&gtk::Widget>);
    paned.set_end_child(None::<&gtk::Widget>);
    paned.set_start_child(end.as_ref());
    paned.set_end_child(start.as_ref());
    paned.set_position(position);
    if let Some(terminal) = terminal_of(panel) {
        terminal.grab_focus();
    }
}

pub fn close(ui: &Ui, panel: &gtk::ScrolledWindow) {
    if !is_split(panel) {
        if let Some(page) = page_of(&ui.notebook, panel) {
            crate::close_tab(&ui.notebook, &ui.config, &ui.counter, &page);
        }
        return;
    }
    session::remember_closed_panel(panel);
    take(ui, panel);
    crate::tab_bar::refresh(ui);
}
