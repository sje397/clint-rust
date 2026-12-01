# clint

A multiple-entry clipboard for macOS, in Rust. This is a rewrite of
[sje397/Clint](https://github.com/sje397/Clint) — the 2014 Qt version, ~200 lines —
keeping its feature set and its UDP sync protocol, and adding the things a
clipboard manager is expected to have today: a global hotkey, keyboard
navigation, pinning, filtering, and paste-back.

## Usage

    clint [options]

      --dir <path>        data directory (default ~/Library/Application Support/clint)
      --port <n>          UDP sync port (default 34123)
      --peer <ip>         a sync peer; repeatable
      --hotkey <chord>    global hotkey (default cmd+shift+v)
      --no-sync           ignore peers for this run
      --no-paste          copy the selection but do not send Cmd+V
      --show              start with the panel open instead of hidden
      -h, --help          this message
      -V, --version       version

It runs as a menu-bar item with no Dock tile. Quit from the panel.

## What it does

History
- Polls the pasteboard and records each new text entry, newest first.
- Copying text that is already in the history moves it back to the top rather
  than adding a duplicate; a pinned entry stays pinned when it is re-copied.
- Empty text is ignored. Entries over `max_entry_bytes` (default 1 MiB) are
  refused with a notice instead of being truncated.
- Bounded to `max_entries` (default 100), evicting the oldest unpinned entry.
- Written to `history.json` atomically (temp file, fsync, rename), mode 0600.

Panel
- Opens centred on the screen the pointer is on, on the hotkey or a tray click.
- Type to filter; Up/Down move the highlight, Enter takes it — the entry is
  copied, the panel closes, and it is pasted into whatever had focus. A click
  on a row does the same. Esc or Cmd+W hides it. The arrows and Enter work
  while the filter box has focus, so typing and then choosing is one motion.
- Pinning, deleting a single entry, and clearing all unpinned entries.
- Red button and Cmd+W mean hide, not quit.

Paste-back
- Copies, then synthesises Cmd+V via CGEvent. Requires Accessibility permission
  (System Settings, Privacy & Security, Accessibility). Without it the app logs
  a warning at startup and degrades to copy-and-close, which still works —
  press Cmd+V yourself.

Sync
- Same protocol as the Qt version: a plain-text UDP datagram per change, on one
  port shared by all nodes, delivered to each configured peer. Receiving a
  datagram sets the local pasteboard.
- Off unless peers are configured. `--no-sync` ignores them for one run.
- An entry that arrives from a peer is not re-broadcast, so two nodes cannot
  ping-pong a change forever. A received entry equal to the current pasteboard
  contents is ignored, which is the Qt original's `currentText` behaviour.

## Differences from the Qt original

| | Clint (Qt, 2014) | this |
|---|---|---|
| Opening | tray click | global hotkey or tray click, positioned at the cursor |
| Navigation | mouse only | keyboard, with type-to-filter |
| Paste-back | copies and hides | copies, hides, pastes into the focused app |
| Pinning | none | pin entries so eviction and Clear skip them |
| Persistence | in-memory list, geometry only | entries on disk, 0600, atomic writes |
| Duplicate handling | deletes matches, re-inserts at top | same, and carries the pin and hit count over |
| Quit | right-click or double-click the tray icon | Quit in the panel; the tray icon does not quit on click |
| Window position | last saved geometry | at the cursor, every time |

## Sync example

Two machines, same port, each naming the other as a peer:

    clint --peer 10.0.1.2 --port 34123
    clint --peer 10.0.1.1 --port 34123

This is a trusted-LAN protocol with no authentication: anything that can reach
the port can write to your clipboard, and anything on the path can read what
you copy. Bind it to a network you control.

## Build

    ./scripts/build.sh         # build, sign, restart the menu-bar app
    ./scripts/build.sh --no-restart
    cargo test                 # 98 tests, no GUI required
    cargo clippy --all-targets -- -D warnings

Do not use `cargo build --release` on its own for a build you intend to run.
The binary has to be signed with the `clint-dev` identity or paste-back will
stop working after the next rebuild, silently: macOS stores an Accessibility
grant as a requirement over the binary's code, and an unsigned (ad-hoc) binary
gets a new cdhash on every build, so the grant stops matching while the switch
in System Settings still reads as on. `./scripts/setup-signing.sh` creates that
identity once, in its own keychain.

macOS only (the pasteboard, hotkey and event-posting layers are all
platform code behind `src/macos.rs`).
