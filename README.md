# clint

A multiple-entry clipboard for macOS, in Rust. This is a rewrite of
[sje397/Clint](https://github.com/sje397/Clint) — the 2014 Qt version, ~200 lines —
keeping its feature set and its UDP sync protocol, and adding the things a
clipboard manager is expected to have today: a global hotkey, keyboard
navigation, filtering, and paste-back.

![The clint panel: clipboard history with a selected entry](docs/images/panel.png)

*The screenshots are mock-ups rendered from the layout constants in
`src/ui.rs`, with invented clipboard entries. `docs/mockups/render.sh`
regenerates them.*

## Getting started

Two routes. [Releases](https://github.com/sje397/clint-rust/releases/latest)
carry a `.dmg` whose app is signed but not notarised — quick, but Gatekeeper
will refuse the first launch and macOS will say so. Building takes four commands
and leaves you with a binary you compiled from source you can read; it is the
route that does not ask you to take anything on trust.

Needs macOS, the Xcode command line tools and a Rust toolchain.

    git clone https://github.com/sje397/clint-rust && cd clint-rust
    ./scripts/setup-signing.sh                # once: a local identity to sign with
    ./scripts/setup-signing.sh --grant-trust   # once: one system prompt
    ./scripts/build.sh                        # build, sign, install, start

Then press `cmd+shift+v`. The first paste asks for Accessibility permission;
until it is granted the entry is copied and the panel closes, without the
paste. The menu-bar icon opens settings.

`./scripts/build.sh` is the update path too: it rebuilds, re-signs and restarts
in place, and the Accessibility grant survives because the signature does not
change identity. Running `cargo build --release` and copying the binary
yourself does not, and the failure looks like the app ignoring you: see Build.

## Installing a release build

Releases carry a `Clint-<version>.dmg`
([latest](https://github.com/sje397/clint-rust/releases/latest)). Drag Clint to
`/Applications`, eject the image, then run this against the copy you kept:

    xattr -dr com.apple.quarantine /Applications/Clint.app

That line is needed because the app is signed with a local certificate, not an
Apple Developer ID, so it is neither notarised nor approved by Apple. Gatekeeper
refuses it on first launch, and the same build on this machine is reported as
`rejected origin=clint-dev`. `xattr -dr` removes the flag the browser put on the
download; it is the decision System Settings → Privacy & Security → "Open
Anyway" makes after a refused launch, made without the round trip.

Two things about that round trip are worth knowing first.

The flag is on the `.dmg`, not on the app inside it, and the copy you drag out
inherits it. So the command has to name the copy: against the mounted image it
fails with `Read-only file system`.

And a successful launch of this app looks like nothing happened. It has no
window and no Dock icon (`LSUIElement`), and if a clint is already running then
a second launch exits immediately, so "Open Anyway" can work perfectly and leave
no visible trace at all. Check it instead:

    pgrep -fl Clint.app

The app is still a binary nobody has vouched for but me, so if that matters to
you, build it: the four commands above give you the same thing from source you
can read.

The Accessibility grant is unaffected by quarantine. It is recorded against the
signing identity, unchanged between releases, so a later release does not reset
it and does not need to be re-allowed:

    $ codesign -d -r- /Applications/Clint.app
    designated => identifier "au.com.scottellis.clint" and certificate leaf = H"ab6c41f8d9220f21e754e48c4fd5b6f149b97fb8"

On a machine where that certificate is not trusted, macOS will ask you to
allow the app to run before any of this. Which is to say: the download route is
for trying it out. The path that leaves you with a build you control is the one
in Getting started.

Each release lists its sha256 in the notes; `shasum -a 256` on the image you
downloaded should match it.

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

It runs as a menu-bar item with no Dock tile. Clicking the menu-bar icon opens
settings, which is where the app is configured and quit from.

## What it does

History
- Polls the pasteboard and records each new text entry, newest first.
- Copying text that is already in the history moves it back to the top rather
  than adding a duplicate.
- Empty text is ignored. Entries over `max_entry_bytes` (default 1 MiB) are
  refused with a notice instead of being truncated.
- Bounded to `max_entries` (default 100), evicting the oldest entry.
- Written to `history.json` atomically (temp file, fsync, rename), mode 0600.

Panel
- Opens centred on the screen the pointer is on, on the hotkey or a tray click.
- Type to filter; Up/Down move the highlight, Enter takes it — the entry is
  copied, the panel closes, and it is pasted into whatever had focus. A click
  on a row does the same. Esc or Cmd+W hides it. The arrows and Enter work
  while the filter box has focus, so typing and then choosing is one motion.
- Deleting a single entry (Cmd+Backspace, or the × on the row).
- Red button and Cmd+W mean hide, not quit; quit lives in settings.

![Filtering: four of forty-two entries match, the second is selected](docs/images/panel-filtered.png)

*Type to filter; the status bar reports how many entries match. Enter takes the
selection: copy, hide, paste.*

Settings
- An ordinary opaque window in the normal window level, not a panel: it is a
  place you may leave open behind your work. The list is the opposite — a
  launcher, in the floating level, so it is in front of whatever you were
  doing.
- Opacity of the panel (the list), start at login, paste-on-select, and the
  Accessibility grant with its escape hatches.
- Asks for Accessibility once at startup when paste-on-select is on and the
  grant is missing, because the degradation is otherwise silent.

![clint settings](docs/images/settings.png)

*Settings is a normal window, not a launcher: it stays where you leave it.*

Paste-back
- Copies, then synthesises Cmd+V via CGEvent. Requires Accessibility permission
  (System Settings, Privacy & Security, Accessibility). Without it the app logs
  a warning at startup and degrades to copy-and-close, which still works —
  press Cmd+V yourself.
- The permission can only be granted to an application bundle, so the thing you
  enrol is `Clint.app` (see Build). A bare executable cannot be added to that
  list: there is no bundle identifier for the privacy pane to key on, and the
  app never appears there even while it is running.
- Opening the panel and finding Enter does nothing new, with the startup warning
  the only clue, is what a missing grant looks like. The button at the top right
  of the panel closes it without pasting.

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
| Opening | tray click | global hotkey or tray click, centred on screen |
| Navigation | mouse only | keyboard, with type-to-filter |
| Paste-back | copies and hides | copies, hides, pastes into the focused app |
| Persistence | in-memory list, geometry only | entries on disk, 0600, atomic writes |
| Duplicate handling | deletes matches, re-inserts at top | same, and carries the hit count over |
| Quit | right-click or double-click the tray icon | Quit in settings; the tray icon opens settings, it does not quit on click |
| Window position | last saved geometry | centred on screen, every time |

## Sync example

Two machines, same port, each naming the other as a peer:

    clint --peer 192.168.1.11 --port 34123
    clint --peer 192.168.1.10 --port 34123

This is a trusted-LAN protocol with no authentication: anything that can reach
the port can write to your clipboard, and anything on the path can read what
you copy. Bind it to a network you control.

## Build

    ./scripts/build.sh         # build, sign, install, restart the menu-bar app
    ./scripts/build.sh --no-restart
    cargo test                 # 109 tests, no GUI required
    cargo clippy --all-targets -- -D warnings

Do not use `cargo build --release` on its own for a build you intend to run.
Two things have to be right, and neither is visible from a passing build.

Signing. macOS stores an Accessibility grant as a requirement over the code that
asked for it. For an unsigned binary that requirement is its cdhash, which
changes on every build, so the grant stops matching after the next rebuild while
the switch in System Settings still reads as on. Signing with the `clint-dev`
identity makes the stored requirement "signed by this certificate", which
survives rebuilds. `./scripts/setup-signing.sh` creates that identity once, in
its own keychain, unlocked from a password file so a rebuild after a reboot does
not need a prompt.

Being a bundle. A grant can only be given to an application, so the build
assembles `dist/Clint.app`, signs the bundle, installs it to
`~/Applications/Clint.app`, and writes the LaunchAgent that starts it — a stale
path in that agent is a menu-bar app that quietly stops coming back.

Two steps need a person, because macOS will not let a process do them:

    ./scripts/setup-signing.sh --grant-trust   # trust the certificate (one prompt)
    ./scripts/build.sh                         # then build and sign

Until the certificate is trusted, `codesign` reports `clint-dev: no identity
found` — which means "not trusted", not "not present". After that, grant
Accessibility to Clint.app in System Settings; the first panel that asks for a
paste raises the prompt itself.

The grant is anchored to the certificate, so replacing the certificate
invalidates it. `setup-signing.sh` reuses an identity that is already there for
that reason, and `build.sh --adhoc` is the wrong everyday choice: it signs
without the certificate, which works, but every rebuild then needs the grant
again. `SIGNING_IDENTITY`, `SIGNING_KEYCHAIN`, `CLINT_BUNDLE_ID` and
`CLINT_AGENT_LABEL` override the defaults if you want your own names — set the
bundle identifier *before* granting anything, since it is half of what the
grant is recorded against.

To remove it:

    launchctl bootout gui/$(id -u)/au.com.scottellis.clint
    rm -f ~/Library/LaunchAgents/au.com.scottellis.clint.plist
    rm -rf ~/Applications/Clint.app

Then delete the leftover Clint entry in System Settings → Privacy & Security →
Accessibility.

To assemble a release rather than install one:

    ./scripts/package.sh

It drives `build.sh --no-install` — so it stops at a signed `dist/Clint.app` and
leaves your own install, login item and running copy alone — then wraps that in
`dist/Clint-<version>.dmg`.

macOS only (the pasteboard, hotkey and event-posting layers are all
platform code behind `src/macos.rs`).

## License

MIT. See [LICENSE](LICENSE).
