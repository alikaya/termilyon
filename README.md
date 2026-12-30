# Termilyon

Termilyon is a fast, ultra-low-RAM terminal emulator for **Linux** (GTK4 + VTE4) and **macOS** (native AppKit + CoreText + single-draw-call Metal 120Hz renderer, `~12–19 MB` physical footprint). It features animated Safari-style autohide capsule tabs, interactive drag-to-tile splits, dynamic task titlebar icons, runtime IPC CLI control, and automatic AI CLI chat session resumption.

## Demo

**Tabs, splits, and drag-to-tile** — split panes, resize dividers, drag proximity dashes into frosted circles to rearrange layouts, and reveal the autohide overlay tab bar.

![Splitting panels, resizing dividers, dragging tiles and revealing the autohide tab bar](docs/panels.gif)

**Sessions & Workspaces** — save a multi-tab split workspace (`Cmd+Shift+O` / `Ctrl+Shift+O`), inspect its live to-scale visual preview (folders, commands, and `auto` / `waits for Enter` badges), and restore it cleanly.

![Saving a workspace, previewing its tabs and splits to scale, and restoring it](docs/sessions.gif)

**SSH and password managers** — connect to a saved SSH server (`Cmd+Shift+S` / `Ctrl+Shift+S`) with live titlebar task icons, and inject a stored passphrase straight from Apple Keychain (`Cmd+Shift+A`) or the encrypted store (`Ctrl+Shift+A`) without touching the clipboard.

![Connecting to a saved SSH server and sending a passphrase from Apple Keychain](docs/ssh.gif)

## Features

- **Dual native backends:** GTK4 + VTE4 on Linux (borderless Hyprland default) and native AppKit + Metal 120Hz on macOS (`~630 KB` binary, zero third-party `.dylib`s)
- **Autohide overlay tab bar:** Appears on bottom-32px hover or tab-switching hotkeys with cubic-bezier slide animations and zero terminal reflow
- **Safari-style capsule tabs & Group Tabs:** Full-width tabs, 8 custom tab colors, inline centered renaming, and grouped split capsules
- **Interactive tiling:** Resizable edge-fading split dividers, 96px proximity drag dashes, 50% drop previews, bottom-right trashcan drop target, tear-off windows, and cross-window merging
- **Middle-click shutdown & `Ctrl+Shift+Z` undo:** Middle-click kills the targeted sub-pane inside a focused group or the whole tab/group when unfocused; closed tabs stay in memory until window restart
- **Dynamic titlebar:** Shows the focused tab's live task name and task-specific icon
- **Runtime IPC CLI:** Control tabs and splits live via `termilyon tab`, `termilyon split`, `termilyon rename`, `termilyon send`, and `termilyon close`
- **AI CLI chat resumption:** Automatically resumes the exact open conversation across relaunches and `Ctrl+Shift+Z` restores for `agy`, `claude`, `codex`, `opencode`, `gemini`, `aider`, `amp`, `goose`, `qwen`, `kimi`, `droid`, `cursor-agent`, `cline`, `crush`, and `pi`
- **Configurable keybindings & TOML themes**

## Requirements

System packages (Arch Linux names):

- `gtk4`
- `vte4`

Build tooling:

- Rust toolchain (`cargo`, `rustc`)

## Build & Run

```sh
cargo run
```

## Configuration

Default config path:

`~/.config/termilyon/config.toml`

Sample config:

```toml
scrollback_lines = 10000
font = "Fira Code 12"
font_size = 12
shell = "/bin/bash"
tab_title = "Terminal"
tab_bar_position = "top"
theme_file = "themes/catppuccin-mocha.toml"
ssh_tab_bg = "#6F4E5A"
session_autorun = ["claude", "nvim", "htop", "ssh"]
session_autosave = true

[keybindings]
new_tab = "Ctrl+Shift+T"
close_tab = "Ctrl+Shift+W"
rename_tab = "Ctrl+Shift+R"
close_panel = "Ctrl+D"
split_vertical = "Ctrl+Shift+P"
split_horizontal = "Ctrl+Shift+H"
copy = "Ctrl+Shift+C"
paste = "Ctrl+Shift+V"
reload_config = "Ctrl+Shift+L"
show_keybindings = "Ctrl+Shift+K"
focus_left = "Alt+Left"
focus_right = "Alt+Right"
focus_up = "Alt+Up"
focus_down = "Alt+Down"
tab_1 = "Alt+1"
tab_2 = "Alt+2"
tab_3 = "Alt+3"
tab_4 = "Alt+4"
tab_5 = "Alt+5"
tab_6 = "Alt+6"
tab_7 = "Alt+7"
tab_8 = "Alt+8"
tab_9 = "Alt+9"
```

Sample config file:

`examples/config/config.toml`

## Themes

Theme files are TOML and loaded via `theme_file`. The path can be absolute or relative to the config directory.

Example theme files:

- `examples/themes/catppuccin-latte.toml`
- `examples/themes/catppuccin-frappe.toml`
- `examples/themes/catppuccin-macchiato.toml`
- `examples/themes/catppuccin-mocha.toml`
- `examples/themes/darcula.toml`

Theme format:

```toml
background = "#1e1e2e"
foreground = "#cdd6f4"
cursor = "#f5e0dc"
palette = [
  "#45475a",
  "#f38ba8",
  "#a6e3a1",
  "#f9e2af",
  "#89b4fa",
  "#f5c2e7",
  "#94e2d5",
  "#bac2de",
  "#585b70",
  "#f38ba8",
  "#a6e3a1",
  "#f9e2af",
  "#89b4fa",
  "#f5c2e7",
  "#94e2d5",
  "#a6adc8"
]
```

Optional tab colors:

```toml
tab_active_bg = "#1e1e2e"
tab_active_fg = "#cdd6f4"
tab_inactive_bg = "#181825"
tab_inactive_fg = "#a6adc8"
```

SSH tab color:

- `ssh_tab_bg` sets the tab highlight color while an active SSH session is running in that tab.
- Default value: `#6F4E5A`

## CLI

Runtime IPC commands (controls the running Termilyon window over a Unix domain socket):

```sh
termilyon tab "Build" --color blue --cwd ~/project
termilyon split right --name "Logs" --cmd "cargo watch -x test"
termilyon rename "API Server" --color green
termilyon send 0 "git status"
termilyon close 0
```

Override theme file on Linux:

```sh
cargo run -- --theme-file /path/to/theme.toml
```

## Keybindings

**macOS defaults:**

- `Cmd+T`: new tab (auto-shows tab bar)
- `Cmd+W`: close focused pane / tab
- `Cmd+D` / `Cmd+Shift+D`: split horizontal / vertical
- `Cmd+Shift+O`: Session / Workspace manager (save / to-scale visual preview / restore / delete + last 5 closed autosaves)
- `Cmd+Shift+S`: SSH server manager (add / connect / delete)
- `Cmd+Shift+A`: Password manager backed by Apple Keychain (save / send to terminal / delete, `0 KB` idle RAM)
- `Cmd+1..9`, `Cmd+Shift+[/]`, `Ctrl+Tab`, `Ctrl+Shift+Tab`: switch tabs with horizontal swipe + tab bar peek
- `Ctrl+Shift+Z`: reopen most recently closed tab or group sub-pane from memory
- `Alt+Left/Right/Up/Down`: move focus between splits
- Middle-click tab / focused group sub-pane: shut down tab or targeted sub-pane

**Linux defaults** (all configurable via `config.toml`):

- `Ctrl+Shift+T`: new tab
- `Ctrl+Shift+W`: close tab
- `Ctrl+Shift+R`: rename tab
- `Ctrl+D`: close focused panel (close tab/window if last)
- `Ctrl+Shift+V`: split vertical (left/right)
- `Ctrl+Shift+H`: split horizontal (top/bottom)
- `Ctrl+Shift+L`: reload config/theme
- `Ctrl+Shift+K`: show keybindings
- `Ctrl+Shift+S`: SSH server manager (add/delete/connect)
- `Ctrl+Shift+A`: Password manager (add/delete/paste)
- `Ctrl+Shift+O`: Session manager (save/restore/delete), config key `session_manager`
- `Alt+Left/Right/Up/Down`: move focus between splits
- `Alt+1..9`: switch tab
- `Shift+Alt+1..9`: move focused panel to that tab, below its last active panel (opens a new tab if it does not exist; the source tab closes if it becomes empty)

## Sessions

The session manager saves the tabs, split layout, tab names, working directories and running commands of the window under a name, and restores them later. Saving under an existing name updates it.

- Restored tabs are added to the current window. A window holding only one idle shell in the home directory is replaced.
- `Space` or the Preview button shows the selected session's tabs and panels to scale, with each folder and command. `▶ auto` starts by itself, `⏎ waits for Enter` waits for `Enter`.
- Programs in `session_autorun` start by themselves; any other command is typed at the prompt and waits for `Enter`. `ssh` with a remote command and `claude` with a prompt also wait. `claude` continues the latest conversation of the directory.
- Programs are started again, not resumed: unsaved work and scrollback are not restored.
- Each window is also saved automatically while it is open and when it closes (`session_autosave = false` turns this off). The last 5 closed windows are listed as "Last session".
- Files: `~/.config/termilyon/sessions.toml` and `~/.local/state/termilyon/autosave/`. They are readable only by you, but contain command lines as typed, including any secrets passed as arguments.

## Split/Exit Behavior

- `Ctrl+D` closes the focused panel. If there is no split, it closes the tab. If it is the last tab, it closes the window.
- Typing `exit` in the shell closes the focused panel/tab/window with the same rules.

## AUR Packaging

Files included:

- `PKGBUILD`
- `.SRCINFO`

Before publishing to AUR:

- Replace `url` with your repo URL in `PKGBUILD` and `.SRCINFO`.
- Replace `sha256sums` with the real checksum (do not use `SKIP`).
- Regenerate `.SRCINFO` after changes:

```sh
makepkg --printsrcinfo > .SRCINFO
```

## License

MIT
