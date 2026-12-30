use std::os::fd::RawFd;

#[cfg(target_os = "linux")]
use std::fs;

/// Returns the current working directory of `pid`, if it exists and is a directory.
#[cfg(target_os = "linux")]
pub fn process_cwd(pid: i32) -> Option<String> {
    let dir = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    if !dir.is_dir() {
        return None;
    }
    dir.into_os_string().into_string().ok()
}

#[cfg(target_os = "macos")]
pub fn process_cwd(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut vpi as *mut libc::proc_vnodepathinfo).cast::<libc::c_void>(),
            size,
        )
    };
    if ret <= 0 {
        return None;
    }
    let cstr = unsafe {
        std::ffi::CStr::from_ptr(vpi.pvi_cdir.vip_path.as_ptr().cast::<libc::c_char>())
    };
    let path_str = cstr.to_str().ok()?;
    if path_str.is_empty() {
        return None;
    }
    let path = std::path::Path::new(path_str);
    if path.is_dir() {
        Some(path_str.to_string())
    } else {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_cwd(_pid: i32) -> Option<String> {
    None
}

/// Converts a PTY master fd to its slave tty name suitable for `ps -t <tty>`.
#[cfg(target_os = "linux")]
pub fn pty_slave_name(fd: RawFd) -> Option<String> {
    let mut pty_num: libc::c_uint = 0;
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGPTN, &mut pty_num) };
    if rc == 0 {
        return Some(format!("pts/{pty_num}"));
    }
    None
}

#[cfg(target_os = "macos")]
pub fn pty_slave_name(fd: RawFd) -> Option<String> {
    let mut buf = [0u8; 128];
    let rc = unsafe { libc::ioctl(fd, libc::TIOCPTYGNAME as libc::c_ulong, buf.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let path = std::str::from_utf8(&buf[..nul]).ok()?;
    let tty = path.strip_prefix("/dev/").unwrap_or(path);
    if tty.is_empty() {
        None
    } else {
        Some(tty.to_string())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn pty_slave_name(_fd: RawFd) -> Option<String> {
    None
}

/// Returns true if a process with `pid` currently exists.
#[cfg(target_os = "linux")]
pub fn process_is_running(pid: u32) -> bool {
    fs::metadata(format!("/proc/{pid}")).is_ok()
}

#[allow(dead_code)]
#[cfg(target_os = "macos")]
pub fn process_is_running(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_is_running(_pid: u32) -> bool {
    false
}

/// Returns the argument vector (`argv`) of `pid`, rejecting control characters.
#[cfg(target_os = "linux")]
pub fn process_command(pid: i32) -> Option<Vec<String>> {
    parse_cmdline(&fs::read(format!("/proc/{pid}/cmdline")).ok()?)
}

#[cfg(target_os = "macos")]
pub fn process_command(pid: i32) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < std::mem::size_of::<libc::c_int>() {
        return None;
    }

    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < std::mem::size_of::<libc::c_int>() {
        return None;
    }
    buf.truncate(size);

    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?);
    if argc <= 0 {
        return None;
    }

    let mut pos = 4;
    while pos < buf.len() && buf[pos] != 0 {
        pos += 1;
    }
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }

    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        if pos >= buf.len() {
            break;
        }
        let start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        let arg = std::str::from_utf8(&buf[start..pos]).ok()?;
        if arg.chars().any(char::is_control) {
            return None;
        }
        args.push(arg.to_string());
        if pos < buf.len() {
            pos += 1;
        }
    }

    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_command(_pid: i32) -> Option<Vec<String>> {
    None
}

#[allow(dead_code)]
#[cfg(any(target_os = "linux", test))]
pub fn parse_cmdline(raw: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(raw).ok()?;
    let text = text.strip_suffix('\0').unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    let args: Vec<String> = text.split('\0').map(str::to_string).collect();
    if args.iter().any(|arg| arg.chars().any(char::is_control)) {
        return None;
    }
    Some(args)
}

/// Returns a stable process start timestamp string to distinguish PID reuse.
#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(19).map(str::to_string)
}

#[allow(dead_code)]
#[cfg(target_os = "macos")]
pub fn process_start_time(pid: u32) -> Option<String> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            size,
        )
    };
    if ret <= 0 {
        return None;
    }
    Some(format!("{}_{}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_start_time(_pid: u32) -> Option<String> {
    None
}

/// Normalizes `ps -o comm=` output across Linux (`zsh`) and macOS (`-zsh`, `/bin/zsh`, `/usr/bin/ssh`).
#[allow(dead_code)]
pub fn normalize_ps_comm(comm: &str) -> &str {
    let trimmed = comm.trim().trim_start_matches('-');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// Canonical AI CLI name from argv (handles direct binaries and `node`/`bun`/`python` wrappers).
#[allow(dead_code)]
pub fn detect_ai_cli_name(args: &[String]) -> Option<&'static str> {
    let first = normalize_ps_comm(args.first()?);
    let check = |name: &str| -> Option<&'static str> {
        match name {
            "agy" | "antigravity" => Some("agy"),
            "claude" => Some("claude"),
            "codex" => Some("codex"),
            "opencode" => Some("opencode"),
            "gemini" => Some("gemini"),
            "aider" => Some("aider"),
            "amp" => Some("amp"),
            "goose" => Some("goose"),
            "qwen" => Some("qwen"),
            "kimi" => Some("kimi"),
            "droid" => Some("droid"),
            "cursor-agent" => Some("cursor-agent"),
            "cline" => Some("cline"),
            "crush" => Some("crush"),
            "pi" => Some("pi"),
            _ => None,
        }
    };
    if let Some(cli) = check(first) {
        return Some(cli);
    }
    if matches!(first, "node" | "bun" | "deno" | "python" | "python3" | "npx") {
        for arg in args.iter().skip(1).take(3) {
            if let Some(cli) = check(normalize_ps_comm(arg)) {
                return Some(cli);
            }
        }
    }
    None
}

fn is_hex_str(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_uuid(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for i in 0..=bytes.len() - 36 {
        if bytes[i + 8] == b'-'
            && bytes[i + 13] == b'-'
            && bytes[i + 18] == b'-'
            && bytes[i + 23] == b'-'
        {
            if let Ok(cand) = std::str::from_utf8(&bytes[i..i + 36]) {
                if is_hex_str(&cand[0..8])
                    && is_hex_str(&cand[9..13])
                    && is_hex_str(&cand[14..18])
                    && is_hex_str(&cand[19..23])
                    && is_hex_str(&cand[24..36])
                {
                    return Some(cand.to_ascii_lowercase());
                }
            }
        }
    }
    None
}

fn extract_opencode_session_id(text: &str) -> Option<String> {
    let idx = text.find("ses_")?;
    let rest = &text[idx..];
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        .count();
    if len >= 10 {
        Some(rest[..len].to_string())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn process_open_paths(pid: i32) -> Vec<String> {
    if pid <= 0 {
        return Vec::new();
    }
    let Ok(out) = std::process::Command::new("lsof")
        .args(["-Fn", "-p", &pid.to_string()])
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|p| p.starts_with('/'))
        .map(str::to_string)
        .collect()
}

#[cfg(target_os = "linux")]
fn process_open_paths(pid: i32) -> Vec<String> {
    let mut paths = Vec::new();
    if pid <= 0 {
        return paths;
    }
    if let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) {
        for e in entries.flatten() {
            if let Ok(target) = fs::read_link(e.path()) {
                if let Some(s) = target.to_str() {
                    if s.starts_with('/') {
                        paths.push(s.to_string());
                    }
                }
            }
        }
    }
    if let Ok(maps) = fs::read_to_string(format!("/proc/{pid}/maps")) {
        for line in maps.lines() {
            if let Some(idx) = line.find('/') {
                paths.push(line[idx..].trim().to_string());
            }
        }
    }
    paths
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_open_paths(_pid: i32) -> Vec<String> {
    Vec::new()
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'=' | b':' | b'@' | b'+'))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn join_shell_args(args: &[String]) -> String {
    args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// Builds a relaunch command that resumes the exact open AI CLI conversation/chat when possible.
/// Falls back to each CLI's `--continue` / `resume --last` flag if no per-PID session file is open.
#[allow(dead_code)]
pub fn build_resume_command(fg_pid: i32, args: &[String], autorun: &[String]) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    if let Some(cli) = detect_ai_cli_name(args) {
        let has_flag = |flags: &[&str]| {
            args.iter().any(|a| {
                flags.iter().any(|f| a == f || a.starts_with(&format!("{f}=")))
            })
        };
        let mut out_args: Vec<String> = if normalize_ps_comm(&args[0]) == cli
            || (cli == "agy" && normalize_ps_comm(&args[0]) == "antigravity")
        {
            args.to_vec()
        } else {
            // Normalize `node /path/to/claude ...` -> `claude ...`
            let mut v = vec![cli.to_string()];
            if let Some(pos) = args.iter().position(|a| normalize_ps_comm(a) == cli) {
                v.extend(args[pos + 1..].iter().cloned());
            }
            v
        };

        match cli {
            "agy" => {
                if has_flag(&["--conversation", "-r", "--continue", "-c"]) {
                    return Some(join_shell_args(&out_args));
                }
                let paths = process_open_paths(fg_pid);
                let conv_id = paths
                    .iter()
                    .find(|p| p.contains("antigravity-cli/conversations/"))
                    .and_then(|p| extract_uuid(p))
                    .or_else(|| {
                        paths
                            .iter()
                            .find(|p| p.contains("antigravity-cli/brain/"))
                            .and_then(|p| extract_uuid(p))
                    });
                if let Some(id) = conv_id {
                    out_args.push(format!("--conversation={id}"));
                } else {
                    out_args.push("--continue".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            "claude" => {
                if has_flag(&["--resume", "-r", "--continue", "-c", "--session-id"]) {
                    return Some(join_shell_args(&out_args));
                }
                let paths = process_open_paths(fg_pid);
                let sess_id = paths
                    .iter()
                    .find(|p| p.contains(".claude/projects/") && p.ends_with(".jsonl"))
                    .and_then(|p| extract_uuid(p));
                if let Some(id) = sess_id {
                    out_args.push("--resume".to_string());
                    out_args.push(id);
                } else {
                    out_args.push("--continue".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            "codex" => {
                if args.iter().any(|a| a == "resume") {
                    return Some(join_shell_args(&out_args));
                }
                let paths = process_open_paths(fg_pid);
                let sess_id = paths
                    .iter()
                    .find(|p| p.contains(".codex/sessions/") && p.ends_with(".jsonl"))
                    .and_then(|p| extract_uuid(p));
                let mut cmd = vec!["codex".to_string(), "resume".to_string()];
                if let Some(id) = sess_id {
                    cmd.push(id);
                } else {
                    cmd.push("--last".to_string());
                }
                return Some(join_shell_args(&cmd));
            }
            "opencode" => {
                if has_flag(&["--session", "-s", "--continue", "-c"]) {
                    return Some(join_shell_args(&out_args));
                }
                let paths = process_open_paths(fg_pid);
                let sess_id = paths
                    .iter()
                    .find(|p| p.contains("opencode"))
                    .and_then(|p| extract_opencode_session_id(p));
                if let Some(id) = sess_id {
                    out_args.push("--session".to_string());
                    out_args.push(id);
                } else {
                    out_args.push("--continue".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            "gemini" => {
                if !has_flag(&["--resume", "-r"]) {
                    out_args.push("--resume".to_string());
                    out_args.push("latest".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            "aider" => {
                if !has_flag(&["--restore-chat-history"]) {
                    out_args.push("--restore-chat-history".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            "amp" => {
                if !args.iter().any(|a| a == "threads" || a == "continue") {
                    return Some("amp threads continue --last".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            "goose" => {
                if !args.iter().any(|a| a == "session") && !has_flag(&["-r", "--resume"]) {
                    return Some("goose session -r".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
            _ => {
                // qwen, kimi, droid, cursor-agent, cline, crush, pi
                if !has_flag(&["--continue", "-c", "--resume", "-r"]) {
                    out_args.push("--continue".to_string());
                }
                return Some(join_shell_args(&out_args));
            }
        }
    }

    let bin = normalize_ps_comm(&args[0]);
    if autorun.iter().any(|a| a == bin) {
        Some(join_shell_args(args))
    } else {
        None
    }
}

/// Returns argv upgraded with the exact AI CLI resume flag (for Linux `session.rs`).
#[allow(dead_code)]
pub fn process_command_for_resume(pid: i32) -> Option<Vec<String>> {
    let args = process_command(pid)?;
    if let Some(cmd) = build_resume_command(pid, &args, &[]) {
        return Some(cmd.split_whitespace().map(str::to_string).collect());
    }
    Some(args)
}

#[cfg(test)]
mod ai_resume_tests {
    use super::*;

    #[test]
    fn resumes_major_ai_clis() {
        let agy = build_resume_command(0, &["agy".into()], &[]).unwrap();
        assert_eq!(agy, "agy --continue");
        let agy_id = build_resume_command(0, &["agy".into(), "--conversation=abc".into()], &[]).unwrap();
        assert_eq!(agy_id, "agy --conversation=abc");

        let claude = build_resume_command(0, &["node".into(), "/opt/homebrew/bin/claude".into()], &[]).unwrap();
        assert_eq!(claude, "claude --continue");

        let codex = build_resume_command(0, &["codex".into()], &[]).unwrap();
        assert_eq!(codex, "codex resume --last");

        let opencode = build_resume_command(0, &["opencode".into()], &[]).unwrap();
        assert_eq!(opencode, "opencode --continue");

        let gemini = build_resume_command(0, &["gemini".into()], &[]).unwrap();
        assert_eq!(gemini, "gemini --resume latest");

        let aider = build_resume_command(0, &["aider".into()], &[]).unwrap();
        assert_eq!(aider, "aider --restore-chat-history");
    }

    #[test]
    fn extracts_uuid_and_opencode_id() {
        assert_eq!(
            extract_uuid("/Users/user/.gemini/antigravity-cli/conversations/d8657b2b-eb9a-41bb-97e7-63962c15b193.db-shm"),
            Some("d8657b2b-eb9a-41bb-97e7-63962c15b193".to_string())
        );
        assert_eq!(
            extract_opencode_session_id("/Users/user/.local/share/opencode/storage/session/ses_01JABC123456.json"),
            Some("ses_01JABC123456".to_string())
        );
    }
}

#[cfg(target_os = "macos")]
pub fn configure_low_ram_env() {
    // Native AppKit + CoreText backend on macOS has zero GTK/GLib overhead.
}

#[cfg(target_os = "linux")]
pub fn configure_low_ram_env() {
    // Must be called at the very start of main() while single-threaded, before GTK initializes.
    // - GTK_A11Y=none: skips AT-SPI2 D-Bus accessibility bridge & widget tree overhead (~2-5 MB).
    // - MALLOC_ARENA_MAX=2: caps glibc per-thread malloc arenas to avoid heap fragmentation (~4-12 MB).
    unsafe {
        if std::env::var_os("GTK_A11Y").is_none() {
            std::env::set_var("GTK_A11Y", "none");
        }
        if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
            std::env::set_var("MALLOC_ARENA_MAX", "2");
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn configure_low_ram_env() {}

/// Hints the OS allocator to release unused freed heap pages back to the kernel.
#[cfg(target_os = "macos")]
pub fn reclaim_heap_memory() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn reclaim_heap_memory() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> libc::c_int;
    }
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
pub fn reclaim_heap_memory() {}

// Non-macOS stubs used by linux_gtk.rs / ui_redesign.rs
#[cfg(not(target_os = "macos"))]
pub fn style_macos_native_titlebars(_r: f64, _g: f64, _b: f64) {}
#[cfg(not(target_os = "macos"))]
pub fn center_macos_window_at_cursor(_gdk_surface_ptr: *mut std::ffi::c_void, _win_w: f64, _win_h: f64) {}
#[cfg(not(target_os = "macos"))]
pub fn update_macos_drag_preview() {}
#[cfg(not(target_os = "macos"))]
pub fn hide_macos_drag_preview() {}
#[cfg(not(target_os = "macos"))]
pub fn macos_hit_test_surfaces(_surfaces: &[*mut std::ffi::c_void]) -> Option<(usize, f64, f64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_comm_handles_linux_and_macos() {
        assert_eq!(normalize_ps_comm("zsh"), "zsh");
        assert_eq!(normalize_ps_comm(" -zsh "), "zsh");
        assert_eq!(normalize_ps_comm("/bin/zsh"), "zsh");
        assert_eq!(normalize_ps_comm("/usr/bin/ssh"), "ssh");
        assert_eq!(normalize_ps_comm("-/bin/bash"), "bash");
    }

    #[test]
    fn self_process_introspection_works() {
        let pid = std::process::id();
        assert!(process_is_running(pid));
        assert!(!process_is_running(u32::MAX));
        assert!(process_cwd(pid as i32).is_some());
        assert!(process_start_time(pid).is_some());
        let cmd = process_command(pid as i32);
        assert!(cmd.as_ref().is_some_and(|args| !args.is_empty()));
    }
}
