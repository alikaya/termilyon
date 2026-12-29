use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;

#[derive(Debug, Clone)]
pub enum IpcSplitDir {
    Right,
    Left,
    Down,
    Up,
}

#[derive(Debug, Clone)]
pub enum IpcCommand {
    Split {
        dir: IpcSplitDir,
        name: Option<String>,
        cwd: Option<String>,
        cmd: Option<String>,
    },
    Tab {
        title: Option<String>,
        color: Option<u32>,
        cwd: Option<String>,
        cmd: Option<String>,
    },
    Rename {
        title: Option<String>,
        color: Option<u32>,
    },
    Send {
        pane_id: u32,
        text: String,
    },
    Close {
        pane_id: u32,
    },
}

pub fn socket_path() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/termilyon-{uid}.sock"))
}

pub fn parse_color_name(s: &str) -> Option<u32> {
    let lower = s.trim().to_ascii_lowercase();
    match lower.as_str() {
        "blue" => Some(0x0A84FF),
        "purple" => Some(0xBF5AF2),
        "pink" => Some(0xFF375F),
        "red" => Some(0xFF453A),
        "orange" => Some(0xFF9F0A),
        "yellow" => Some(0xFFD60A),
        "green" => Some(0x30D158),
        "teal" | "cyan" => Some(0x5AC8FA),
        "none" | "default" | "clear" => Some(0),
        _ => {
            let hex = lower.strip_prefix('#').unwrap_or(&lower);
            if hex.len() == 6 {
                u32::from_str_radix(hex, 16).ok()
            } else {
                None
            }
        }
    }
}

fn escape_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn print_cli_help() {
    println!(
        "Termilyon runtime CLI:\n\
         \n\
         \ttermilyon tab [NAME] [--name|-t NAME] [--color COLOR] [--cwd DIR] [--cmd CMD]\n\
         \ttermilyon split <right|left|down|up> [--name|-t NAME] [--cwd DIR] [--cmd CMD]\n\
         \ttermilyon rename [NAME] [--color COLOR]\n\
         \ttermilyon send <pane_id|0> <text>\n\
         \ttermilyon close <pane_id|0>\n\
         \n\
         Colors: blue, purple, pink, red, orange, yellow, green, teal, default, or #RRGGBB"
    );
}

/// If the process was invoked with an IPC subcommand (`split`, `tab`, `rename`, `send`, `close`, `help`),
/// executes it against the running Termilyon instance and returns `Some(exit_code)`.
pub fn try_handle_cli_command() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first()?.as_str();
    if matches!(first, "help" | "--help" | "-h") {
        print_cli_help();
        return Some(0);
    }
    if !matches!(first, "split" | "tab" | "rename" | "send" | "close") {
        return None;
    }

    let line = match first {
        "split" => {
            let dir = args.get(1).map(String::as_str).unwrap_or("right");
            let mut name = String::new();
            let mut cmd = String::new();
            let mut cwd = String::new();
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--name" | "--title" | "-n" | "-t" => {
                        if let Some(v) = args.get(i + 1) {
                            name = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--cmd" | "-c" => {
                        if let Some(v) = args.get(i + 1) {
                            cmd = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--cwd" | "-d" => {
                        if let Some(v) = args.get(i + 1) {
                            cwd = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            format!(
                "split\t{}\t{}\t{}\t{}\n",
                escape_field(dir),
                escape_field(&name),
                escape_field(&cwd),
                escape_field(&cmd)
            )
        }
        "tab" => {
            let mut title = String::new();
            let mut color = String::new();
            let mut cmd = String::new();
            let mut cwd = String::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--title" | "--name" | "-t" | "-n" => {
                        if let Some(v) = args.get(i + 1) {
                            title = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--color" => {
                        if let Some(v) = args.get(i + 1) {
                            color = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--cmd" | "-c" => {
                        if let Some(v) = args.get(i + 1) {
                            cmd = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--cwd" | "-d" => {
                        if let Some(v) = args.get(i + 1) {
                            cwd = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    arg if !arg.starts_with('-') && title.is_empty() => {
                        title = arg.to_string();
                    }
                    _ => {}
                }
                i += 1;
            }
            format!(
                "tab\t{}\t{}\t{}\t{}\n",
                escape_field(&title),
                escape_field(&color),
                escape_field(&cwd),
                escape_field(&cmd)
            )
        }
        "rename" => {
            let mut title = String::new();
            let mut color = String::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--title" | "--name" | "-t" | "-n" => {
                        if let Some(v) = args.get(i + 1) {
                            title = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--color" => {
                        if let Some(v) = args.get(i + 1) {
                            color = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    arg if !arg.starts_with('-') && title.is_empty() => {
                        title = arg.to_string();
                    }
                    _ => {}
                }
                i += 1;
            }
            format!(
                "rename\t{}\t{}\n",
                escape_field(&title),
                escape_field(&color)
            )
        }
        "send" => {
            let pane_id = args.get(1).map(String::as_str).unwrap_or("0");
            let text = args.get(2..).map(|s| s.join(" ")).unwrap_or_default();
            format!("send\t{}\t{}\n", escape_field(pane_id), escape_field(&text))
        }
        "close" => {
            let pane_id = args.get(1).map(String::as_str).unwrap_or("0");
            format!("close\t{}\n", escape_field(pane_id))
        }
        _ => return None,
    };

    let path = socket_path();
    let mut stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("termilyon IPC error: cannot connect to {} ({e})", path.display());
            return Some(1);
        }
    };
    if let Err(e) = stream.write_all(line.as_bytes()) {
        eprintln!("termilyon IPC write error: {e}");
        return Some(1);
    }
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    let _ = reader.read_line(&mut resp);
    if !resp.is_empty() {
        print!("{resp}");
    }
    if resp.starts_with("OK") {
        Some(0)
    } else {
        Some(1)
    }
}

fn parse_line(line: &str) -> Option<IpcCommand> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let parts: Vec<&str> = trimmed.split('\t').collect();
    match *parts.first()? {
        "split" => {
            let dir = match parts.get(1).copied().unwrap_or("right") {
                "left" => IpcSplitDir::Left,
                "down" | "bottom" => IpcSplitDir::Down,
                "up" | "top" => IpcSplitDir::Up,
                _ => IpcSplitDir::Right,
            };
            let name = parts.get(2).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            let cwd = parts.get(3).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            let cmd = parts.get(4).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            Some(IpcCommand::Split { dir, name, cwd, cmd })
        }
        "tab" => {
            let title = parts.get(1).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            let color = parts.get(2).and_then(|s| parse_color_name(&unescape_field(s))).filter(|&c| c != 0);
            let cwd = parts.get(3).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            let cmd = parts.get(4).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            Some(IpcCommand::Tab { title, color, cwd, cmd })
        }
        "rename" => {
            let title = parts.get(1).map(|s| unescape_field(s)).filter(|s| !s.is_empty());
            let color = parts.get(2).and_then(|s| parse_color_name(&unescape_field(s)));
            Some(IpcCommand::Rename { title, color })
        }
        "send" => {
            let pane_id = parts.get(1)?.parse::<u32>().ok()?;
            let text = unescape_field(parts.get(2).copied().unwrap_or(""));
            Some(IpcCommand::Send { pane_id, text })
        }
        "close" => {
            let pane_id = parts.get(1)?.parse::<u32>().ok()?;
            Some(IpcCommand::Close { pane_id })
        }
        _ => None,
    }
}

/// Spawns a single lightweight sleeping listener thread (0% idle CPU) on `/tmp/termilyon-<uid>.sock`.
pub fn start_ipc_server(on_cmd: impl Fn(IpcCommand) + Send + 'static) {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        return;
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));

    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&stream);
                let _ = reader.read_line(&mut line);
            }
            if let Some(cmd) = parse_line(&line) {
                on_cmd(cmd);
                let _ = stream.write_all(b"OK\n");
            } else {
                let _ = stream.write_all(b"ERR invalid command\n");
            }
        }
    });
}
