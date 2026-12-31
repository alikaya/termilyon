// Süreçteki pencereler. Bir panel ayrı pencereye taşınınca aynı süreçte ikinci
// pencere açılır; panelin o anda hangi pencerede olduğu buradan bulunur.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk4 as gtk;
use gtk::glib;
use gtk::prelude::*;

use crate::Config;

#[derive(Clone)]
pub struct Ui {
    pub window: gtk::ApplicationWindow,
    pub overlay: gtk::Overlay,
    pub notebook: gtk::Notebook,
    pub config: Rc<RefCell<Config>>,
    pub counter: Rc<Cell<u32>>,
    // --theme-file ile verilen tema; yeni pencereler de onu kullanır
    pub theme_override: Option<PathBuf>,
}

struct Entry {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    overlay: glib::WeakRef<gtk::Overlay>,
    notebook: glib::WeakRef<gtk::Notebook>,
    config: Rc<RefCell<Config>>,
    counter: Rc<Cell<u32>>,
    theme_override: Option<PathBuf>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
}

pub fn register(ui: &Ui) {
    WINDOWS.with_borrow_mut(|windows| {
        windows.push(Entry {
            window: ui.window.downgrade(),
            overlay: ui.overlay.downgrade(),
            notebook: ui.notebook.downgrade(),
            config: ui.config.clone(),
            counter: ui.counter.clone(),
            theme_override: ui.theme_override.clone(),
        });
    });
}

pub fn unregister(window: &gtk::ApplicationWindow) {
    WINDOWS.with_borrow_mut(|windows| windows.retain(|entry| entry.window.upgrade().as_ref() != Some(window)));
}

// Açık pencereler, açılış sırasıyla.
pub fn all() -> Vec<Ui> {
    WINDOWS.with_borrow_mut(|windows| {
        let open = |entry: &Entry| {
            Some(Ui {
                window: entry.window.upgrade()?,
                overlay: entry.overlay.upgrade()?,
                notebook: entry.notebook.upgrade()?,
                config: entry.config.clone(),
                counter: entry.counter.clone(),
                theme_override: entry.theme_override.clone(),
            })
        };
        windows.retain(|entry| open(entry).is_some());
        windows.iter().filter_map(open).collect()
    })
}

pub fn of(widget: &impl IsA<gtk::Widget>) -> Option<Ui> {
    let root = widget.root()?;
    all().into_iter().find(|ui| ui.window.upcast_ref::<gtk::Root>() == &root)
}

pub fn active() -> Option<Ui> {
    let windows = all();
    windows.iter().find(|ui| ui.window.is_active()).or(windows.last()).cloned()
}
