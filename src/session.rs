// Oturum saklama ve geri yükleme: sekmeler, panel düzeni, klasörler ve çalışan komutlar.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};

use directories::ProjectDirs;
use gtk4 as gtk;
use gtk::gdk;
use gtk::glib;
use serde::{Deserialize, Serialize};
use vte4::Terminal;
use vte4::prelude::*;

use crate::Config;

const AUTOSAVE_INTERVAL_SECS: u32 = 5;
const AUTOSAVE_KEEP: usize = 5;
const CLOSED_TABS_KEEP: usize = 10;
// Önizlemede bir sekme bu kadar eşit sütun ve satıra bölünür.
const PREVIEW_COLUMNS: f64 = 100.0;
const PREVIEW_ROWS: f64 = 30.0;
const PREVIEW_TAB_HEIGHT: i32 = 84;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    name: String,
    active_tab: u32,
    tabs: Vec<Tab>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Tab {
    // Yalnız kullanıcı sekmeyi yeniden adlandırdıysa dolu.
    title: Option<String>,
    #[serde(default)]
    color: Option<String>,
    root: Node,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Node {
    Panel {
        cwd: Option<String>,
        command: Option<Vec<String>>,
    },
    Split {
        vertical: bool,
        ratio: f64,
        start: Box<Node>,
        end: Box<Node>,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionsFile {
    #[serde(default)]
    sessions: Vec<Session>,
}

impl Node {
    fn panel_count(&self) -> usize {
        match self {
            Node::Panel { .. } => 1,
            Node::Split { start, end, .. } => start.panel_count() + end.panel_count(),
        }
    }
}

impl Session {
    fn summary(&self) -> String {
        let panels: usize = self.tabs.iter().map(|tab| tab.root.panel_count()).sum();
        format!("{}, {}", count(self.tabs.len(), "tab"), count(panels, "panel"))
    }

    // Ev klasöründe boş duran tek panel; saklamaya değer bir şey yok.
    fn is_trivial(&self) -> bool {
        match self.tabs.as_slice() {
            [Tab { title: None, color: None, root: Node::Panel { cwd, command: None } }] => {
                cwd.is_none() || *cwd == home_dir()
            }
            _ => false,
        }
    }
}

fn count(number: usize, noun: &str) -> String {
    format!("{number} {noun}{}", if number == 1 { "" } else { "s" })
}

fn home_dir() -> Option<String> {
    std::env::var("HOME").ok()
}

// ── Yakalama ───────────────────────────────────────────────────────────────

// Penceredeki düzeni okur. Kabuğu sonlanmış bir panel varsa None döner; pencere
// kapanırken yarım kalmış düzen sağlam kaydın üzerine yazılmasın.
fn capture(notebook: &gtk::Notebook, config: &Config) -> Option<Session> {
    let mut tabs = Vec::new();
    for index in 0..notebook.n_pages() {
        tabs.push(capture_tab(notebook, &notebook.nth_page(Some(index))?, config)?);
    }
    if tabs.is_empty() {
        return None;
    }
    Some(Session {
        name: String::new(),
        active_tab: notebook.current_page().unwrap_or(0),
        tabs,
    })
}

fn capture_tab(notebook: &gtk::Notebook, page: &gtk::Widget, config: &Config) -> Option<Tab> {
    let (title, color) = tab_style(notebook, page, config);
    Some(Tab { title, color, root: capture_node(&page.first_child()?)? })
}

// Kullanıcının verdiği ad ve renk.
pub type TabStyle = (Option<String>, Option<String>);

pub fn tab_style(notebook: &gtk::Notebook, page: &gtk::Widget, config: &Config) -> TabStyle {
    let title = notebook
        .tab_label(page)
        .and_then(|tab| crate::find_tab_label(&tab))
        .map(|label| label.text().to_string())
        .filter(|title| !is_default_title(title, &config.tab_title));
    (title, crate::tab_color::get(notebook, page))
}

pub fn set_tab_style(notebook: &gtk::Notebook, page: &gtk::Widget, (title, color): &TabStyle) {
    if let Some(title) = title {
        if let Some(label) = notebook.tab_label(page).and_then(|tab| crate::find_tab_label(&tab)) {
            label.set_text(title);
        }
    }
    crate::tab_color::set(notebook, page, color.as_deref());
}

fn is_default_title(title: &str, prefix: &str) -> bool {
    title
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(' '))
        .is_some_and(|number| number.parse::<u32>().is_ok())
}

fn capture_node(widget: &gtk::Widget) -> Option<Node> {
    if let Some(paned) = widget.downcast_ref::<gtk::Paned>() {
        return Some(Node::Split {
            vertical: paned.orientation() == gtk::Orientation::Vertical,
            ratio: split_ratio(paned),
            start: Box::new(capture_node(&paned.start_child()?)?),
            end: Box::new(capture_node(&paned.end_child()?)?),
        });
    }
    let terminal = crate::find_terminal_in_widget(widget)?;
    let (shell, foreground) = terminal_processes(&terminal)?;
    let cwd = process_cwd(foreground).or_else(|| process_cwd(shell));
    let command = (foreground != shell).then(|| process_command(foreground)).flatten();
    Some(Node::Panel { cwd, command })
}

// (kabuk, ön plandaki süreç grubu)
fn terminal_processes(terminal: &Terminal) -> Option<(i32, i32)> {
    let pty = terminal.pty()?;
    let fd = pty.fd().as_raw_fd();
    let (shell, foreground) = unsafe { (libc::tcgetsid(fd), libc::tcgetpgrp(fd)) };
    (shell > 0 && foreground > 0).then_some((shell, foreground))
}

fn process_cwd(pid: i32) -> Option<String> {
    let dir = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    if !dir.is_dir() {
        return None;
    }
    dir.into_os_string().into_string().ok()
}

fn process_command(pid: i32) -> Option<Vec<String>> {
    let mut args = parse_cmdline(&fs::read(format!("/proc/{pid}/cmdline")).ok()?)?;
    unwrap_node(&mut args);
    if program_name(&args) == "claude" {
        if let Some(id) = claude_conversation(pid) {
            resume_conversation(&mut args, &id);
        }
    }
    Some(args)
}

// codex ve gemini Node betiğidir; süreç listesinde "node …/codex" görünürler.
fn unwrap_node(args: &mut Vec<String>) {
    if program_name(args) != "node" {
        return;
    }
    let Some(script) = args.iter().skip(1).position(|arg| !arg.starts_with('-')) else { return };
    if ["codex", "gemini"].contains(&program_name(&args[script + 1..])) {
        args.drain(..=script);
    }
}

// Çalışan claude sürecinin açık konuşması. Kayıt eski bir süreçten kalmışsa ya da
// konuşma henüz diske yazılmamışsa None döner; olmayan konuşma sürdürülemez.
fn claude_conversation(pid: i32) -> Option<String> {
    let base = PathBuf::from(home_dir()?).join(".claude");
    let record = fs::read_to_string(base.join(format!("sessions/{pid}.json"))).ok()?;
    if json_string(&record, "procStart")? != process_start_time(pid as u32)? {
        return None;
    }
    let id = json_string(&record, "sessionId")?;
    if id.len() != 36 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    let file = format!("{id}.jsonl");
    fs::read_dir(base.join("projects"))
        .ok()?
        .flatten()
        .any(|project| project.path().join(&file).is_file())
        .then(|| id.to_string())
}

// Düz bir JSON nesnesindeki metin alanı; kaçış içeren değerler beklenmez.
fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let (_, rest) = json.split_once(&format!("\"{key}\""))?;
    let value = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    value.split_once('"').map(|(value, _)| value)
}

fn parse_cmdline(raw: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(raw).ok()?;
    let text = text.strip_suffix('\0').unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    let args: Vec<String> = text.split('\0').map(str::to_string).collect();
    // Kontrol karakteri terminale yazılınca tuş basımı gibi işlenir; böyle komutu saklama.
    if args.iter().any(|arg| arg.chars().any(char::is_control)) {
        return None;
    }
    Some(args)
}

// ── Komutun yeniden başlatılması ───────────────────────────────────────────

fn program_name(args: &[String]) -> &str {
    let program = args.first().map(String::as_str).unwrap_or("");
    program.rsplit('/').next().unwrap_or(program)
}

// Kabuğa yazılacak metin. Sonunda satır sonu varsa komut kendiliğinden çalışır,
// yoksa satırda bekler ve kullanıcı Enter'a basar.
fn restore_input(args: &[String], autorun: &[String], shell: &str) -> String {
    let name = program_name(args);
    let mut args = args.to_vec();
    let safe = match name {
        "claude" => prepare_claude(&mut args),
        "codex" => continue_latest(&mut args, &["resume", "--last"]),
        "gemini" => continue_latest(&mut args, &["--resume", "latest"]),
        "opencode" | "agy" => continue_latest(&mut args, &["--continue"]),
        "ssh" => ssh_is_interactive(&args),
        _ => true,
    };
    let line = args.iter().map(|arg| shell_quote(arg)).collect::<Vec<_>>().join(" ");
    if safe && quoting_is_known(shell) && autorun.iter().any(|allowed| allowed == name) {
        format!("{line}\n")
    } else {
        line
    }
}

// Panel açılınca kabuğa yazılacak metin; önizleme de aynı metni gösterir.
fn panel_input(cwd: Option<&str>, command: &[String], autorun: &[String], shell: &str) -> String {
    let mut input = restore_input(command, autorun, shell);
    // Klasör artık yoksa kabuk ev klasöründe açılır; komutu orada kendiliğinden çalıştırma.
    if !cwd.is_some_and(|dir| Path::new(dir).is_dir()) {
        input.truncate(input.trim_end_matches('\n').len());
    }
    input
}

// "Son konuşma" yerine belirli konuşmayı sürdürür. İstem içeren komuta dokunmaz.
fn resume_conversation(args: &mut Vec<String>, id: &str) {
    if !prepare_claude(&mut args.clone()) {
        return;
    }
    let mut kept = Vec::new();
    let mut rest = args.drain(..).peekable();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-c" | "--continue" => {}
            "-r" | "--resume" => {
                rest.next_if(|value| !value.starts_with('-'));
            }
            _ if arg.starts_with("--resume=") => {}
            _ => kept.push(arg),
        }
    }
    drop(rest);
    kept.extend(["--resume".to_string(), id.to_string()]);
    *args = kept;
}

// Argümansız açılmış yapay zekâ aracında klasördeki son sohbeti sürdürür. Argüman
// varsa komuta dokunmaz ve kendiliğinden başlatmaz; içinde istem olabilir.
fn continue_latest(args: &mut Vec<String>, options: &[&str]) -> bool {
    if args.len() == 1 {
        args.extend(options.iter().map(|option| option.to_string()));
    }
    args[1..].iter().eq(options.iter())
}

// Klasördeki son konuşmayı sürdürür. Komutta istem metni ya da tanınmayan bir
// argüman varsa false döner; istem ikinci kez gönderilmesin.
fn prepare_claude(args: &mut Vec<String>) -> bool {
    const VALUE_OPTIONS: [&str; 8] = [
        "--model", "--resume", "-r", "--permission-mode", "--settings", "--effort", "--agent",
        "--mcp-config",
    ];
    let mut resumes = false;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if !arg.starts_with('-') || arg == "--" || arg == "-p" || arg == "--print" {
            return false;
        }
        resumes |= matches!(arg, "-c" | "--continue" | "-r" | "--resume") || arg.starts_with("--resume=");
        let has_value = VALUE_OPTIONS.contains(&arg)
            && args.get(index + 1).is_some_and(|value| !value.starts_with('-'));
        index += if has_value { 2 } else { 1 };
    }
    if !resumes {
        args.push("--continue".to_string());
    }
    true
}

// Sunucu adından sonra argüman varsa uzakta komut çalışıyor demektir.
fn ssh_is_interactive(args: &[String]) -> bool {
    const VALUE_OPTIONS: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut index = 1;
    while let Some(arg) = args.get(index) {
        let Some(option) = arg.strip_prefix('-') else {
            return index + 1 == args.len();
        };
        let mut chars = option.chars();
        let takes_value = matches!((chars.next(), chars.next()), (Some(c), None) if VALUE_OPTIONS.contains(c));
        index += if takes_value { 2 } else { 1 };
    }
    false
}

// shell_quote çıktısını doğru okuduğu bilinen kabuklar.
fn quoting_is_known(shell: &str) -> bool {
    let name = shell.rsplit('/').next().unwrap_or(shell);
    ["sh", "bash", "zsh", "dash", "ksh", "fish"].contains(&name)
}

fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@%+,=".contains(c))
        && !arg.starts_with('=');
    if plain {
        return arg.to_string();
    }
    // Ters bölü tırnak dışında yazılır: fish onu tek tırnak içinde de kaçış sayar.
    let mut quoted = String::from("'");
    for c in arg.chars() {
        match c {
            '\'' => quoted.push_str(r"'\''"),
            '\\' => quoted.push_str(r"'\\'"),
            _ => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

// Metni, kabuk ilk çıktısını (istemini) verdikten kısa süre sonra yazar.
fn feed_when_ready(terminal: &Terminal, text: String) {
    let pending = Cell::new(Some(text));
    terminal.connect_contents_changed(move |terminal| {
        if terminal.pty().is_none() {
            return;
        }
        let Some(text) = pending.take() else { return };
        let terminal = terminal.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(300), move || {
            if let Some(terminal) = terminal.upgrade() {
                terminal.feed_child(text.as_bytes());
            }
        });
    });
}

// ── Bölme oranı ────────────────────────────────────────────────────────────

thread_local! {
    // Henüz ekrana gelmemiş (boyutu belli olmayan) bölmelerin uygulanacak oranı.
    static PENDING_RATIOS: RefCell<Vec<(glib::WeakRef<gtk::Paned>, f64)>> =
        const { RefCell::new(Vec::new()) };
}

pub fn pending_ratio(paned: &gtk::Paned) -> Option<f64> {
    PENDING_RATIOS.with_borrow(|pending| {
        pending
            .iter()
            .find(|(weak, _)| weak.upgrade().as_ref() == Some(paned))
            .map(|(_, ratio)| *ratio)
    })
}

pub fn has_size(paned: &gtk::Paned) -> bool {
    let max = paned.max_position();
    max > 0 && max < i32::MAX
}

fn split_ratio(paned: &gtk::Paned) -> f64 {
    if let Some(ratio) = pending_ratio(paned) {
        return ratio;
    }
    if !has_size(paned) {
        return 0.5;
    }
    let ratio = f64::from(paned.position()) / f64::from(paned.max_position());
    // Birkaç piksellik oynamalar dosyayı yeniden yazdırmasın.
    (ratio * 1000.0).round() / 1000.0
}

pub fn apply_ratio_when_sized(paned: &gtk::Paned, ratio: f64) {
    PENDING_RATIOS.with_borrow_mut(|pending| {
        pending.retain(|(weak, _)| weak.upgrade().is_some());
        pending.push((paned.downgrade(), ratio.clamp(0.02, 0.98)));
    });
    paned.connect_max_position_notify(|paned| {
        if !has_size(paned) || pending_ratio(paned).is_none() {
            return;
        }
        // Bildirim boyutlandırma sırasında gelir; konumu hemen ardından ver.
        let weak = paned.downgrade();
        glib::idle_add_local_once(move || {
            let Some(paned) = weak.upgrade() else { return };
            let Some(ratio) = pending_ratio(&paned) else { return };
            if !has_size(&paned) {
                return;
            }
            paned.set_position((ratio * f64::from(paned.max_position())).round() as i32);
            PENDING_RATIOS.with_borrow_mut(|pending| {
                pending.retain(|(weak, _)| weak.upgrade().is_some_and(|other| other != paned));
            });
        });
    });
}

// ── Geri yükleme ───────────────────────────────────────────────────────────

fn build_node(node: &Node, config: &Rc<RefCell<Config>>, autorun: &[String]) -> gtk::Widget {
    match node {
        Node::Panel { cwd, command } => {
            let widget = crate::create_terminal_widget(&config.borrow(), cwd.clone());
            crate::attach_font_scroll_handler(&widget.terminal, config);
            if let Some(command) = command {
                let input = panel_input(cwd.as_deref(), command, autorun, &config.borrow().shell);
                feed_when_ready(&widget.terminal, input);
            }
            widget.scrolled.upcast()
        }
        Node::Split { vertical, ratio, start, end } => {
            let orientation = if *vertical {
                gtk::Orientation::Vertical
            } else {
                gtk::Orientation::Horizontal
            };
            let paned = crate::new_split(orientation);
            paned.set_start_child(Some(&build_node(start, config, autorun)));
            paned.set_end_child(Some(&build_node(end, config, autorun)));
            apply_ratio_when_sized(&paned, *ratio);
            paned.upcast()
        }
    }
}

// Sekmeleri pencereye ekler. Pencerede yalnız ev klasöründe boş duran tek panel
// varsa onun yerini alır; başka açık iş varsa ona dokunmaz.
fn restore(
    session: &Session,
    notebook: &gtk::Notebook,
    config: &Rc<RefCell<Config>>,
    counter: &Rc<Cell<u32>>,
) {
    let blank_page = blank_page(notebook, &config.borrow());
    let autorun = config.borrow().session_autorun.clone();
    let pages: Vec<gtk::Box> = session
        .tabs
        .iter()
        .map(|tab| open_tab(tab, notebook, config, counter, &autorun))
        .collect();

    let Some(active) = pages.get(session.active_tab as usize).or(pages.first()) else { return };
    if let Some(index) = blank_page.and_then(|page| notebook.page_num(&page)) {
        notebook.remove_page(Some(index));
    }
    if let Some(index) = notebook.page_num(active) {
        notebook.set_current_page(Some(index));
        crate::focus_terminal_in_page(notebook, index);
    }
}

// Pencerede yalnız ev klasöründe boş duran tek panel varsa onun sekmesi.
fn blank_page(notebook: &gtk::Notebook, config: &Config) -> Option<gtk::Widget> {
    capture(notebook, config)
        .filter(Session::is_trivial)
        .and_then(|_| notebook.nth_page(Some(0)))
}

fn open_tab(
    tab: &Tab,
    notebook: &gtk::Notebook,
    config: &Rc<RefCell<Config>>,
    counter: &Rc<Cell<u32>>,
    autorun: &[String],
) -> gtk::Box {
    let panel = build_node(&tab.root, config, autorun);
    let page = crate::append_tab(notebook, config, counter, &panel);
    set_tab_style(notebook, page.upcast_ref(), &(tab.title.clone(), tab.color.clone()));
    page
}

// ── Kapatılan sekmeyi geri açma ────────────────────────────────────────────
// Fikir: Desp4le, https://github.com/alikaya/termilyon/pull/1

thread_local! {
    // (sekme sırası, sekme); yalnız bellekte, pencere kapanınca unutulur.
    static CLOSED_TABS: RefCell<Vec<(u32, Tab)>> = const { RefCell::new(Vec::new()) };
}

// Sekme kaldırılmadan önce çağrılır.
pub fn remember_closed_tab(notebook: &gtk::Notebook, page: &gtk::Widget, config: &Config) {
    let Some(index) = notebook.page_num(page) else { return };
    if let Some(tab) = capture_tab(notebook, page, config) {
        push_closed(index, tab);
    }
}

// Bölmeden kapatılan panel yeni sekme olarak geri açılır.
pub fn remember_closed_panel(panel: &gtk::ScrolledWindow) {
    let index = crate::find_parent_notebook(panel.upcast_ref()).and_then(|notebook| notebook.current_page());
    if let Some(root) = capture_node(panel.upcast_ref()) {
        push_closed(index.map_or(0, |index| index + 1), Tab { title: None, color: None, root });
    }
}

fn push_closed(index: u32, tab: Tab) {
    CLOSED_TABS.with_borrow_mut(|closed| {
        closed.push((index, tab));
        if closed.len() > CLOSED_TABS_KEEP {
            closed.remove(0);
        }
    });
}

// En son kapatılan sekmeyi yerine açar. Komutlar yazılır ama hiçbiri kendiliğinden çalışmaz.
pub fn reopen_closed_tab(
    notebook: &gtk::Notebook,
    config: &Rc<RefCell<Config>>,
    counter: &Rc<Cell<u32>>,
) {
    let Some((index, tab)) = CLOSED_TABS.with_borrow_mut(Vec::pop) else { return };
    let blank_page = blank_page(notebook, &config.borrow());
    let page = open_tab(&tab, notebook, config, counter, &[]);
    if let Some(blank) = blank_page.and_then(|page| notebook.page_num(&page)) {
        notebook.remove_page(Some(blank));
    }
    notebook.reorder_child(&page, Some(index.min(notebook.n_pages() - 1)));
    if let Some(index) = notebook.page_num(&page) {
        notebook.set_current_page(Some(index));
        crate::focus_terminal_in_page(notebook, index);
    }
}

// ── Dosyalar ───────────────────────────────────────────────────────────────

fn sessions_path() -> Option<PathBuf> {
    ProjectDirs::from("", "", "termilyon").map(|dirs| dirs.config_dir().join("sessions.toml"))
}

fn autosave_dir() -> Option<PathBuf> {
    ProjectDirs::from("", "", "termilyon")
        .and_then(|dirs| dirs.state_dir().map(|dir| dir.join("autosave")))
}

// Komutlarda gizli bilgi bulunabilir: dosya yalnız sahibince okunur. Yarım dosya
// kalmaması için önce geçici dosyaya yazılır.
fn write_private(path: &Path, content: &str) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension(format!("tmp{}", std::process::id()));
        let _ = fs::remove_file(&temp);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    };
    write().map_err(|err| format!("{}: {err}", path.display()))
}

fn load_sessions(path: &Path) -> Result<Vec<Session>, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    toml::from_str::<SessionsFile>(&content)
        .map(|file| file.sessions)
        .map_err(|err| format!("{}: {err}", path.display()))
}

// Dosyayı her değişiklikte yeniden okur; başka bir pencerenin kaydettiği oturum
// ezilmesin. Dosya okunamıyorsa üzerine yazmaz.
fn update_sessions(path: &Path, change: impl FnOnce(&mut Vec<Session>)) -> Result<(), String> {
    let mut sessions = load_sessions(path)?;
    change(&mut sessions);
    let content = toml::to_string(&SessionsFile { sessions }).map_err(|err| err.to_string())?;
    write_private(path, &content)
}

// ── Otomatik kayıt ─────────────────────────────────────────────────────────

// /proc/<pid>/stat içindeki başlangıç anı; pid yeniden kullanılsa bile süreci ayırt eder.
fn process_start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(19).map(str::to_string)
}

// Aynı süreçte birden çok pencere olabilir; ilki dışındakilerin adına sıra eklenir.
fn autosave_path() -> Option<PathBuf> {
    thread_local! {
        static WINDOWS: Cell<u32> = const { Cell::new(0) };
    }
    let window = WINDOWS.replace(WINDOWS.get() + 1);
    let suffix = if window == 0 { String::new() } else { format!("-{window}") };
    let pid = std::process::id();
    Some(autosave_dir()?.join(format!("{pid}-{}{suffix}.toml", process_start_time(pid)?)))
}

fn belongs_to_running_window(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.split_once('-'))
        .and_then(|(pid, start)| Some((pid.parse::<u32>().ok()?, start.split('-').next()?)))
        .is_some_and(|(pid, start)| process_start_time(pid).as_deref() == Some(start))
}

// Kapanmış pencerelerin otomatik kayıtları, en yenisi başta.
fn closed_autosaves() -> Vec<(PathBuf, i64)> {
    let Some(entries) = autosave_dir().and_then(|dir| fs::read_dir(dir).ok()) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, i64)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "toml" || belongs_to_running_window(&path) {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((path, modified.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64))
        })
        .collect();
    files.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    files
}

pub fn start_autosave(
    window: &gtk::ApplicationWindow,
    notebook: &gtk::Notebook,
    config: &Rc<RefCell<Config>>,
) {
    for (path, _) in closed_autosaves().into_iter().skip(AUTOSAVE_KEEP) {
        let _ = fs::remove_file(path);
    }

    let Some(path) = autosave_path() else { return };
    let path_on_close = path.clone();
    let last_saved: RefCell<Option<Session>> = RefCell::new(None);
    let notebook = notebook.downgrade();
    let weak_notebook = notebook.clone();
    let config = config.clone();
    let save = Rc::new(move || {
        let Some(notebook) = notebook.upgrade() else { return false };
        // Her seferinde okunur; ayar yeniden yüklenince hemen geçerli olur.
        if !config.borrow().session_autosave {
            return true;
        }
        let Some(session) = capture(&notebook, &config.borrow()) else { return true };
        if last_saved.borrow().as_ref() == Some(&session) {
            return true;
        }
        let result = if session.is_trivial() {
            let _ = fs::remove_file(&path);
            Ok(())
        } else {
            toml::to_string(&session)
                .map_err(|err| err.to_string())
                .and_then(|content| write_private(&path, &content))
        };
        match result {
            Ok(()) => *last_saved.borrow_mut() = Some(session),
            Err(err) => eprintln!("session autosave failed: {err}"),
        }
        true
    });

    let save_on_close = save.clone();
    let notebook = weak_notebook;
    window.connect_close_request(move |_| {
        // Bütün panelleri başka pencereye taşınan pencerenin saklanacak oturumu kalmaz.
        if notebook.upgrade().is_some_and(|notebook| notebook.n_pages() == 0) {
            let _ = fs::remove_file(&path_on_close);
        } else {
            save_on_close();
        }
        glib::Propagation::Proceed
    });
    glib::timeout_add_seconds_local(AUTOSAVE_INTERVAL_SECS, move || {
        if save() { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
    });
}

// ── Önizleme ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

// Panelleri kayıttaki oranlarla verilen alana yerleştirir.
fn panel_rects<'a>(node: &'a Node, area: Rect, out: &mut Vec<(&'a Node, Rect)>) {
    let Node::Split { vertical, ratio, start, end } = node else {
        out.push((node, area));
        return;
    };
    let (mut first, mut second) = (area, area);
    if *vertical {
        first.height = (area.height * ratio).round();
        second.y += first.height;
        second.height -= first.height;
    } else {
        first.width = (area.width * ratio).round();
        second.x += first.width;
        second.width -= first.width;
    }
    panel_rects(start, first, out);
    panel_rects(end, second, out);
}

struct PanelInfo {
    folder: String,
    command: Option<PanelCommand>,
}

// Panelin klasörü ve çalışan programı; kabuk boştaysa program boş metindir.
pub fn panel_summary(terminal: &Terminal) -> (String, String) {
    let info = capture_node(terminal.upcast_ref()).and_then(|node| panel_info(&node, &[], ""));
    let Some(info) = info else { return Default::default() };
    (info.folder, info.command.map(|command| command.program).unwrap_or_default())
}

struct PanelCommand {
    program: String,
    // Programdan sonra gelen, kabuğa yazılacak metin
    rest: String,
    line: String,
    // false ise satırda bekler, kullanıcı Enter'a basar
    starts_itself: bool,
}

impl PanelCommand {
    fn badge(&self, long: bool) -> &'static str {
        match (self.starts_itself, long) {
            (true, true) => "▶ auto",
            (true, false) => "▶",
            (false, true) => "⏎ waits for Enter",
            (false, false) => "⏎",
        }
    }
}

fn panel_info(node: &Node, autorun: &[String], shell: &str) -> Option<PanelInfo> {
    let Node::Panel { cwd, command } = node else { return None };
    let folder = match (cwd, home_dir()) {
        (None, _) => "~".to_string(),
        (Some(dir), _) if !Path::new(dir).is_dir() => format!("{dir} (missing folder)"),
        (Some(dir), Some(home)) => match dir.strip_prefix(&home) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
            _ => dir.clone(),
        },
        (Some(dir), None) => dir.clone(),
    };
    let command = command.as_ref().map(|args| {
        let input = panel_input(cwd.as_deref(), args, autorun, shell);
        let line = input.trim_end_matches('\n').to_string();
        let quoted = args.first().map(|arg| shell_quote(arg)).unwrap_or_default();
        PanelCommand {
            program: program_name(args).to_string(),
            rest: line.strip_prefix(&quoted).unwrap_or_default().trim_start().to_string(),
            starts_itself: input.ends_with('\n'),
            line,
        }
    });
    Some(PanelInfo { folder, command })
}

// Önizleme kartlarının görünümü; paneller terminalin renklerini kullanır.
pub fn preview_css(
    background: &gdk::RGBA,
    foreground: &gdk::RGBA,
    accent: &gdk::RGBA,
    automatic: &gdk::RGBA,
    waiting: &gdk::RGBA,
) -> String {
    let mut background = *background;
    background.set_alpha(1.0);
    format!(
        ".session-card {{ padding: 8px; border-radius: 12px; border: 1px solid alpha(currentColor, 0.12);\
           background-color: alpha(currentColor, 0.05); }}\
         .session-card.active {{ border-color: {accent}; }}\
         .session-card-title {{ font-weight: bold; }}\
         .session-badge {{ padding: 1px 8px; border-radius: 9px; font-size: 0.8em; font-weight: bold; }}\
         .session-badge.active {{ color: {accent}; background-color: alpha({accent}, 0.18); }}\
         .session-badge.automatic {{ color: {automatic}; background-color: alpha({automatic}, 0.18); }}\
         .session-badge.waiting {{ color: {waiting}; background-color: alpha({waiting}, 0.18); }}\
         .session-tile {{ margin: 2px; border-radius: 8px; background-color: {background}; color: {foreground}; }}\
         .session-tile.filled {{ padding: 4px 10px; }}\
         .session-tile-command {{ font-family: monospace; font-size: 0.95em; }}\
         .session-tile-folder {{ font-size: 0.85em; }}\
         .session-faded {{ opacity: 0.65; }}"
    )
}

fn preview_label(text: &str, classes: &[&str]) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    for class in classes {
        label.add_css_class(class);
    }
    label
}

fn preview_badge(text: &str, class: &str) -> gtk::Label {
    let badge = gtk::Label::new(Some(text));
    badge.add_css_class("session-badge");
    badge.add_css_class(class);
    badge.set_valign(gtk::Align::Center);
    badge
}

// Tek panelin kutusu. `size` sütun ve satır sayısıdır. Küçük kutuya sığmayan yazı
// bütün sütunları büyütür; bu yüzden yer azaldıkça ayrıntı atılır, ipucunda kalır.
fn preview_tile(info: &PanelInfo, size: Rect) -> gtk::Box {
    let tile = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tile.add_css_class("session-tile");
    tile.set_overflow(gtk::Overflow::Hidden);
    tile.set_tooltip_text(Some(&match &info.command {
        Some(command) => format!("{}\n{}\n{}", info.folder, command.line, command.badge(true)),
        None => info.folder.clone(),
    }));
    if size.width < 12.0 || size.height < 11.0 {
        return tile;
    }
    tile.add_css_class("filled");
    let wide = size.width >= 45.0;
    let two_lines = size.height >= 18.0;

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.set_vexpand(true);
    content.set_valign(gtk::Align::Center);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let title = preview_label("", &["session-tile-command"]);
    title.set_hexpand(true);
    title.set_max_width_chars(1);
    match &info.command {
        Some(command) => title.set_markup(&format!(
            "<b>{}</b> <span alpha=\"65%\">{}</span>",
            glib::markup_escape_text(&command.program),
            glib::markup_escape_text(&command.rest),
        )),
        None => {
            title.set_text("Idle shell");
            title.add_css_class("session-faded");
        }
    }
    top.append(&title);
    let folder = preview_label(&info.folder, &["session-tile-folder", "session-faded"]);
    if !two_lines && wide {
        folder.set_max_width_chars(28);
        top.append(&folder);
    }
    if let Some(command) = info.command.as_ref().filter(|_| size.width >= 20.0) {
        let class = if command.starts_itself { "automatic" } else { "waiting" };
        top.append(&preview_badge(command.badge(wide), class));
    }
    content.append(&top);
    if two_lines {
        folder.set_max_width_chars(1);
        content.append(&folder);
    }
    tile.append(&content);
    tile
}

fn render_preview(container: &gtk::Box, session: Option<&Session>, config: &Config) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    let Some(session) = session else { return };
    for (index, tab) in session.tabs.iter().enumerate() {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card.add_css_class("session-card");
        card.set_vexpand(true);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.set_margin_start(4);
        header.set_margin_end(4);
        let title = tab.title.clone().unwrap_or_else(|| format!("Tab {}", index + 1));
        header.append(&preview_label(&title, &["session-card-title"]));
        if index == session.active_tab as usize {
            card.add_css_class("active");
            header.append(&preview_badge("Active", "active"));
        }
        let panels = preview_label(
            &count(tab.root.panel_count(), "panel"),
            &["session-tile-folder", "session-faded"],
        );
        panels.set_hexpand(true);
        panels.set_halign(gtk::Align::End);
        header.append(&panels);
        card.append(&header);

        let area = Rect { x: 0.0, y: 0.0, width: PREVIEW_COLUMNS, height: PREVIEW_ROWS };
        let mut panels = Vec::new();
        panel_rects(&tab.root, area, &mut panels);
        let grid = gtk::Grid::new();
        grid.set_column_homogeneous(true);
        grid.set_row_homogeneous(true);
        grid.set_hexpand(true);
        grid.set_vexpand(true);
        grid.set_size_request(-1, PREVIEW_TAB_HEIGHT);
        for (panel, rect) in panels {
            let Some(info) = panel_info(panel, &config.session_autorun, &config.shell) else { continue };
            let span = |size: f64| (size as i32).max(1);
            grid.attach(
                &preview_tile(&info, rect),
                rect.x as i32,
                rect.y as i32,
                span(rect.width),
                span(rect.height),
            );
        }
        card.append(&grid);
        container.append(&card);
    }
}

// ── Oturum paneli ──────────────────────────────────────────────────────────

struct Entry {
    title: String,
    session: Session,
    // Otomatik kayıtsa dosyası; adlandırılmış oturumlar sessions.toml içindedir.
    autosave: Option<PathBuf>,
}

fn load_entries(path: &Path) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = load_sessions(path)?
        .into_iter()
        .map(|session| Entry {
            title: format!("{}  —  {}", session.name, session.summary()),
            session,
            autosave: None,
        })
        .collect();
    for (path, modified) in closed_autosaves().into_iter().take(AUTOSAVE_KEEP) {
        let Some(session) = fs::read_to_string(&path)
            .ok()
            .and_then(|content| toml::from_str::<Session>(&content).ok())
        else {
            continue;
        };
        let time = glib::DateTime::from_unix_local(modified)
            .and_then(|time| time.format("%d.%m.%Y %H:%M"))
            .map(|text| text.to_string())
            .unwrap_or_default();
        entries.push(Entry {
            title: format!("Last session {time}  —  {}", session.summary()),
            session,
            autosave: Some(path),
        });
    }
    Ok(entries)
}

fn populate_list(list_box: &gtk::ListBox, entries: &[Entry]) {
    while let Some(row) = list_box.row_at_index(0) {
        list_box.remove(&row);
    }
    for entry in entries {
        let label = preview_label(&entry.title, &[]);
        label.set_tooltip_text(Some(&entry.title));
        label.set_margin_top(6);
        label.set_margin_bottom(6);
        label.set_margin_start(8);
        label.set_margin_end(8);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&label));
        list_box.append(&row);
    }
    list_box.select_row(list_box.row_at_index(0).as_ref());
}

pub fn show_session_manager_dialog(
    window: &gtk::ApplicationWindow,
    notebook: &gtk::Notebook,
    config: &Rc<RefCell<Config>>,
    counter: &Rc<Cell<u32>>,
) {
    let Some(path) = sessions_path() else { return };
    let entries = match load_entries(&path) {
        Ok(entries) => Rc::new(RefCell::new(entries)),
        Err(err) => {
            crate::show_error_dialog(window.upcast_ref(), &format!("Could not read sessions: {err}"));
            return;
        }
    };

    let dialog = gtk::Dialog::new();
    dialog.set_title(Some("Sessions"));
    dialog.set_modal(true);
    dialog.set_transient_for(Some(window));
    dialog.set_default_size(480, 340);

    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let save_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name_entry = gtk::Entry::new();
    name_entry.set_placeholder_text(Some("Session name..."));
    name_entry.set_hexpand(true);
    let save_btn = gtk::Button::with_label("Save");
    save_box.append(&name_entry);
    save_box.append(&save_btn);
    content.append(&save_box);

    let list_box = gtk::ListBox::new();
    list_box.set_selection_mode(gtk::SelectionMode::Single);
    list_box.set_activate_on_single_click(false);
    list_box.set_vexpand(true);
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_child(Some(&list_box));
    scrolled.set_vexpand(true);
    scrolled.set_hexpand(true);
    scrolled.set_min_content_height(200);
    let main_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    main_box.append(&scrolled);
    content.append(&main_box);
    populate_list(&list_box, &entries.borrow());

    let preview = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let preview_scrolled = gtk::ScrolledWindow::new();
    preview_scrolled.set_child(Some(&preview));
    // Dört sekme kaydırmadan sığar; pencere bu en küçük boyuta göre büyür.
    preview_scrolled.set_min_content_width(560);
    preview_scrolled.set_min_content_height(520);
    preview_scrolled.set_hexpand(true);
    preview_scrolled.set_visible(false);
    main_box.append(&preview_scrolled);

    let btn_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    btn_box.set_margin_top(4);
    btn_box.set_halign(gtk::Align::End);
    let preview_btn = gtk::ToggleButton::with_label("Preview");
    let restore_btn = gtk::Button::with_label("Restore");
    let delete_btn = gtk::Button::with_label("Delete");
    let close_btn = gtk::Button::with_label("Close");
    btn_box.append(&preview_btn);
    btn_box.append(&restore_btn);
    btn_box.append(&delete_btn);
    btn_box.append(&close_btn);
    content.append(&btn_box);

    let update_preview = {
        let list_box = list_box.clone();
        let entries = entries.clone();
        let config = config.clone();
        let preview_btn = preview_btn.clone();
        Rc::new(move || {
            if !preview_btn.is_active() {
                return;
            }
            let entries = entries.borrow();
            let entry = list_box.selected_row().and_then(|row| entries.get(row.index() as usize));
            render_preview(&preview, entry.map(|entry| &entry.session), &config.borrow());
        })
    };
    {
        let update_preview = update_preview.clone();
        let dialog = dialog.clone();
        let size_before = Cell::new(dialog.default_size());
        preview_btn.connect_toggled(move |button| {
            let open = button.is_active();
            if open {
                size_before.set(dialog.default_size());
            }
            scrolled.set_hexpand(!open);
            scrolled.set_size_request(if open { 340 } else { -1 }, -1);
            preview_scrolled.set_visible(open);
            if !open {
                let (width, height) = size_before.get();
                dialog.set_default_size(width, height);
            }
            update_preview();
        });
    }
    list_box.connect_row_selected(move |_, _| update_preview());

    // Listeyi diskten tazeler; hata varsa gösterir.
    let refresh = {
        let dialog = dialog.clone();
        let list_box = list_box.clone();
        let entries = entries.clone();
        let path = path.clone();
        Rc::new(move |result: Result<(), String>| {
            match result.and_then(|()| load_entries(&path)) {
                Ok(loaded) => {
                    // Önizleme seçim değişince entries'i okur; önce o güncellensin.
                    *entries.borrow_mut() = loaded;
                    populate_list(&list_box, &entries.borrow());
                }
                Err(err) => crate::show_error_dialog(dialog.upcast_ref(), &format!("Could not save session: {err}")),
            }
        })
    };

    // Save: aynı adlı oturum varsa güncellenir
    let save = {
        let notebook = notebook.clone();
        let config = config.clone();
        let name_entry = name_entry.clone();
        let refresh = refresh.clone();
        let path = path.clone();
        Rc::new(move || {
            let name = name_entry.text().trim().to_string();
            if name.is_empty() {
                name_entry.grab_focus();
                return;
            }
            let Some(mut session) = capture(&notebook, &config.borrow()) else { return };
            session.name = name;
            let result = update_sessions(&path, |sessions| {
                match sessions.iter_mut().find(|saved| saved.name == session.name) {
                    Some(saved) => *saved = session,
                    None => sessions.push(session),
                }
            });
            if result.is_ok() {
                name_entry.set_text("");
            }
            refresh(result);
        })
    };
    {
        let save = save.clone();
        save_btn.connect_clicked(move |_| save());
    }
    name_entry.connect_activate(move |_| save());

    let restore_selected = {
        let dialog = dialog.clone();
        let list_box = list_box.clone();
        let entries = entries.clone();
        let notebook = notebook.clone();
        let config = config.clone();
        let counter = counter.clone();
        Rc::new(move || {
            let Some(row) = list_box.selected_row() else { return };
            let session = entries.borrow().get(row.index() as usize).map(|entry| entry.session.clone());
            let Some(session) = session else { return };
            dialog.close();
            restore(&session, &notebook, &config, &counter);
        })
    };
    {
        let restore_selected = restore_selected.clone();
        restore_btn.connect_clicked(move |_| restore_selected());
    }
    list_box.connect_row_activated(move |_, _| restore_selected());

    let delete_selected = {
        let list_box = list_box.clone();
        let entries = entries.clone();
        Rc::new(move || {
            let Some(row) = list_box.selected_row() else { return };
            let result = {
                let entries = entries.borrow();
                let Some(entry) = entries.get(row.index() as usize) else { return };
                match &entry.autosave {
                    Some(file) => fs::remove_file(file).map_err(|err| err.to_string()),
                    None => update_sessions(&path, |sessions| {
                        sessions.retain(|saved| saved.name != entry.session.name);
                    }),
                }
            };
            refresh(result);
        })
    };
    {
        let delete_selected = delete_selected.clone();
        delete_btn.connect_clicked(move |_| delete_selected());
    }
    {
        // Yalnız listede; ad kutusunda Delete metin siler, Space boşluk yazar
        let ctrl = gtk::EventControllerKey::new();
        // Space'i listenin kendi kısayolundan önce yakala
        ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
        ctrl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Delete {
                delete_selected();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::space {
                preview_btn.set_active(!preview_btn.is_active());
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        list_box.add_controller(ctrl);
    }
    {
        let dialog = dialog.clone();
        close_btn.connect_clicked(move |_| dialog.close());
    }

    dialog.present();
    match list_box.selected_row() {
        Some(row) => row.grab_focus(),
        None => name_entry.grab_focus(),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_string).collect()
    }

    fn input(line: &str) -> String {
        restore_input(&args(line), &args("claude nvim htop ssh"), "/bin/zsh")
    }

    fn panel(cwd: &str, command: Option<&str>) -> Node {
        Node::Panel { cwd: Some(cwd.to_string()), command: command.map(args) }
    }

    fn sample() -> Session {
        Session {
            name: "iş \"günü\"".to_string(),
            active_tab: 1,
            tabs: vec![
                Tab { title: None, color: None, root: panel("/tmp", Some("htop")) },
                Tab {
                    title: Some("sunucu".to_string()),
                    color: Some("green".to_string()),
                    root: Node::Split {
                        vertical: false,
                        ratio: 0.3,
                        start: Box::new(panel("/usr", None)),
                        end: Box::new(Node::Split {
                            vertical: true,
                            ratio: 0.7,
                            start: Box::new(Node::Panel { cwd: None, command: None }),
                            end: Box::new(panel("/etc", None)),
                        }),
                    },
                },
            ],
        }
    }

    #[test]
    fn sessions_survive_toml_round_trip() {
        let file = SessionsFile { sessions: vec![sample(), sample()] };
        let text = toml::to_string(&file).unwrap();
        assert_eq!(toml::from_str::<SessionsFile>(&text).unwrap().sessions, file.sessions);
        let text = toml::to_string(&sample()).unwrap();
        assert_eq!(toml::from_str::<Session>(&text).unwrap(), sample());
    }

    #[test]
    fn only_listed_programs_run_by_themselves() {
        assert_eq!(input("nvim src/main.rs"), "nvim src/main.rs\n");
        assert_eq!(input("/usr/bin/htop"), "/usr/bin/htop\n");
        assert_eq!(input("git push"), "git push");
        assert_eq!(input("rm -rf build"), "rm -rf build");
    }

    #[test]
    fn claude_continues_without_resending_prompt() {
        assert_eq!(input("claude"), "claude --continue\n");
        assert_eq!(input("claude --dangerously-skip-permissions -c"), "claude --dangerously-skip-permissions -c\n");
        assert_eq!(input("claude --resume abc"), "claude --resume abc\n");
        assert_eq!(input("claude --model opus"), "claude --model opus --continue\n");
        assert_eq!(input("claude düzelt"), "claude 'düzelt'");
        assert_eq!(input("claude -p"), "claude -p");
    }

    #[test]
    fn claude_resumes_the_open_conversation() {
        let resumed = |line: &str| {
            let mut args = args(line);
            resume_conversation(&mut args, "ID");
            args.join(" ")
        };
        assert_eq!(resumed("claude"), "claude --resume ID");
        assert_eq!(resumed("claude --model opus -c"), "claude --model opus --resume ID");
        assert_eq!(resumed("claude -r eski --verbose"), "claude --verbose --resume ID");
        assert_eq!(resumed("claude --resume=eski"), "claude --resume ID");
        // İstem ikinci kez gönderilmesin
        assert_eq!(resumed("claude düzelt"), "claude düzelt");
        assert_eq!(input("claude --resume ID"), "claude --resume ID\n");
    }

    #[test]
    fn other_assistants_continue_their_latest_chat() {
        let auto = |line: &str| {
            let tools = ["codex", "gemini", "opencode"].map(String::from);
            restore_input(&args(line), &tools, "/bin/zsh")
        };
        assert_eq!(auto("codex"), "codex resume --last\n");
        assert_eq!(auto("codex resume --last"), "codex resume --last\n");
        assert_eq!(auto("gemini"), "gemini --resume latest\n");
        assert_eq!(auto("opencode"), "opencode --continue\n");
        assert_eq!(auto("codex düzelt"), "codex 'düzelt'");

        let mut script = args("node --no-warnings /usr/bin/codex");
        unwrap_node(&mut script);
        assert_eq!(script, args("/usr/bin/codex"));
        let mut other = args("node server.js");
        unwrap_node(&mut other);
        assert_eq!(other, args("node server.js"));
    }

    #[test]
    fn json_text_fields_are_read() {
        let json = r#"{"pid":7,"sessionId":"ab-1", "procStart" : "42","n":3}"#;
        assert_eq!(json_string(json, "sessionId"), Some("ab-1"));
        assert_eq!(json_string(json, "procStart"), Some("42"));
        assert_eq!(json_string(json, "pid"), None);
        assert_eq!(json_string(json, "yok"), None);
    }

    #[test]
    fn sessions_without_color_still_load() {
        let tab: Tab = toml::from_str("[root]\ntype = \"panel\"\ncwd = \"/tmp\"\n").unwrap();
        assert_eq!(tab, Tab { title: None, color: None, root: panel("/tmp", None) });
    }

    #[test]
    fn ssh_with_remote_command_waits_for_enter() {
        assert_eq!(input("ssh ali@host"), "ssh ali@host\n");
        assert_eq!(input("ssh -p 2222 ali@host"), "ssh -p 2222 ali@host\n");
        assert_eq!(input("ssh -tt -i key host"), "ssh -tt -i key host\n");
        assert_eq!(input("ssh host reboot"), "ssh host reboot");
    }

    #[test]
    fn commands_are_quoted_and_control_characters_rejected() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(id)"), "'$(id)'");
        assert_eq!(shell_quote("~"), "'~'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote(r"a\b"), r"'a'\\'b'");
        assert_eq!(parse_cmdline(b"nvim\0a b\0"), Some(vec!["nvim".into(), "a b".into()]));
        assert_eq!(parse_cmdline(b"sh\0-c\0a\nb\0"), None);
        assert_eq!(parse_cmdline(b""), None);
    }

    #[test]
    fn unknown_shell_waits_for_enter() {
        assert_eq!(restore_input(&args("htop"), &args("htop"), "/usr/bin/nu"), "htop");
        assert_eq!(restore_input(&args("htop"), &args("htop"), "/usr/bin/fish"), "htop\n");
    }

    // Tırnaklanan metin, kurulu her kabukta tek ve aynı argüman olarak okunmalı.
    #[test]
    fn installed_shells_read_quoted_arguments_back() {
        let samples = [r"\'; echo KACTI; '", r"\", r"a\\'b", "$(id) `id` ~ *", "it's", r"son\"];
        for shell in ["sh", "bash", "zsh", "dash", "fish"] {
            for sample in samples {
                let script = format!("printf %s {}", shell_quote(sample));
                let Ok(output) = std::process::Command::new(shell).args(["-c", &script]).output() else {
                    continue;
                };
                assert_eq!(String::from_utf8_lossy(&output.stdout), sample, "{shell}: {script}");
            }
        }
    }

    #[test]
    fn preview_places_panels_by_ratio() {
        let session = sample();
        let mut panels = Vec::new();
        let area = Rect { x: 0.0, y: 0.0, width: 100.0, height: 50.0 };
        panel_rects(&session.tabs[1].root, area, &mut panels);
        let rects: Vec<Rect> = panels.iter().map(|(_, rect)| *rect).collect();
        assert_eq!(
            rects,
            vec![
                Rect { x: 0.0, y: 0.0, width: 30.0, height: 50.0 },
                Rect { x: 30.0, y: 0.0, width: 70.0, height: 35.0 },
                Rect { x: 30.0, y: 35.0, width: 70.0, height: 15.0 },
            ]
        );
    }

    #[test]
    fn preview_marks_commands_that_start_by_themselves() {
        let info = |node: &Node| panel_info(node, &args("claude htop"), "/bin/zsh").unwrap();
        let check = |cwd: &str, command: &str| {
            let command = info(&panel(cwd, Some(command))).command.unwrap();
            (command.program, command.rest, command.starts_itself)
        };
        let expected = |program: &str, rest: &str, starts| (program.to_string(), rest.to_string(), starts);
        assert_eq!(check("/tmp", "htop"), expected("htop", "", true));
        assert_eq!(check("/tmp", "/usr/bin/make -j 4"), expected("make", "-j 4", false));
        assert_eq!(check("/tmp", "claude"), expected("claude", "--continue", true));
        assert_eq!(check("/yok-boyle", "htop"), expected("htop", "", false));
        assert_eq!(info(&panel("/yok-boyle", None)).folder, "/yok-boyle (missing folder)");
        assert_eq!(info(&panel(&home_dir().unwrap(), None)).folder, "~");
    }

    #[test]
    fn default_tab_titles_are_not_stored() {
        assert!(is_default_title("Terminal 12", "Terminal"));
        assert!(!is_default_title("sunucu", "Terminal"));
        assert!(!is_default_title("Terminal x", "Terminal"));
    }

    #[test]
    fn unreadable_sessions_file_is_not_overwritten() {
        let path = std::env::temp_dir().join(format!("termilyon-test-{}.toml", std::process::id()));
        fs::write(&path, "bozuk [").unwrap();
        assert!(update_sessions(&path, |sessions| sessions.push(sample())).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "bozuk [");
        fs::remove_file(&path).unwrap();

        update_sessions(&path, |sessions| sessions.push(sample())).unwrap();
        assert_eq!(load_sessions(&path).unwrap(), vec![sample()]);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_file(&path).unwrap();
    }

    // Kısa süreliğine pencere açar: cargo test -- --ignored
    #[test]
    #[ignore]
    fn window_layout_is_restored() {
        gtk::init().unwrap();
        let config = Rc::new(RefCell::new(Config::load()));
        config.borrow_mut().shell = "/bin/sh".to_string();
        config.borrow_mut().session_autorun = vec!["sleep".to_string()];
        let counter = Rc::new(Cell::new(1));
        let window = gtk::Window::new();
        window.set_default_size(1000, 700);
        let notebook = gtk::Notebook::new();
        window.set_child(Some(&notebook));
        crate::create_tab(&notebook, &config, &counter);
        window.present();

        let mut session = sample();
        session.name = String::new();
        session.tabs[0].root = panel("/tmp", Some("sleep 60"));
        // cwd'siz panel ev klasöründe açılır
        let mut expected = session.clone();
        let Node::Split { end, .. } = &mut expected.tabs[1].root else { unreachable!() };
        let Node::Split { start, .. } = end.as_mut() else { unreachable!() };
        **start = Node::Panel { cwd: home_dir(), command: None };

        let run = |millis| {
            let main_loop = glib::MainLoop::new(None, false);
            let quit = main_loop.clone();
            glib::timeout_add_local_once(Duration::from_millis(millis), move || quit.quit());
            main_loop.run();
        };
        run(1000);
        restore(&session, &notebook, &config, &counter);
        run(2500);
        let mut captured = capture(&notebook, &config.borrow()).unwrap();
        // Tam piksele yuvarlama payı
        let Node::Split { ratio, end, .. } = &mut captured.tabs[1].root else { panic!("bölme yok") };
        assert!((*ratio - 0.3).abs() < 0.01, "oran {ratio}");
        *ratio = 0.3;
        let Node::Split { ratio, .. } = end.as_mut() else { panic!("iç bölme yok") };
        assert!((*ratio - 0.7).abs() < 0.01, "iç oran {ratio}");
        *ratio = 0.7;
        assert_eq!(captured, expected);
        window.destroy();
    }
}
