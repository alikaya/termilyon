// Panelleri ve sekmeleri sürükleme. Sekme ya da panelin üst kenarında beliren tutamaç
// sürüklenir; bırakılacak yer önceden gösterilir.
// Fikir: Desp4le, https://github.com/alikaya/termilyon/pull/1

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4 as gtk;
use gtk::glib;
use gtk::graphene;
use gtk::prelude::*;

use crate::panels::{self, Side};
use crate::ui::{self, Ui};

pub const CSS: &str = "\
    .drop-preview { background-color: alpha(#0A84FF, 0.28); border: 2px solid #0A84FF; border-radius: 6px; }\
    .drag-handle { min-width: 64px; min-height: 6px; border-radius: 6px; \
      background-color: alpha(#808080, 0.75); border: 3px solid alpha(#000000, 0.35); }\
    .drag-handle:hover { background-color: #0A84FF; }";

const START_DISTANCE: f64 = 8.0;
const HANDLE_WIDTH: f64 = 70.0;
// Pencere dışına bu kadar çıkınca bırakma yeni pencere açar.
const OUTSIDE: f64 = 24.0;

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    // Fareye basıldığı an açık olan sekme
    static PAGE_AT_PRESS: Cell<Option<u32>> = const { Cell::new(None) };
}

// Sürükleme sürerken sekme çubuğu ve tutamaç yenilenmez; fareyi tutan öğe kaybolmasın.
pub fn is_active() -> bool {
    ACTIVE.get()
}

#[derive(Clone)]
pub enum Source {
    Panel(gtk::ScrolledWindow),
    Tab(gtk::Widget),
}

#[derive(Clone, PartialEq)]
enum Target {
    Beside(gtk::ScrolledWindow, Side),
    Tab(gtk::Widget),
    TabBar,
    Outside,
}

type Area = (f64, f64, f64, f64);

fn area_of(widget: &impl IsA<gtk::Widget>, ui: &Ui) -> Option<Area> {
    if !widget.is_mapped() {
        return None;
    }
    let bounds = widget.compute_bounds(&ui.overlay)?;
    Some((bounds.x().into(), bounds.y().into(), bounds.width().into(), bounds.height().into()))
}

fn contains((x, y, width, height): Area, px: f64, py: f64) -> bool {
    px >= x && px < x + width && py >= y && py < y + height
}

// En yakın kenar; oran kullanılır ki geniş panelde üst ve alt da seçilebilsin.
fn nearest_side((x, y, width, height): Area, px: f64, py: f64) -> Side {
    let (left, up) = ((px - x) / width, (py - y) / height);
    [(left, Side::Left), (1.0 - left, Side::Right), (up, Side::Up), (1.0 - up, Side::Down)]
        .into_iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map_or(Side::Right, |(_, side)| side)
}

fn half((x, y, width, height): Area, side: Side) -> Area {
    match side {
        Side::Left => (x, y, width / 2.0, height),
        Side::Right => (x + width / 2.0, y, width / 2.0, height),
        Side::Up => (x, y, width, height / 2.0),
        Side::Down => (x, y + height / 2.0, width, height / 2.0),
    }
}

fn current_panels(ui: &Ui) -> Vec<gtk::ScrolledWindow> {
    ui.notebook
        .current_page()
        .and_then(|index| ui.notebook.nth_page(Some(index)))
        .map(|page| panels::panels_in(&page))
        .unwrap_or_default()
}

// Bırakılacak yer ve gösterilecek alan.
fn find_target(ui: &Ui, source: &Source, x: f64, y: f64) -> Option<(Target, Area)> {
    let window = (0.0, 0.0, f64::from(ui.overlay.width()), f64::from(ui.overlay.height()));
    let outside = (-OUTSIDE, -OUTSIDE, window.2 + 2.0 * OUTSIDE, window.3 + 2.0 * OUTSIDE);
    if !contains(outside, x, y) {
        return Some((Target::Outside, window));
    }
    for index in 0..ui.notebook.n_pages() {
        let page = ui.notebook.nth_page(Some(index))?;
        let shell = ui.notebook.tab_label(&page).and_then(|label| label.parent());
        let Some(area) = shell.and_then(|shell| area_of(&shell, ui)) else { continue };
        if contains(area, x, y) {
            let own = match source {
                Source::Panel(panel) => panel.is_ancestor(&page),
                Source::Tab(tab) => *tab == page,
            };
            return (!own).then_some((Target::Tab(page), area));
        }
    }
    if let Some(area) = crate::tab_bar::header(&ui.notebook).and_then(|header| area_of(&header, ui)) {
        if contains(area, x, y) {
            let useful = match source {
                Source::Panel(panel) => panels::is_split(panel),
                Source::Tab(_) => true,
            };
            return useful.then_some((Target::TabBar, area));
        }
    }
    for panel in current_panels(ui) {
        let Some(area) = area_of(&panel, ui) else { continue };
        if contains(area, x, y) {
            let own = match source {
                Source::Panel(source) => *source == panel,
                Source::Tab(page) => panel.is_ancestor(page),
            };
            let side = nearest_side(area, x, y);
            return (!own).then(|| (Target::Beside(panel, side), half(area, side)));
        }
    }
    None
}

fn perform(ui: &Ui, source: Source, target: Target) {
    match (source, target) {
        (Source::Panel(panel), Target::Beside(other, side)) => panels::move_beside(ui, &panel, &other, side),
        (Source::Panel(panel), Target::Tab(page)) => panels::move_to_tab(ui, &panel, &page),
        (Source::Panel(panel), Target::TabBar) => panels::move_to_new_tab(ui, &panel),
        (Source::Panel(panel), Target::Outside) => panels::move_to_new_window(ui, &panel),
        (Source::Tab(page), Target::Beside(other, side)) => panels::move_tab_beside(ui, &page, &other, side),
        (Source::Tab(page), Target::Tab(other)) => {
            ui.notebook.reorder_child(&page, ui.notebook.page_num(&other));
            ui.notebook.set_current_page(ui.notebook.page_num(&page));
        }
        (Source::Tab(page), Target::TabBar) => {
            ui.notebook.reorder_child(&page, None);
            ui.notebook.set_current_page(ui.notebook.page_num(&page));
        }
        (Source::Tab(page), Target::Outside) => panels::move_tab_to_new_window(ui, &page),
    }
}

fn place(widget: &gtk::Widget, (x, y, width, height): Area) {
    widget.set_margin_start(x.max(0.0) as i32);
    widget.set_margin_top(y.max(0.0) as i32);
    widget.set_size_request(width as i32, height as i32);
}

fn floating(ui: &Ui, class: &str) -> gtk::Box {
    let widget = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    widget.add_css_class(class);
    widget.set_halign(gtk::Align::Start);
    widget.set_valign(gtk::Align::Start);
    widget.set_visible(false);
    ui.overlay.add_overlay(&widget);
    widget
}

// Widget'ı sürüklenebilir yapar; `source` sürükleme başlarken neyin taşınacağını söyler.
pub fn attach(widget: &impl IsA<gtk::Widget>, source: impl Fn() -> Option<Source> + 'static) {
    struct Drag {
        ui: Ui,
        source: Source,
        preview: gtk::Box,
        target: Option<Target>,
    }
    let gesture = gtk::GestureDrag::new();
    gesture.set_button(gtk::gdk::BUTTON_PRIMARY);
    let drag: Rc<RefCell<Option<Drag>>> = Rc::default();

    // Tutamaç, eşik aşılmadan gizlenirse hareket iptal olur; basınca başlat.
    gesture.connect_drag_begin(|_, _, _| ACTIVE.set(true));
    {
        let drag = drag.clone();
        gesture.connect_drag_update(move |gesture, dx, dy| {
            if dx.hypot(dy) < START_DISTANCE && drag.borrow().is_none() {
                return;
            }
            let Some(widget) = gesture.widget() else { return };
            if drag.borrow().is_none() {
                let (Some(ui), Some(source)) = (ui::of(&widget), source()) else { return };
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let Source::Tab(page) = &source {
                    // Basınca o sekmeye geçildi; önceki sekmeye dön ki üstüne bırakılabilsin.
                    let before = PAGE_AT_PRESS.get();
                    if before.is_some() && ui.notebook.page_num(page) != before {
                        ui.notebook.set_current_page(before);
                    }
                }
                crate::tab_bar::hide_preview();
                // Gizli sekme çubuğu da bırakma yeridir.
                ui.notebook.set_show_tabs(true);
                let preview = floating(&ui, "drop-preview");
                preview.set_can_target(false);
                ui.window.set_cursor_from_name(Some("grabbing"));
                *drag.borrow_mut() = Some(Drag { ui, source, preview, target: None });
            }
            let mut drag = drag.borrow_mut();
            let Some(drag) = drag.as_mut() else { return };
            let Some((start_x, start_y)) = gesture.start_point() else { return };
            let point = graphene::Point::new((start_x + dx) as f32, (start_y + dy) as f32);
            let Some(point) = widget.compute_point(&drag.ui.overlay, &point) else { return };
            let found = find_target(&drag.ui, &drag.source, point.x().into(), point.y().into());
            drag.preview.set_visible(found.is_some());
            if let Some((_, area)) = &found {
                place(drag.preview.upcast_ref(), *area);
            }
            drag.target = found.map(|(target, _)| target);
        });
    }
    let finish = move |dropped: bool| {
        ACTIVE.set(false);
        let Some(drag) = drag.borrow_mut().take() else { return };
        drag.ui.overlay.remove_overlay(&drag.preview);
        drag.ui.window.set_cursor(None);
        crate::tab_bar::refresh(&drag.ui);
        if let (true, Some(target)) = (dropped, drag.target) {
            // Sürüklenen widget kendi hareketi işlenirken yerinden oynamasın.
            glib::idle_add_local_once(move || perform(&drag.ui, drag.source, target));
        }
    };
    let finish = Rc::new(finish);
    {
        let finish = finish.clone();
        gesture.connect_drag_end(move |_, _, _| finish(true));
    }
    gesture.connect_cancel(move |_, _| finish(false));
    widget.add_controller(gesture);
}

// Bölünmüş sekmede fare panelin üst kenarına gelince görünen tutamaç.
pub fn attach_handle(ui: &Ui) {
    let handle = floating(ui, "drag-handle");
    handle.set_cursor_from_name(Some("grab"));
    let hovered: Rc<RefCell<Option<glib::WeakRef<gtk::ScrolledWindow>>>> = Rc::default();
    {
        let hovered = hovered.clone();
        attach(&handle, move || {
            hovered.borrow().as_ref().and_then(|panel| panel.upgrade()).map(Source::Panel)
        });
    }

    // Sekme çubuğu da basışı yakalama evresinde işler; ondan önce görmek için kökte dinle.
    let press = gtk::GestureClick::new();
    press.set_propagation_phase(gtk::PropagationPhase::Capture);
    let notebook = ui.notebook.downgrade();
    press.connect_pressed(move |_, _, _, _| {
        PAGE_AT_PRESS.set(notebook.upgrade().and_then(|notebook| notebook.current_page()));
    });
    ui.overlay.add_controller(press);

    let motion = gtk::EventControllerMotion::new();
    motion.set_propagation_phase(gtk::PropagationPhase::Capture);
    let overlay = ui.overlay.downgrade();
    motion.connect_motion(move |_, x, y| {
        if is_active() {
            return;
        }
        let Some(ui) = overlay.upgrade().and_then(|overlay| ui::of(&overlay)) else { return };
        let panels = current_panels(&ui);
        let found = panels.iter().filter(|_| panels.len() > 1).find_map(|panel| {
            let (left, top, width, _) = area_of(panel, &ui)?;
            let middle = left + width / 2.0;
            let near = (middle - HANDLE_WIDTH, top, HANDLE_WIDTH * 2.0, 16.0);
            contains(near, x, y).then_some((panel, middle - HANDLE_WIDTH / 2.0, top + 2.0))
        });
        if let Some((panel, x, y)) = found {
            handle.set_margin_start(x.max(0.0) as i32);
            handle.set_margin_top(y.max(0.0) as i32);
            *hovered.borrow_mut() = Some(panel.downgrade());
        }
        handle.set_visible(found.is_some());
    });
    ui.overlay.add_controller(motion);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_side_is_the_nearest_edge() {
        let area = (100.0, 50.0, 400.0, 200.0);
        assert_eq!(nearest_side(area, 110.0, 150.0), Side::Left);
        assert_eq!(nearest_side(area, 490.0, 150.0), Side::Right);
        assert_eq!(nearest_side(area, 300.0, 60.0), Side::Up);
        assert_eq!(nearest_side(area, 300.0, 240.0), Side::Down);
        assert_eq!(half(area, Side::Right), (300.0, 50.0, 200.0, 200.0));
        assert_eq!(half(area, Side::Down), (100.0, 150.0, 400.0, 100.0));
    }
}
