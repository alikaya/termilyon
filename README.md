# Termilyon

Termilyon is a GTK4 + VTE based terminal emulator for Linux. It supports tabs, splits, configurable keybindings, and theme files loaded from TOML.

## Demo

**Tabs and panels** — split, rename, move between panels and move a panel to another tab.

![Splitting panels, renaming a tab and moving a panel to another tab](docs/panels.gif)

**Sessions** — save a window, preview it and restore its tabs, panels, folders and programs.

![Saving a session, closing the window, previewing and restoring it](docs/sessions.gif)

**SSH and password managers** — connect to a saved server and send a stored password to the terminal.

![Connecting to a server and sending the key passphrase from the password manager](docs/ssh.gif)

## Features

- Tabs with close buttons
- Vertical and horizontal splits
- Custom keybindings
- Theme files (TOML)
- Scrollback configuration
- Configurable shell and fonts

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
reopen_tab = "Ctrl+Shift+Z"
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

Override theme file for this run:

```sh
cargo run -- --theme-file /path/to/theme.toml
```

Inside a Termilyon window:

```sh
termilyon tab --cwd ~/project --title api --color green
termilyon split down          # right (default), left, down or up
termilyon rename "my work"
```

These commands act on the panel they are typed in. They cannot run programs or type into a terminal.

## Keybindings

Defaults (all can be changed via config):

- `Ctrl+Shift+T`: new tab
- `Ctrl+Shift+W`: close tab
- `Ctrl+Shift+Z`: reopen the last closed tab with its split layout, name, color and folders; commands are typed at the prompt and wait for `Enter`. The last 10 closed tabs are kept until the window closes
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

## Mouse

- Right-click a tab: set its color, rename, reorder, move it to a new window or close it.
- Right-click a panel: copy, paste, split in four directions, swap with the neighbor, move to a new tab or window, lock input, clear and reset, panel info. Programs that use the mouse receive the click themselves; `Shift`+right-click always opens the menu.
- Drag a tab onto a panel to tile it there, onto another tab to reorder it, or out of the window to open it in a new window.
- In a split tab, a handle appears when the pointer reaches the top edge of a panel. Drag it next to another panel, onto a tab, onto the tab bar (new tab) or out of the window (new window). The target is highlighted before you drop.

## Look

Optional, all off by default:

```toml
[look]
autohide_tab_bar = false     # hide the tab bar while there is only one tab
capsule_tabs = false         # rounded tabs
panel_buttons = false        # one button per panel in split tabs: click, close or drag
tab_preview = false          # preview a background tab when hovering over it
middle_click_close = false   # close a tab with the middle mouse button
dim_inactive_panels = false  # dim the panels without focus
animations = false           # animate new splits
```

## Sessions

The session manager saves the tabs, split layout, tab names and colors, working directories and running commands of the window under a name, and restores them later. Saving under an existing name updates it.

- Restored tabs are added to the current window. A window holding only one idle shell in the home directory is replaced.
- `Space` or the Preview button shows the selected session's tabs and panels to scale, with each folder and command. `▶ auto` starts by itself, `⏎ waits for Enter` waits for `Enter`.
- Programs in `session_autorun` start by themselves; any other command is typed at the prompt and waits for `Enter`. `ssh` with a remote command and `claude` with a prompt also wait. `claude` resumes the conversation that was open in the panel, or the latest one of the directory if it is not known. `codex`, `gemini`, `opencode` and `agy` started without arguments continue their latest conversation.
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
