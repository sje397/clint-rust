//! The window: a filter box, a list, and a status line.
//!
//! The window exists only while it is on screen. Closing it hides it, the
//! process keeps running behind the menu-bar icon, and the hotkey brings it
//! back — the same shape as Clint's tray popup.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::{MouseButtonState, TrayIcon, TrayIconEvent};

use crate::config::{self, Config};
use crate::core::Core;
use crate::macos::{self, FrontApp};
use crate::startup;
use crate::sync::SyncState;

/// Longest preview drawn in a row, in characters.
const PREVIEW_CHARS: usize = 110;
/// How long a notice stays on screen.
const NOTICE_LIFETIME: Duration = Duration::from_secs(6);
const ROW_HEIGHT: f32 = 22.0;
const SIDE_BUTTON: f32 = 18.0;

/// Row marks. Both are characters the fonts egui COMPILES IN carry, which
/// matters more than it looks: a mark the font lacks draws nothing, and an
/// empty control looks exactly like a missing one.
///
/// Measured against epaint's bundled faces, not assumed. A star (U+2605) reads
/// better for "pinned" but lives only in the emoji font, which eframe does not
/// enable by default, so it resolves through the system-font fallback or not at
/// all. These two are in Ubuntu-Light and Hack, so they cannot go blank.
const PIN_SET: &str = "●";
const PIN_UNSET: &str = "○";
/// U+00D7, carried by both bundled faces. The heavy multiplication sign this
/// used to use (U+2715) has the same fallback-only problem as the star.
const CLOSE_GLYPH: &str = "×";

/// How long a changed setting waits for the disk. A slider reports every frame
/// it moves and each save rewrites and fsyncs the file, so the write happens
/// once the value stops moving.
const CONFIG_SAVE_DELAY: Duration = Duration::from_millis(600);
/// How often the Accessibility grant is re-read while a window is open.
const AX_PROBE_INTERVAL: Duration = Duration::from_millis(700);

/// How long the panel stays out of the always-on-top band while a permission
/// dialog is up. The dialog is another process's normal-level window, so a
/// floating panel covers it. Restored as soon as the grant lands, or after this
/// long if the user answers "Deny" instead and there is no grant to wait for.
const PROMPT_DEMOTE: Duration = Duration::from_secs(45);

/// Which of the two things the one window is showing.
///
/// Settings is this window in a different mode rather than a second viewport:
/// it inherits the focus capture and the focus return that already work, and
/// there is no second window to leave behind on screen when something else
/// takes focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    List,
    Settings,
}

/// What a row's pin column shows. Pure, so the thing that regressed — a mark
/// that is blank in both states — is testable without a window.
fn pin_glyph(pinned: bool) -> &'static str {
    if pinned {
        PIN_SET
    } else {
        PIN_UNSET
    }
}

/// Whether "the frontmost application" is really the other Mac.
///
/// With Universal Control, parking the pointer on the second machine makes
/// macOS report the sharing agent as the frontmost application here — measured
/// on this setup: `ui: shown · 7 entries · target 'Universal Control' (pid
/// 882)`. It is not an app anyone is working in, so there is nothing on this
/// Mac to paste into and no window to hand focus back to. Treating it as a
/// paste target would send Cmd+V to a machine-sharing agent, and treating it as
/// a focus target would pull focus back to some unrelated app.
fn is_remote_input_agent(app: &FrontApp) -> bool {
    app.name == "Universal Control"
}

/// Whole percent, which is the only precision the control offers.
fn percent(opacity: f32) -> i32 {
    (opacity.clamp(0.0, 1.0) * 100.0).round() as i32
}

/// The colours both modes draw with. Shared rather than repeated: two copies
/// of a palette drift, and the mode a user sees least is the one that drifts
/// unnoticed.
struct Palette {
    background: egui::Color32,
    border: egui::Color32,
    highlight: egui::Color32,
    warning: egui::Color32,
}

fn palette(ctx: &egui::Context) -> Palette {
    let warning = egui::Color32::from_rgb(214, 140, 40);
    if ctx.theme() == egui::Theme::Dark {
        Palette {
            background: egui::Color32::from_rgb(28, 28, 30),
            border: egui::Color32::from_rgb(58, 58, 62),
            highlight: egui::Color32::from_rgb(50, 62, 82),
            warning,
        }
    } else {
        Palette {
            background: egui::Color32::from_rgb(248, 248, 250),
            border: egui::Color32::from_rgb(206, 206, 212),
            highlight: egui::Color32::from_rgb(212, 228, 250),
            warning,
        }
    }
}

/// The keys this window acts on, read and consumed from the frame's input.
///
/// Read from `App::logic`, which eframe runs *before* `App::ui` in the same
/// pass (see the `eframe::App` docs). That ordering is load-bearing: the
/// filter box has keyboard focus, and a focused text field takes the arrow
/// keys for its own cursor, so if these were consumed while drawing, Up and
/// Down would never reach the list. Consuming the events first means the text
/// field simply never sees them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Keys {
    down: bool,
    up: bool,
    enter: bool,
    escape: bool,
    delete: bool,
    pin: bool,
    quit: bool,
}

impl Keys {
    fn take(ctx: &egui::Context) -> Self {
        use egui::{Key, Modifiers};
        ctx.input_mut(|i| Self {
            down: i.consume_key(Modifiers::NONE, Key::ArrowDown),
            up: i.consume_key(Modifiers::NONE, Key::ArrowUp),
            enter: i.consume_key(Modifiers::NONE, Key::Enter),
            escape: i.consume_key(Modifiers::NONE, Key::Escape),
            delete: i.consume_key(Modifiers::COMMAND, Key::Backspace)
                || i.consume_key(Modifiers::COMMAND, Key::Delete),
            pin: i.consume_key(Modifiers::COMMAND, Key::P),
            quit: i.consume_key(Modifiers::COMMAND, Key::Q),
        })
    }
}

/// What to do about the window's actual state, as a pure decision so the
/// states can be tested without a window server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fix {
    /// Nothing: the window server and this process agree.
    None,
    /// The window is on screen while it should be hidden. Drop the alpha so the
    /// correction is not visible, then order it out on the next pass — one step
    /// cannot do both, because an ordered-out window cannot be caught before the
    /// frame that shows it is painted.
    MakeInvisible,
    /// The alpha is already dropped; finish the job.
    OrderOut,
    /// Hidden, but left transparent by an interrupted correction. A window that
    /// is transparent when it is next shown reads as a hang, so put it back.
    RestoreAlpha,
}

/// `first_show_pending` says the alpha has been dropped deliberately, ahead of
/// the show eframe performs on its first painted frame. While that show is
/// still to come the transparency must be left alone: putting the alpha back
/// is exactly the frame that flashes the panel in at launch.
fn visibility_fix(
    shown: bool,
    alpha_hidden: bool,
    first_show_pending: bool,
    state: Option<macos::OwnWindow>,
) -> Fix {
    if shown {
        return Fix::None;
    }
    let Some(state) = state else {
        return Fix::None;
    };
    if !state.visible {
        if first_show_pending {
            return Fix::None;
        }
        return if state.alpha != 1.0 {
            Fix::RestoreAlpha
        } else {
            Fix::None
        };
    }
    if alpha_hidden {
        Fix::OrderOut
    } else {
        Fix::MakeInvisible
    }
}

/// Keep the highlight inside the rows that are actually on screen. `count` is
/// the number of visible rows, which the filter changes as it is typed.
fn clamp_selection(selected: usize, count: usize) -> usize {
    if count == 0 {
        0
    } else {
        selected.min(count - 1)
    }
}

pub struct Ui {
    core: Arc<Mutex<Core>>,
    sync_state: Arc<Mutex<SyncState>>,
    config: Config,
    /// Kept alive for the lifetime of the process; dropping either of these
    /// removes the icon or unregisters the hotkey.
    _tray: TrayIcon,
    _hotkey_manager: GlobalHotKeyManager,
    hotkey_id: u32,
    hotkey_note: Option<String>,
    filter: String,
    selected: usize,
    focus_filter: bool,
    scroll_to: Option<usize>,
    /// The app that was in front when the window opened, and therefore the
    /// app to paste into.
    previous: Option<FrontApp>,
    ax_trusted: bool,
    /// When the Accessibility grant was last re-read. macOS answers from tccd
    /// on every call, so this is only rate limiting, not a cache.
    ax_probe_at: Option<Instant>,
    allow_close: bool,
    /// Whether the window is currently on screen. Keyboard shortcuts are only
    /// acted on while it is, because while hidden egui hands back the input
    /// state of the last shown frame and would re-fire the last key.
    shown: bool,
    /// Set once the window's alpha has been dropped to hide a window the window
    /// server was about to show. See `reconcile_visibility`.
    alpha_hidden: bool,
    /// The alpha has been dropped ahead of the show eframe performs on its
    /// first painted frame, and that show has not happened yet. While it is
    /// set, the transparency is deliberate and must not be undone.
    first_show_pending: bool,
    cache: Option<(u64, String, Vec<Row>)>,
    notice_shown: Option<(String, Instant)>,
    /// Set while a permission dialog is up and the panel has been dropped out
    /// of the always-on-top band so the dialog is not hidden behind it.
    level_demoted: Option<Instant>,
    /// `--show` asked for the panel on the first frame, when there has been no
    /// hotkey or tray click to open it. Applied once and cleared.
    start_shown: bool,
    /// `--settings` asked for that window on the first frame instead.
    start_settings: bool,
    mode: Mode,
    /// Where config.json lives. Settings are written from here, because a
    /// setting that is not remembered is not a setting.
    dir: PathBuf,
    /// Whether the login item is enabled, as launchd last reported it. `None`
    /// when it cannot be read, or when there is no login item installed.
    startup_enabled: Option<bool>,
    /// When a setting last changed. See `CONFIG_SAVE_DELAY`.
    config_dirty_since: Option<Instant>,
}

#[derive(Clone)]
struct Row {
    index: usize,
    preview: String,
    pinned: bool,
}

impl Ui {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        core: Arc<Mutex<Core>>,
        sync_state: Arc<Mutex<SyncState>>,
        config: Config,
        tray: TrayIcon,
        hotkey_manager: GlobalHotKeyManager,
        hotkey_id: u32,
        hotkey_note: Option<String>,
        dir: PathBuf,
        start_shown: bool,
        start_settings: bool,
    ) -> Self {
        let ax_trusted = macos::ax_trusted();
        if config.paste_on_select && !ax_trusted {
            crate::logln!(
                "ui: auto-paste is on but Accessibility permission is not granted; \
                 the entry is copied and the window closes, but Cmd+V is not sent"
            );
        }
        // eframe shows the window itself once it has painted a frame, whatever
        // `with_visible(false)` asked for ("we keep hidden until we've painted
        // something"), so a menu-bar app that has never been opened flashes on
        // screen at startup. Dropping the alpha first makes the frame it shows
        // fully transparent. App::new can run before the window exists, so the
        // first `logic` pass retries when this returns false.
        let first_show_pending = !start_shown;
        let alpha_hidden = first_show_pending && macos::own_window_set_alpha(0.0);
        Self {
            core,
            sync_state,
            config,
            _tray: tray,
            _hotkey_manager: hotkey_manager,
            hotkey_id,
            hotkey_note,
            filter: String::new(),
            selected: 0,
            focus_filter: false,
            scroll_to: None,
            previous: None,
            ax_trusted,
            ax_probe_at: None,
            allow_close: false,
            shown: false,
            alpha_hidden,
            first_show_pending,
            cache: None,
            notice_shown: None,
            level_demoted: None,
            start_shown,
            start_settings,
            mode: Mode::List,
            dir,
            startup_enabled: None,
            config_dirty_since: None,
        }
    }

    fn rows(&mut self) -> Vec<Row> {
        let generation = self
            .core
            .lock()
            .map(|c| c.history.generation())
            .unwrap_or_default();
        let stale = match &self.cache {
            Some((cached_generation, cached_filter, _)) => {
                *cached_generation != generation || *cached_filter != self.filter
            }
            None => true,
        };
        if stale {
            let Ok(core) = self.core.lock() else {
                return Vec::new();
            };
            let indices = core.history.search(&self.filter);
            let rows = indices
                .into_iter()
                .map(|index| {
                    let entry = &core.history.entries()[index];
                    Row {
                        index,
                        preview: preview(&entry.text),
                        pinned: entry.pinned,
                    }
                })
                .collect::<Vec<_>>();
            self.cache = Some((generation, self.filter.clone(), rows));
        }
        self.cache
            .as_ref()
            .map(|(_, _, rows)| rows.clone())
            .unwrap_or_default()
    }

    fn show(&mut self, ctx: &egui::Context, mode: Mode) {
        // Capture who was in front BEFORE we take focus, because that is the
        // app a chosen entry should be pasted into, and the app focus has to
        // go back to afterwards.
        let me = std::process::id() as i32;
        let captured = match macos::frontmost_app() {
            Some(front) if is_remote_input_agent(&front) => {
                crate::logln!(
                    "ui: frontmost is {} · the pointer is on the other Mac, so there is \
                     no paste target and no focus to return here",
                    front.name
                );
                self.previous = None;
                false
            }
            Some(front) if front.pid != me => {
                self.previous = Some(front);
                true
            }
            // Already in front: a tray click while the window is up, or a
            // previous dismissal whose focus return did not land. Keep the
            // target we recorded earlier rather than overwriting it with us.
            _ => false,
        };
        self.mode = mode;
        // The list starts from an empty filter with the keyboard in it.
        // Settings is not a list, and must not take focus into a field it is
        // not showing.
        if mode == Mode::List {
            self.enter_list_state();
        } else {
            self.refresh_startup();
        }
        self.ax_trusted = macos::ax_trusted();
        self.shown = true;
        // The show this alpha was dropped for is happening now.
        self.first_show_pending = false;
        // Logged because the panel is otherwise invisible to every instrument
        // outside this process: nothing can tell whether the hotkey fired, and
        // a global hotkey that silently does nothing looks exactly like one
        // that was never pressed.
        let entries = self.core.lock().map(|c| c.history.len()).unwrap_or(0);
        // The target is logged with the show, because it is the one fact that
        // decides where a paste goes and nothing outside this process can
        // otherwise see it.
        match (&self.previous, captured) {
            (Some(t), true) => crate::logln!(
                "ui: shown ({mode:?}) · {entries} entries · target '{}' (pid {})",
                t.name,
                t.pid
            ),
            (Some(t), false) => crate::logln!(
                "ui: shown ({mode:?}) · {entries} entries · target '{}' (pid {}, kept from earlier)",
                t.name,
                t.pid
            ),
            (None, _) => {
                crate::logln!("ui: shown ({mode:?}) · {entries} entries · no target application")
            }
        }
        // Whether a paste is even possible, said at the moment it matters.
        // The startup warning goes stale the moment permission is granted.
        crate::logln!(
            "ui: auto-paste {}",
            if self.ax_trusted {
                "permitted"
            } else {
                "blocked (no Accessibility grant)"
            }
        );

        // Centred on the main screen (the one with the menu bar) every time it
        // is shown. Not "wherever it was last time": a panel that reappears at
        // a stale position, or on a display that is no longer attached, reads
        // as a bug in the app rather than as remembered state.
        let w = self.config.window_width as f64;
        let h = self.config.window_height as f64;
        match macos::centered_position(w, h) {
            Some((x, y)) => {
                // Logged because "the window is not where I expect" is
                // otherwise unanswerable from outside: this is the position
                // clint asked for, which separates a wrong calculation from
                // the window server putting it somewhere else.
                crate::logln!("ui: centred at ({x:.0}, {y:.0}) for {w:.0}x{h:.0}");
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    x as f32, y as f32,
                )));
            }
            None => crate::logln!("ui: no screen to centre on, leaving the window where it is"),
        }

        // A window hidden with alpha 0 must be made visible again before it is
        // shown, or the panel comes back invisible and looks like a hang — but
        // at the opacity that was chosen, never at solid. Ordering the window
        // out resets the alpha, so this is re-applied on every show rather
        // than once at startup.
        self.apply_opacity();
        // Settings is a window, so it gets a window's title bar and the traffic
        // lights that come with it. The list stays frameless: it is a launcher
        // at the end of a keystroke, and a title bar there costs a row of
        // entries to say a name nobody needs.
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(mode == Mode::Settings));
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(
            match mode {
                Mode::List => macos::WINDOW_TITLE,
                Mode::Settings => "clint settings",
            }
            .to_string(),
        ));
        self.alpha_hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        macos::activate_self();
        ctx.request_repaint();
    }

    /// The window's alpha, which depends on which of the two things it is
    /// showing.
    ///
    /// The list is the translucent panel. Settings is an ordinary window and is
    /// drawn solid — a settings pane you can read the document through is a
    /// panel somebody did not finish, and it makes small text hard to read.
    fn apply_opacity(&self) {
        let alpha = match self.mode {
            Mode::List => self.config.opacity as f64,
            Mode::Settings => 1.0,
        };
        macos::own_window_set_alpha(alpha);
    }

    fn hide(&mut self, ctx: &egui::Context) {
        if self.shown {
            crate::logln!("ui: hidden");
        }
        self.shown = false;
        // A setting changed a moment before the panel closed may still be
        // waiting out its delay, and the file is the only copy that survives.
        if self.config_dirty_since.is_some() {
            self.save_config();
        }
        self.flush();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    /// Keep "the window is visible" and `shown` saying the same thing.
    ///
    /// eframe breaks that on its own: its first painted frame calls
    /// `set_visible(true)` whatever `with_visible(false)` asked for ("we keep
    /// hidden until we've painted something"). So a menu-bar app that has never
    /// been opened comes up on screen anyway, positioned wherever the window
    /// server felt like, while this process believes it is hidden — and every
    /// key, Escape included, is gated on that belief. It looks like a window
    /// that cannot be closed.
    ///
    /// At startup the same leak is prevented rather than corrected: the alpha
    /// is dropped in `new` (or on the first pass here) so the frame eframe
    /// shows is transparent, and `first_show_pending` keeps that drop from
    /// being undone before the show it is waiting for.
    ///
    /// The correction is two steps because it has to be: drop the alpha first
    /// (before the frame that follows gets painted, so the show cannot flash),
    /// then order the window out on the next pass. After that this is a
    /// reconcile loop — one AppKit read per frame while hidden, and a logged
    /// correction if reality ever disagrees again, which is what makes a
    /// regression here visible instead of silent.
    fn reconcile_visibility(&mut self, ctx: &egui::Context) {
        // The alpha has to be down before eframe's own first show, and
        // `App::new` may run before the window exists to drop it on. `logic`
        // runs before the frame is painted, so retrying here is still early
        // enough to be ahead of that show.
        if self.first_show_pending && !self.shown && !self.alpha_hidden {
            self.alpha_hidden = macos::own_window_set_alpha(0.0);
        }
        let fix = visibility_fix(
            self.shown,
            self.alpha_hidden,
            self.first_show_pending,
            macos::own_window_state(),
        );
        match fix {
            Fix::None => {}
            Fix::MakeInvisible => {
                macos::own_window_set_alpha(0.0);
                self.alpha_hidden = true;
                // Ask egui to hide it as well, so its own idea of the window
                // matches what has just been done to it.
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                ctx.request_repaint();
                if let Some(state) = macos::own_window_state() {
                    crate::logln!(
                        "ui: the framework showed the window while hidden · taking it back \
                         down (it was at ({:.0}, {:.0}) {:.0}x{:.0})",
                        state.origin.0,
                        state.origin.1,
                        state.size.0,
                        state.size.1
                    );
                }
            }
            Fix::OrderOut => {
                macos::own_window_order_out();
                macos::own_window_set_alpha(1.0);
                self.alpha_hidden = false;
                // Whatever show was pending has now happened — transparently
                // and unseen, which is the whole point.
                self.first_show_pending = false;
            }
            Fix::RestoreAlpha => {
                macos::own_window_set_alpha(1.0);
                self.alpha_hidden = false;
            }
        }
    }

    /// Hide, and hand the keyboard back to where the user came from.
    ///
    /// Showing the panel has to take key focus — the filter box needs
    /// keystrokes — so focus has to be handed back explicitly on the way out.
    /// Ordering a window out does not do it: this is a menu-bar accessory app
    /// and macOS leaves the activation with us, so without this the window
    /// closes onto a front application that owns no windows and the next
    /// keystroke goes nowhere. That is the "the window steals the focus"
    /// symptom, and it happens whether or not anything is pasted.
    fn restore_focus(&self) {
        let Some(target) = self.previous.clone() else {
            crate::logln!("focus: no previous application recorded, nothing to return to");
            return;
        };
        // Off the UI thread: returning focus has to wait for another process
        // to react, and the frame loop must keep running.
        std::thread::spawn(move || macos::give_focus_back(&target));
    }

    /// Dismissed without choosing: window down, focus back where it was.
    fn dismiss(&mut self, ctx: &egui::Context) {
        self.hide(ctx);
        self.restore_focus();
    }

    fn flush(&mut self) {
        if let Ok(mut core) = self.core.lock() {
            core.flush(Instant::now());
        }
    }

    /// Put the list back to the state a fresh showing starts in.
    fn enter_list_state(&mut self) {
        self.filter.clear();
        self.selected = 0;
        self.scroll_to = Some(0);
        self.focus_filter = true;
    }

    /// Re-read whether the login item is enabled.
    ///
    /// `None` covers both "no login item installed" and "launchd did not
    /// answer", and the settings row says which: a checkbox that cannot take
    /// effect must not look like one that can.
    fn refresh_startup(&mut self) {
        self.startup_enabled = if startup::is_installed() {
            startup::is_enabled()
        } else {
            None
        };
    }

    /// A setting changed. The write waits out `CONFIG_SAVE_DELAY` so a slider
    /// being dragged rewrites the file once, not sixty times a second.
    fn mark_config_dirty(&mut self) {
        self.config_dirty_since = Some(Instant::now());
    }

    fn save_config(&mut self) {
        self.config_dirty_since = None;
        if let Err(e) = config::save(&self.dir, &self.config) {
            let text = format!("could not save settings: {e}");
            crate::logln!("ui: {text}");
            self.notice_shown = Some((text, Instant::now()));
        }
    }

    /// Write a pending change once it has stopped moving.
    fn save_config_if_settled(&mut self, ctx: &egui::Context) {
        match self.config_dirty_since {
            Some(since) if since.elapsed() >= CONFIG_SAVE_DELAY => self.save_config(),
            Some(_) => {
                // Keep the frame loop turning, so the write does not have to
                // wait for an unrelated event to arrive.
                ctx.request_repaint_after(CONFIG_SAVE_DELAY);
            }
            None => {}
        }
    }

    fn choose(&mut self, ctx: &egui::Context, index: usize) {
        let activated = match self.core.lock() {
            Ok(mut core) => core.activate(index),
            Err(_) => false,
        };
        if !activated {
            return;
        }
        self.hide(ctx);
        if !self.config.paste_on_select {
            self.restore_focus();
            return;
        }
        if !self.ax_trusted {
            // Logged rather than only noticed: the notice lives in a window
            // that is already hidden, so on its own it tells nobody anything.
            crate::logln!("paste: Accessibility not granted — entry copied, focus returned");
            // They just asked for a paste, so this is the one moment the
            // system dialog is not an interruption. It is also the only route
            // that enrols clint in the Accessibility list at all.
            macos::ax_trusted_prompt();
            self.notice_shown = Some((
                "Copied, but auto-paste needs Accessibility permission".to_string(),
                Instant::now(),
            ));
            self.restore_focus();
            return;
        }
        match self.previous.clone() {
            Some(target) => {
                // On its own thread: it waits for the activation to land, and
                // this thread has to keep running.
                std::thread::spawn(move || macos::paste_into(&target));
            }
            None => {
                crate::logln!("ui: no previous application recorded, not auto-pasting");
                self.restore_focus();
            }
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        if self.config_dirty_since.is_some() {
            self.save_config();
        }
        self.flush();
        self.allow_close = true;
        self.shown = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        let keys = Keys::take(ctx);

        // Escape and Quit work in both modes. Everything below acts on the
        // list, and would otherwise act on one the window is not showing.
        if keys.escape {
            self.dismiss(ctx);
            return;
        }
        if keys.quit {
            self.quit(ctx);
            return;
        }
        if self.mode != Mode::List {
            return;
        }

        let count = self.rows().len();
        // A filter that shrinks the list, or an eviction that removes the
        // highlighted row, can leave the index past the end. Clamping here
        // rather than only after a keypress means the highlight is always on
        // a visible row and Enter always has something to act on.
        self.selected = clamp_selection(self.selected, count);

        if keys.down {
            self.selected = clamp_selection(self.selected.saturating_add(1), count);
            self.scroll_to = Some(self.selected);
        }
        if keys.up {
            self.selected = clamp_selection(self.selected.saturating_sub(1), count);
            self.scroll_to = Some(self.selected);
        }
        if keys.enter {
            if let Some(index) = self.rows().get(self.selected).map(|r| r.index) {
                self.choose(ctx, index);
            }
        }
        if keys.delete {
            if let Some(row) = self.rows().get(self.selected).cloned() {
                if let Ok(mut core) = self.core.lock() {
                    core.remove(row.index);
                }
                self.selected = clamp_selection(self.selected, self.rows().len());
            }
        }
        if keys.pin {
            if let Some(row) = self.rows().get(self.selected).cloned() {
                if let Ok(mut core) = self.core.lock() {
                    core.set_pin(row.index, !row.pinned);
                }
            }
        }
    }

    /// Keep `ax_trusted` saying what macOS says.
    ///
    /// Nothing here is cached by us: `ax_trusted()` asks tccd on every call, so
    /// a grant made a second ago is already visible. What was wrong was WHEN we
    /// asked — only on show — so granting permission while the window was open
    /// changed nothing on screen and read as "it needs a restart". Measured
    /// 2026-12-01: the user granted, pressed the hotkey repeatedly, and every
    /// attempt logged "auto-paste blocked" while the pane showed the toggle on.
    /// (The grant really had failed there, for a different reason — the stored
    /// code requirement stopped matching the binary — but a stale banner is
    /// indistinguishable from a stale permission, so both had to be fixed.)
    fn poll_accessibility(&mut self) {
        if !self.shown {
            return;
        }
        if let Some(at) = self.ax_probe_at {
            if at.elapsed() < AX_PROBE_INTERVAL {
                return;
            }
        }
        self.ax_probe_at = Some(Instant::now());
        let trusted = macos::ax_trusted();
        if trusted == self.ax_trusted {
            return;
        }
        crate::logln!(
            "accessibility: now {}",
            if trusted { "granted" } else { "revoked" }
        );
        self.ax_trusted = trusted;
        if trusted {
            // A refusal recorded before the grant is no longer news, and
            // leaving it up contradicts the banner that has just cleared.
            if let Some((text, _)) = &self.notice_shown {
                if text.contains("Accessibility") {
                    self.notice_shown = None;
                }
            }
        }
    }


    /// Ask macOS for the Accessibility grant — the dialog and nothing else.
    ///
    /// The dialog owns its own "Show System Settings" button, so opening the
    /// pane from here as well answers a question the user has not been asked
    /// yet, and the pane lands with no clint row in it because clint is not
    /// enrolled until the dialog has been answered. Measured 2026-12-01: that
    /// empty pane read as a grant that would not take. The pane is still
    /// reachable, as its own control, for the case where macOS suppresses the
    /// dialog after a past refusal.
    fn request_accessibility(&mut self) {
        if macos::ax_trusted() {
            self.ax_trusted = true;
            return;
        }
        macos::set_panel_floating(false);
        self.level_demoted = Some(Instant::now());
        macos::ax_trusted_prompt();
    }

    /// Put the panel back above other windows once the dialog is out of the way.
    fn restore_window_level(&mut self) {
        let Some(since) = self.level_demoted else {
            return;
        };
        if !self.ax_trusted && since.elapsed() < PROMPT_DEMOTE {
            return;
        }
        macos::set_panel_floating(true);
        self.level_demoted = None;
    }

    fn poll_global_input(&mut self, ctx: &egui::Context) {
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                // The menu-bar icon is the way in to the app's own settings:
                // the hotkey is the frequent action and keeps the list, and
                // settings opens onto the list in one more click.
                crate::logln!("ui: tray click · settings");
                self.show(ctx, Mode::Settings);
            }
        }
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.id() == self.hotkey_id && event.state() == HotKeyState::Pressed {
                crate::logln!("ui: hotkey pressed · list");
                self.show(ctx, Mode::List);
            }
        }
    }

    fn draw(&mut self, root: &mut egui::Ui) {
        match self.mode {
            Mode::List => self.draw_list(root),
            Mode::Settings => self.draw_settings(root),
        }
    }

    fn draw_list(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        let Palette {
            background,
            border,
            highlight,
            warning,
        } = palette(&ctx);

        let mut activated: Option<usize> = None;
        let mut pin_toggle: Option<(usize, bool)> = None;
        let mut deleted: Option<usize> = None;
        let mut clear_requested = false;
        let mut quit_requested = false;
        // Permission controls are declared here and acted on after the panel
        // closes, like the other requests above: they need `&mut self` and the
        // panel closures hold a borrow of it.
        let mut grant_requested = false;
        let mut open_pane_requested = false;

        let rows = self.rows();
        let total = self
            .core
            .lock()
            .map(|c| c.history.len())
            .unwrap_or_default();

        egui::Panel::top("clint_filter")
            .frame(
                egui::Frame::NONE
                    .fill(background)
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 8,
                        top: 8,
                        bottom: 6,
                    }),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    // Escape hides the panel, but a window with no visible way
                    // out is one dropped keystroke away from looking stuck —
                    // and a stuck-looking window is exactly what a leaked one
                    // looked like.
                    //
                    // On the LEFT: the panel is frameless, so this is the only
                    // close control it has, and a Mac user reaches for the
                    // top-left corner without looking.
                    let height = ui.spacing().interact_size.y;
                    let close_width = 26.0;
                    if ui
                        .add_sized([close_width, height], egui::Button::new(CLOSE_GLYPH))
                        .on_hover_text("close · Esc")
                        .clicked()
                    {
                        self.hide(ui.ctx());
                    }
                    let field_width = ui.available_width().max(60.0);
                    let response = ui.add_sized(
                        [field_width, height],
                        egui::TextEdit::singleline(&mut self.filter)
                            .hint_text("filter clipboard history"),
                    );
                    if self.focus_filter {
                        response.request_focus();
                        self.focus_filter = false;
                    }
                });
            });

        egui::Panel::bottom("clint_status")
            .frame(
                egui::Frame::NONE
                    .fill(background)
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 8,
                        top: 4,
                        bottom: 6,
                    })
                    .stroke(egui::Stroke::new(1.0, border)),
            )
            .show(root, |ui| {
                let (peer_count, sent, last_rx, sync_error) = match self.sync_state.lock() {
                    Ok(state) => (
                        state.peers.len(),
                        state.sent,
                        state.last_rx.clone(),
                        state.last_error.clone(),
                    ),
                    Err(_) => (0, 0, None, None),
                };

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("{total} entries")).size(11.0));
                    if rows.len() != total {
                        ui.label(egui::RichText::new(format!("({} shown)", rows.len())).size(11.0));
                    }
                    let sync_label = if peer_count > 0 {
                        format!("· {peer_count} peer(s), {sent} sent")
                    } else {
                        "· sync: no peers".to_string()
                    };
                    ui.label(egui::RichText::new(sync_label).size(11.0));
                    if let Some(rx) = last_rx {
                        ui.label(egui::RichText::new(format!("· last from {rx}")).size(11.0));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Quit").clicked() {
                            quit_requested = true;
                        }
                        if ui.small_button("Clear").clicked() {
                            clear_requested = true;
                        }
                        if let Some(row) = rows.get(self.selected) {
                            let label = if row.pinned { "Unpin" } else { "Pin" };
                            if ui.small_button(label).clicked() {
                                pin_toggle = Some((row.index, !row.pinned));
                            }
                        }
                    });
                });

                let notice = self
                    .core
                    .lock()
                    .ok()
                    .and_then(|core| core.last_notice().map(|n| n.to_string()))
                    .or(sync_error);
                if let Some(text) = notice {
                    ui.label(egui::RichText::new(text).size(11.0).color(warning));
                } else if self.config.paste_on_select && !self.ax_trusted {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Auto-paste needs Accessibility permission.")
                                .size(11.0)
                                .color(warning),
                        );
                        if ui.small_button("Grant…").clicked() {
                            // The dialog only. It owns its own "Show System
                            // Settings" button, and opening the pane from here
                            // as well answers a question the user has not been
                            // asked yet — the pane then lands with no row in it,
                            // because clint is not enrolled until the dialog
                            // has been answered. Measured 2026-12-01: that
                            // empty pane read as a grant that would not take.
                            grant_requested = true;
                        }
                        if ui
                            .small_button("Open Settings")
                            .on_hover_text(
                                "For when macOS suppresses the dialog after a past refusal",
                            )
                            .clicked()
                        {
                            open_pane_requested = true;
                        }
                    });
                } else if let Some(note) = &self.hotkey_note {
                    ui.label(egui::RichText::new(note).size(11.0).color(warning));
                } else if let Some((text, since)) = &self.notice_shown {
                    if since.elapsed() < NOTICE_LIFETIME {
                        ui.label(egui::RichText::new(text).size(11.0).color(warning));
                    }
                }
            });

        if grant_requested {
            self.request_accessibility();
        }
        if open_pane_requested {
            macos::open_accessibility_settings();
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(background)
                    .inner_margin(egui::Margin {
                        left: 4,
                        right: 4,
                        top: 2,
                        bottom: 2,
                    }),
            )
            .show(root, |ui| {
                if rows.is_empty() {
                    ui.add_space(12.0);
                    ui.label(
                        egui::RichText::new(if total == 0 {
                            "Nothing copied yet."
                        } else {
                            "No entry matches the filter."
                        })
                        .size(12.0)
                        .weak(),
                    );
                    return;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (position, row) in rows.iter().enumerate() {
                            let selected = position == self.selected;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let mark = if row.pinned {
                                    egui::RichText::new(pin_glyph(true))
                                        .size(12.0)
                                        .color(warning)
                                } else {
                                    egui::RichText::new(pin_glyph(false))
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color())
                                };
                                let pin = ui
                                    .add_sized(
                                        [SIDE_BUTTON, ROW_HEIGHT],
                                        egui::Button::new(mark).frame(false),
                                    )
                                    .on_hover_text(if row.pinned {
                                        "pinned · click to unpin"
                                    } else {
                                        "pin this entry"
                                    });
                                if pin.clicked() {
                                    pin_toggle = Some((row.index, !row.pinned));
                                }
                                let width = ui.available_width() - SIDE_BUTTON - 2.0;
                                let mut button = egui::Button::new(
                                    egui::RichText::new(row.preview.as_str())
                                        .monospace()
                                        .size(12.0),
                                )
                                .truncate()
                                .selected(selected);
                                if selected {
                                    button = button.fill(highlight);
                                }
                                let label = ui.add_sized([width.max(48.0), ROW_HEIGHT], button);
                                if label.clicked() {
                                    activated = Some(row.index);
                                }
                                let remove = ui.add_sized(
                                    [SIDE_BUTTON, ROW_HEIGHT],
                                    egui::Button::new("x").frame(false),
                                );
                                if remove.clicked() {
                                    deleted = Some(row.index);
                                }
                                if self.scroll_to == Some(position) {
                                    ui.scroll_to_rect(label.rect, Some(egui::Align::Center));
                                }
                            });
                        }
                    });
            });

        self.scroll_to = None;

        if let Some((index, pin)) = pin_toggle {
            if let Ok(mut core) = self.core.lock() {
                core.set_pin(index, pin);
            }
        }
        if let Some(index) = deleted {
            if let Ok(mut core) = self.core.lock() {
                core.remove(index);
            }
            self.selected = self.selected.min(self.rows().len().saturating_sub(1));
        }
        if clear_requested {
            if let Ok(mut core) = self.core.lock() {
                core.clear_unpinned();
            }
            self.selected = 0;
        }
        if let Some(index) = activated {
            self.choose(&ctx, index);
        }
        if quit_requested {
            self.quit(&ctx);
        }
    }

    /// Settings: the same window, showing what the menu-bar icon opens.
    ///
    /// Every value is read into a local before the panels are built and
    /// written back after, because a change made mid-frame would take effect
    /// against a half-drawn window and egui borrows the widget state for the
    /// length of the closure.
    /// The settings window.
    ///
    /// A window, not the launcher in a second costume: opaque, with the title
    /// bar's own controls, and nothing on it that belongs to the clipboard
    /// list. An earlier version reused the list's furniture — an entry count,
    /// a sync footer, a "Clipboard history" button — which made a settings pane
    /// that was mostly a second copy of the thing it configures.
    fn draw_settings(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        let Palette {
            background,
            warning,
            ..
        } = palette(&ctx);

        let current_opacity = self.config.opacity;
        let current_paste = self.config.paste_on_select;
        let startup_enabled = self.startup_enabled;
        let installed = startup::is_installed();
        let ax_trusted = self.ax_trusted;
        let hotkey = self.config.hotkey.clone();
        let notice = self
            .notice_shown
            .as_ref()
            .filter(|(_, since)| since.elapsed() < NOTICE_LIFETIME)
            .map(|(text, _)| text.clone());

        let mut opacity = current_opacity;
        let mut paste_on_select = current_paste;
        let mut want_login: Option<bool> = None;
        let mut ask_for_permission = false;
        let mut quit = false;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(background)
                    .inner_margin(egui::Margin {
                        left: 14,
                        right: 14,
                        top: 12,
                        bottom: 12,
                    }),
            )
            .show(root, |ui| {
                ui.label(egui::RichText::new("Panel opacity").size(12.0).strong());
                ui.add_space(2.0);
                let mut shown = percent(opacity);
                if ui
                    .add(egui::Slider::new(&mut shown, 35..=100).suffix("%"))
                    .changed()
                {
                    opacity = shown as f32 / 100.0;
                }
                ui.label(
                    egui::RichText::new("This window stays solid; the panel is drawn at this.")
                        .size(11.0)
                        .color(ui.visuals().weak_text_color()),
                );

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);

                if ui
                    .checkbox(&mut paste_on_select, "Paste into the previous app")
                    .changed()
                {
                    // Applied below, with the rest.
                }
                if paste_on_select {
                    if ax_trusted {
                        ui.label(
                            egui::RichText::new("Accessibility permission granted.")
                                .size(11.0)
                                .color(ui.visuals().weak_text_color()),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(
                                "macOS has not granted Accessibility, so the entry is copied \
                                 and the window closes, but Cmd+V is not sent.",
                            )
                            .size(11.0)
                            .color(warning),
                        );
                        // The failure this actually is, most of the time: the
                        // pane lists clint with the switch ON, and it grants
                        // nothing, because the stored requirement belongs to a
                        // previous build of the binary. Toggling re-validates
                        // that same dead requirement, so the switch looks
                        // responsive and changes nothing. Removing the row is
                        // the only thing that works.
                        ui.label(
                            egui::RichText::new(
                                "If clint is already listed and switched on there, remove it \
                                 with − and grant again.",
                            )
                            .size(11.0)
                            .color(ui.visuals().weak_text_color()),
                        );
                        if ui.small_button("Grant…").clicked() {
                            ask_for_permission = true;
                        }
                    }
                }

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);

                match startup_enabled {
                    Some(enabled) => {
                        let mut run_at_login = enabled;
                        if ui.checkbox(&mut run_at_login, "Start at login").changed() {
                            want_login = Some(run_at_login);
                        }
                    }
                    None => {
                        let mut off = false;
                        ui.add_enabled(false, egui::Checkbox::new(&mut off, "Start at login"));
                        ui.label(
                            egui::RichText::new(if installed {
                                "launchd did not report a state for the login item."
                            } else {
                                "No login item installed."
                            })
                            .size(11.0)
                            .color(warning),
                        );
                    }
                }

                if let Some(text) = &notice {
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new(text).size(11.0).color(warning));
                }

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("{hotkey} opens the panel"))
                            .size(11.0)
                            .color(ui.visuals().weak_text_color()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Quit clint").clicked() {
                            quit = true;
                        }
                    });
                });
            });

        if ask_for_permission {
            self.request_accessibility();
            // Re-read immediately: the prompt may be answered without the user
            // coming back to this window, and waiting for the poll to catch up
            // is the thing that looked broken.
            self.ax_trusted = macos::ax_trusted();
        }
        if (opacity - current_opacity).abs() > f32::EPSILON {
            self.config.opacity = opacity;
            self.mark_config_dirty();
            // Applied to the panel on its next show, not here: this window is
            // opaque by design, so there is nothing to preview on it.
        }
        if paste_on_select != current_paste {
            self.config.paste_on_select = paste_on_select;
            self.ax_trusted = macos::ax_trusted();
            self.mark_config_dirty();
        }
        if let Some(want) = want_login {
            // Read the state back rather than trusting the write: this is a
            // launchd flag, and a checkbox that looks changed while the job
            // still loads at login is worse than one that snaps back.
            let outcome = startup::set_enabled(want);
            match &outcome {
                Ok(()) => crate::logln!(
                    "ui: start at login {}",
                    if want { "enabled" } else { "disabled" }
                ),
                Err(e) => {
                    crate::logln!("ui: start at login unchanged: {e}");
                    self.notice_shown = Some((e.clone(), Instant::now()));
                }
            }
            self.refresh_startup();
        }
        if quit {
            self.quit(&ctx);
        }
    }
}

impl eframe::App for Ui {
    /// Runs before every draw, and also while the window is hidden (that is
    /// the only route to code while hidden), so tray clicks, the hotkey and
    /// the close/hide rule all live here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keeps the loop turning while hidden, so a tray click does not have
        // to wait for an unrelated repaint.
        ctx.request_repaint_after(Duration::from_millis(80));

        if std::mem::take(&mut self.start_shown) {
            let mode = if std::mem::take(&mut self.start_settings) {
                Mode::Settings
            } else {
                Mode::List
            };
            self.show(ctx, mode);
        }

        self.save_config_if_settled(ctx);

        self.poll_global_input(ctx);
        self.poll_accessibility();
        self.restore_window_level();
        self.reconcile_visibility(ctx);

        if ctx.input(|i| i.viewport().close_requested()) {
            if self.allow_close {
                self.flush();
            } else {
                // The red button and Cmd+W mean "hide", not "quit".
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.dismiss(ctx);
            }
        }

        if self.shown {
            self.handle_keyboard(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    fn on_exit(&mut self) {
        self.flush();
    }
}

/// One line, whitespace collapsed, capped. A row must never change height
/// because of what somebody copied.
pub fn preview(text: &str) -> String {
    if text.is_empty() {
        return "(empty)".to_string();
    }
    if text.trim().is_empty() {
        // Worth showing explicitly: a single space is a real value here.
        return format!("(whitespace, {} chars)", text.chars().count());
    }
    let mut out = String::with_capacity(PREVIEW_CHARS + 4);
    let mut written = 0usize;
    let mut last_was_space = false;
    for ch in text.chars() {
        let ch = match ch {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        };
        if ch == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        out.push(ch);
        written += 1;
        if written >= PREVIEW_CHARS {
            out.push_str("...");
            break;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list is the only way to choose: Up/Down move, Enter takes.
    fn keys_for(events: Vec<egui::Event>) -> Keys {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut keys = Keys::default();
        // There is no renderer here, and egui panics when a frame's texture
        // deltas are dropped unapplied: drawing text allocates a font atlas
        // texture, so every one of these tests hit that panic and none of them
        // could pass. Clearing the deltas is the documented way to say "this
        // frame was never going to be drawn".
        let mut output = ctx.run_ui(input, |ui| keys = Keys::take(ui.ctx()));
        output.textures_delta.clear();
        keys
    }

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn own(visible: bool, alpha: f64) -> Option<macos::OwnWindow> {
        Some(macos::OwnWindow {
            visible,
            alpha,
            origin: (0.0, 0.0),
            size: (460.0, 520.0),
        })
    }

    /// eframe shows the root window on its first painted frame whatever
    /// `with_visible(false)` asked for, so a menu-bar app that has never been
    /// opened comes up on screen. Everything that answers the keyboard is gated
    /// on `shown`, so a window that leaks visible cannot be closed with Escape:
    /// it reads as a hang, and preventing that is what this decision is for.
    #[test]
    fn a_window_that_leaks_visible_is_taken_back_down() {
        // The leak: on screen, opaque, while this process believes it is hidden.
        assert_eq!(
            visibility_fix(false, false, false, own(true, 1.0)),
            Fix::MakeInvisible
        );
        // Second pass: already transparent, so it can be ordered out unseen.
        assert_eq!(
            visibility_fix(false, true, false, own(true, 0.0)),
            Fix::OrderOut
        );
    }

    #[test]
    fn a_hidden_window_is_left_alone() {
        // Hidden and opaque: the normal state of a menu-bar app.
        assert_eq!(
            visibility_fix(false, false, false, own(false, 1.0)),
            Fix::None
        );
        // No window yet, or not on the main thread.
        assert_eq!(visibility_fix(false, false, false, None), Fix::None);
    }

    /// A correction that stopped between its two steps leaves the window
    /// transparent. If that is not undone, the next show makes it visible with
    /// alpha 0 — a panel that is there and cannot be seen or clicked.
    #[test]
    fn an_interrupted_correction_is_undone() {
        assert_eq!(
            visibility_fix(false, true, false, own(false, 0.0)),
            Fix::RestoreAlpha
        );
    }

    /// The startup flash. eframe shows the window on its first painted frame
    /// whatever `with_visible(false)` asked for, so the alpha is dropped ahead
    /// of that show. Restoring it before the show happens is exactly the frame
    /// that flashes the panel in at launch, so the pending drop must survive
    /// this pass.
    #[test]
    fn the_drop_that_precedes_the_first_show_is_not_undone() {
        assert_eq!(
            visibility_fix(false, true, true, own(false, 0.0)),
            Fix::None
        );
        // Once the framework has shown it — transparently — the same pass takes
        // it back down, unseen.
        assert_eq!(
            visibility_fix(false, true, true, own(true, 0.0)),
            Fix::OrderOut
        );
    }

    /// An empty mark is invisible, which is how the pin column looked: nothing
    /// in the slot, and nothing to say the slot was a control. Distinctness is
    /// the other half — one mark for both states is the same bug.
    #[test]
    fn the_pin_column_marks_both_states() {
        assert_ne!(pin_glyph(true), pin_glyph(false));
        for pinned in [true, false] {
            assert!(!pin_glyph(pinned).trim().is_empty());
        }
    }

    /// Seen live, not imagined: with the pointer parked on the other Mac this
    /// app is reported as the frontmost application, and it must not be taken
    /// for something a paste could go to.
    #[test]
    fn a_machine_sharing_agent_is_not_a_paste_target() {
        let agent = FrontApp {
            pid: 882,
            name: "Universal Control".to_string(),
        };
        assert!(is_remote_input_agent(&agent));
        let chrome = FrontApp {
            pid: 1058,
            name: "Google Chrome".to_string(),
        };
        assert!(!is_remote_input_agent(&chrome));
    }

    #[test]
    fn opacity_is_shown_as_whole_percent() {
        assert_eq!(percent(0.8), 80);
        assert_eq!(percent(1.0), 100);
        assert_eq!(percent(config::OPACITY_FLOOR), 35);
        // The slider's range and the stored floor are the same number, so a
        // value the file allows is reachable from the control.
        assert_eq!(percent(config::OPACITY_FLOOR), 35);
    }

    /// While the panel is up, the window server saying "visible" is the correct
    /// answer, not a leak: the decision must not touch it, or a reconcile pass
    /// would hide the window the user is typing into.
    #[test]
    fn a_shown_panel_is_never_touched() {
        assert_eq!(
            visibility_fix(true, false, false, own(true, 1.0)),
            Fix::None
        );
        assert_eq!(visibility_fix(true, true, false, own(true, 0.0)), Fix::None);
    }

    #[test]
    fn arrows_and_enter_are_read_from_the_real_input_state() {
        let down = keys_for(vec![key_event(egui::Key::ArrowDown, egui::Modifiers::NONE)]);
        assert!(down.down && !down.up && !down.enter);
        assert_eq!(
            down,
            Keys {
                down: true,
                ..Keys::default()
            }
        );

        let up = keys_for(vec![key_event(egui::Key::ArrowUp, egui::Modifiers::NONE)]);
        assert_eq!(
            up,
            Keys {
                up: true,
                ..Keys::default()
            }
        );

        let enter = keys_for(vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(
            enter,
            Keys {
                enter: true,
                ..Keys::default()
            }
        );
    }

    #[test]
    fn typing_letters_is_not_a_command_so_the_filter_still_gets_them() {
        // Every letter must reach the text field; only the listed keys are
        // consumed as commands.
        let keys = keys_for(vec![egui::Event::Text("v".to_string())]);
        assert_eq!(keys, Keys::default());
    }

    #[test]
    fn a_consumed_arrow_is_not_left_for_the_focused_text_field() {
        // The mechanism that makes Up/Down work at all: `logic` consumes the
        // event, so a text field drawn afterwards cannot also act on it.
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            events: vec![key_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            ..Default::default()
        };
        let mut after = None;
        let mut output = ctx.run_ui(input, |ui| {
            assert!(Keys::take(ui.ctx()).down, "the arrow must be read");
            after = Some(ui.ctx().input(|i| i.key_pressed(egui::Key::ArrowDown)));
        });
        output.textures_delta.clear();
        assert_eq!(after, Some(false), "it must not still be queued");
    }

    #[test]
    fn down_stops_at_the_last_row() {
        // The same two steps the key handler takes: saturating_add, then clamp.
        let step_down =
            |selected: usize, count: usize| clamp_selection(selected.saturating_add(1), count);
        assert_eq!(step_down(0, 2), 1);
        assert_eq!(step_down(1, 2), 1, "the last row is the end of the list");
        assert_eq!(step_down(5, 6), 5);
        assert_eq!(step_down(999, 6), 5);
    }

    #[test]
    fn up_at_the_top_stays_at_the_top() {
        assert_eq!(clamp_selection(0usize.saturating_sub(1), 3), 0);
        assert_eq!(clamp_selection(1usize.saturating_sub(1), 3), 0);
    }

    #[test]
    fn a_filter_that_shrinks_the_list_pulls_the_highlight_onto_a_real_row() {
        // Filtering 100 entries down to 2 leaves the old index past the end;
        // without the clamp the highlight vanishes and Enter does nothing.
        assert_eq!(clamp_selection(57, 2), 1);
        assert_eq!(clamp_selection(57, 1), 0);
        assert_eq!(clamp_selection(0, 0), 0);
    }

    #[test]
    fn a_short_entry_is_shown_as_is() {
        assert_eq!(preview("hello"), "hello");
    }

    #[test]
    fn newlines_and_tabs_become_spaces_on_one_line() {
        assert_eq!(preview("one\ntwo\tthree"), "one two three");
    }

    #[test]
    fn runs_of_whitespace_collapse() {
        assert_eq!(preview("a    b\n\n\nc"), "a b c");
    }

    #[test]
    fn a_long_entry_is_capped() {
        let long = "x".repeat(500);
        let shown = preview(&long);
        assert_eq!(shown.chars().count(), PREVIEW_CHARS + 3);
        assert!(shown.ends_with("..."));
    }

    #[test]
    fn capping_counts_characters_not_bytes() {
        // A multi-byte entry must not be cut mid-character.
        let text = "é".repeat(500);
        let shown = preview(&text);
        assert_eq!(shown.chars().count(), PREVIEW_CHARS + 3);
        assert!(shown.is_char_boundary(shown.len()));
    }

    #[test]
    fn whitespace_only_is_labelled_rather_than_looking_blank() {
        assert_eq!(preview(" "), "(whitespace, 1 chars)");
        assert_eq!(preview("\n\n"), "(whitespace, 2 chars)");
        assert_eq!(preview(""), "(empty)");
    }

    #[test]
    fn leading_and_trailing_spaces_are_trimmed_from_the_preview() {
        assert_eq!(preview("  indented  "), "indented");
    }
}
