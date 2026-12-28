# Changelog

All notable changes to Termilyon are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.18] - 2026-12-28

### Changed
- **English interface** — dialogs, buttons, search fields, error messages and
  the session preview that were still in Turkish are now in English.

### Added
- Animated demos of panels, sessions and the SSH and password managers in the
  README.

## [0.1.17] - 2026-12-28

### Added
- **Session preview** — `Space` or the Preview button in the session manager
  shows the selected session before restoring it: each tab is a card with its
  panels drawn to scale in the terminal's colors, with folder and command.
  Badges tell commands that start by themselves (`▶ otomatik`) from those that
  wait for `Enter` (`⏎ Enter bekler`), and missing folders are marked.

## [0.1.16] - 2026-12-27

### Added
- **Session manager** — `Ctrl+Shift+O` (config key `session_manager`) saves the
  window's tabs, split layout, tab names, working directories and running
  commands under a name, and restores or deletes saved sessions.
- **Program restart on restore** — programs listed in `session_autorun`
  (default: `claude`, `nvim`, `htop`, `ssh`) start by themselves; any other
  command is typed at the prompt and waits for `Enter`. Programs are started
  again, not resumed: unsaved work and scrollback are not restored.
- **Automatic session saving** — each window is saved while it is open and when
  it closes, and the last 5 closed windows can be restored from the session
  manager. Set `session_autosave = false` to turn this off. Saved files are
  readable only by you, but contain command lines as typed, including any
  secrets passed as arguments.

## [0.1.15] - 2026-12-26

### Fixed
- **Background blur on Hyprland** — with GTK 4.24 or newer, Hyprland no longer
  blurred the background behind translucent Termilyon windows. Termilyon now
  requests blur for the whole window.

## [0.1.14] - 2026-12-26

### Added
- **Reorder passwords** — `Alt+Up/Down` in the password manager moves the
  selected entry, and the new order is saved. While a filter is active, hidden
  entries are skipped.
- **Use a password straight from the filter** — pressing `Enter` in the password
  manager's search box sends the selected password to the terminal.

### Fixed
- Filtering in the password and SSH managers now selects the first matching
  entry; previously an entry hidden by the filter could stay selected.

## [0.1.13] - 2026-10-10

### Added
- **Move a panel to another tab** — `Shift+Alt+1..9` moves the focused panel to
  tab N, placing it below that tab's most recently active panel, and moves focus
  along with it. If tab N does not exist, the panel is moved into a new tab. The
  source tab is closed when its last panel is moved out. The shortcuts work on
  any keyboard layout, even though `Shift+digit` produces a symbol (e.g. `!`).

## [0.1.12] - 2026-07-01

### Added
- **Directory-aware splits** — a new split panel now starts in the working
  directory of the currently active panel instead of always opening in `$HOME`.
  The directory is resolved from the active panel's foreground process, so it
  follows `cd` correctly and falls back to `$HOME` when it cannot be determined.

### Fixed
- **Reliable new-tab focus** — creating a tab now always switches to and focuses
  the new tab. Previously the wrong page could be selected once some tabs had
  been closed, so the new tab sometimes did not receive focus.
- **Focus after closing a panel** — closing a panel in a split tab now moves
  focus to the most recently active remaining panel in that tab, instead of
  leaving the tab with no focused panel.
- **Crash on closing a split panel** — fixed a `RefCell` double-borrow panic that
  could terminate the whole application when closing a panel (e.g. with `Ctrl+D`)
  in a tab that had multiple panels. The same reentrancy issue on window
  re-activation was hardened as well.

[0.1.15]: https://github.com/alikaya/termilyon/releases/tag/v0.1.15
[0.1.14]: https://github.com/alikaya/termilyon/releases/tag/v0.1.14
[0.1.13]: https://github.com/alikaya/termilyon/releases/tag/v0.1.13
[0.1.12]: https://github.com/alikaya/termilyon/releases/tag/v0.1.12
