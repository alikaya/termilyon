// Komut satırından yönetme: `termilyon tab`, `split`, `rename`. Terminalin içinden
// çalışır; hedef pencere ve panel, kabuğa verilen ortam değişkenlerinden bulunur.
// Komut çalıştıran ya da tuş gönderen bir istek bilerek yoktur.
// Fikir: Desp4le, https://github.com/alikaya/termilyon/pull/1

use std::cell::Cell;
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use gtk4 as gtk;
use gtk::glib;
use gtk::prelude::*;
use serde::{Deserialize, Serialize};
use vte4::Terminal;

use crate::panels::{self, Side};
use crate::ui::{self, Ui};
use crate::{session, tab_color};

const SOCKET_ENV: &str = "TERMILYON_SOCKET";
const PANEL_ENV: &str = "TERMILYON_PANEL";
const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, clap::Subcommand, Serialize, Deserialize)]
pub enum Command {
    /// Open a new tab in this window
    Tab {
        /// Folder to start in (default: current folder)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Tab name
        #[arg(long)]
        title: Option<String>,
        /// Tab color: blue, purple, pink, red, orange, yellow, green or teal
        #[arg(long)]
        color: Option<String>,
    },
    /// Split this panel
    Split {
        /// Side of the new panel
        #[arg(value_enum, default_value = "right")]
        side: Side,
        /// Folder to start in (default: current folder)
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Rename the tab of this panel
    Rename { title: String },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Request {
    panel: String,
    command: Command,
}

fn socket_path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("termilyon");
    Some(dir.join(format!("{}.sock", std::process::id())))
}

// ── İstemci ────────────────────────────────────────────────────────────────

pub fn send(command: Command) -> Result<(), String> {
    let current = |cwd: Option<PathBuf>| {
        fs::canonicalize(cwd.unwrap_or_else(|| PathBuf::from("."))).map(Some).map_err(|err| err.to_string())
    };
    let command = match command {
        Command::Tab { cwd, title, color } => Command::Tab { cwd: current(cwd)?, title, color },
        Command::Split { side, cwd } => Command::Split { side, cwd: current(cwd)? },
        other => other,
    };
    let socket = std::env::var_os(SOCKET_ENV)
        .filter(|path| !path.is_empty())
        .ok_or("run this command inside a Termilyon window")?;
    let request = Request { panel: std::env::var(PANEL_ENV).unwrap_or_default(), command };
    let request = toml::to_string(&request).map_err(|err| err.to_string())?;
    let exchange = || -> std::io::Result<String> {
        let mut stream = UnixStream::connect(&socket)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.write_all(request.as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply)
    };
    match exchange() {
        Ok(reply) if reply == "ok" => Ok(()),
        Ok(reply) if reply.is_empty() => Err("Termilyon did not answer".to_string()),
        Ok(reply) => Err(reply),
        Err(err) => Err(format!("cannot reach the Termilyon window: {err}")),
    }
}

// ── Sunucu ─────────────────────────────────────────────────────────────────

// Panelin kabuğuna verilecek ortam. Değişkenler her zaman yazılır; başka bir
// termilyon'dan kalan değer yanlış pencereyi göstermesin.
pub fn panel_env(terminal: &Terminal) -> [String; 2] {
    thread_local! {
        static NEXT: Cell<u32> = const { Cell::new(1) };
    }
    let id = NEXT.replace(NEXT.get() + 1).to_string();
    terminal.set_widget_name(&format!("panel-{id}"));
    let socket = socket_path().and_then(|path| path.into_os_string().into_string().ok()).unwrap_or_default();
    [format!("{SOCKET_ENV}={socket}"), format!("{PANEL_ENV}={id}")]
}

pub fn listen() {
    let Some(path) = socket_path() else { return };
    let Some(dir) = path.parent() else { return };
    // XDG_RUNTIME_DIR zaten yalnız kullanıcıya açıktır.
    let _ = fs::DirBuilder::new().mode(0o700).create(dir);
    let _ = fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("command socket unavailable: {err}");
            return;
        }
    };
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(TIMEOUT));
            let _ = stream.set_write_timeout(Some(TIMEOUT));
            let mut text = String::new();
            if (&stream).take(MAX_REQUEST).read_to_string(&mut text).is_err() {
                continue;
            }
            let reply = match toml::from_str::<Request>(&text) {
                Ok(request) => {
                    let (sender, receiver) = mpsc::channel();
                    glib::MainContext::default().invoke(move || {
                        let _ = sender.send(handle(request));
                    });
                    receiver.recv_timeout(TIMEOUT).unwrap_or(Err("Termilyon is busy".to_string()))
                }
                Err(_) => Err("unknown request".to_string()),
            };
            let _ = stream.write_all(reply.err().unwrap_or("ok".to_string()).as_bytes());
        }
    });
}

pub fn stop_listening() {
    if let Some(path) = socket_path() {
        let _ = fs::remove_file(path);
    }
}

fn find_panel(id: &str) -> Option<(Ui, gtk::ScrolledWindow)> {
    let name = format!("panel-{id}");
    ui::all().into_iter().find_map(|ui| {
        let panel = panels::panels_in(ui.notebook.upcast_ref())
            .into_iter()
            .find(|panel| panels::terminal_of(panel).is_some_and(|terminal| terminal.widget_name() == name))?;
        Some((ui, panel))
    })
}

fn handle(Request { panel, command }: Request) -> Result<(), String> {
    let (ui, panel) = find_panel(&panel).ok_or("this panel is no longer open")?;
    let text = |path: Option<PathBuf>| path.and_then(|path| path.into_os_string().into_string().ok());
    match command {
        Command::Tab { cwd, title, color } => {
            if let Some(color) = color.as_deref().filter(|color| !tab_color::is_known(color)) {
                return Err(format!("unknown color: {color}"));
            }
            let terminal = crate::create_tab_in(&ui.notebook, &ui.config, &ui.counter, text(cwd));
            if let Some(page) = panels::page_of(&ui.notebook, &terminal) {
                session::set_tab_style(&ui.notebook, &page, &(clean_title(title), color));
            }
        }
        Command::Split { side, cwd } => {
            panels::split(&ui, &panel, side, text(cwd));
        }
        Command::Rename { title } => {
            let title = clean_title(Some(title)).ok_or("the name is empty")?;
            let page = panels::page_of(&ui.notebook, &panel).ok_or("this panel is no longer open")?;
            let color = tab_color::get(&ui.notebook, &page);
            session::set_tab_style(&ui.notebook, &page, &(Some(title), color));
        }
    }
    Ok(())
}

fn clean_title(title: Option<String>) -> Option<String> {
    let title: String = title?.chars().filter(|c| !c.is_control()).collect();
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        for command in [
            Command::Tab { cwd: Some("/tmp".into()), title: None, color: Some("red".into()) },
            Command::Split { side: Side::Down, cwd: None },
            Command::Rename { title: "a \"b\"\nc".into() },
        ] {
            let request = Request { panel: "3".into(), command };
            let text = toml::to_string(&request).unwrap();
            assert_eq!(toml::from_str::<Request>(&text).unwrap(), request);
        }
    }

    #[test]
    fn titles_lose_control_characters() {
        assert_eq!(clean_title(Some(" a\x1b\nb ".into())).as_deref(), Some("ab"));
        assert_eq!(clean_title(Some(" \n".into())), None);
    }
}
