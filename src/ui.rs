//! The window: a filter box, a list, and a status line.
//!
//! The window exists only while it is on screen. Closing it hides it, the
//! process keeps running behind the menu-bar icon, and the hotkey brings it
//! back — the same shape as Clint's tray popup.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::{MouseButtonState, TrayIcon, TrayIconEvent};

use crate::config::Config;
use crate::core::Core;
use crate::macos::{self, FrontApp};
use crate::sync::SyncState;

/// Longest preview drawn in a row, in characters.
const PREVIEW_CHARS: usize = 110;
/// How long a notice stays on screen.
const NOTICE_LIFETIME: Duration = Duration::from_secs(6);
const ROW_HEIGHT: f32 = 22.0;
const SIDE_BUTTON: f32 = 18.0;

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

fn visibility_fix(shown: bool, alpha_hidden: bool, state: Option<macos::OwnWindow>) -> Fix {
    if shown {
        return Fix::None;
    }
    let Some(state) = state else {
        return Fix::None;
    };
    if !state.visible {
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
    allow_close: bool,
    /// Whether the window is currently on screen. Keyboard shortcuts are only
    /// acted on while it is, because while hidden egui hands back the input
    /// state of the last shown frame and would re-fire the last key.
    shown: bool,
    /// Set once the window's alpha has been dropped to hide a window the window
    /// server was about to show. See `reconcile_visibility`.
    alpha_hidden: bool,
    cache: Option<(u64, String, Vec<Row>)>,
    notice_shown: Option<(String, Instant)>,
    /// `--show` asked for the panel on the first frame, when there has been no
    /// hotkey or tray click to open it. Applied once and cleared.
    start_shown: bool,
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
        start_shown: bool,
    ) -> Self {
        let ax_trusted = macos::ax_trusted();
        if config.paste_on_select && !ax_trusted {
            crate::logln!(
                "ui: auto-paste is on but Accessibility permission is not granted; \
                 the entry is copied and the window closes, but Cmd+V is not sent"
            );
        }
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
            allow_close: false,
            shown: false,
            alpha_hidden: false,
            cache: None,
            notice_shown: None,
            start_shown,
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

    fn show(&mut self, ctx: &egui::Context) {
        // Capture who was in front BEFORE we take focus, because that is the
        // app a chosen entry should be pasted into, and the app focus has to
        // go back to afterwards.
        let me = std::process::id() as i32;
        let captured = match macos::frontmost_app() {
            Some(front) if front.pid != me => {
                self.previous = Some(front);
                true
            }
            // Already in front: a tray click while the window is up, or a
            // previous dismissal whose focus return did not land. Keep the
            // target we recorded earlier rather than overwriting it with us.
            _ => false,
        };
        self.filter.clear();
        self.selected = 0;
        self.scroll_to = Some(0);
        self.focus_filter = true;
        self.ax_trusted = macos::ax_trusted();
        self.shown = true;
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
                "ui: shown · {entries} entries · target '{}' (pid {})",
                t.name,
                t.pid
            ),
            (Some(t), false) => crate::logln!(
                "ui: shown · {entries} entries · target '{}' (pid {}, kept from earlier)",
                t.name,
                t.pid
            ),
            (None, _) => {
                crate::logln!("ui: shown · {entries} entries · no target application")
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

        // A window hidden with alpha 0 must be opaque again before it is
        // shown, or the panel comes back invisible and looks like a hang.
        macos::own_window_set_alpha(1.0);
        self.alpha_hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        macos::activate_self();
        ctx.request_repaint();
    }

    fn hide(&mut self, ctx: &egui::Context) {
        if self.shown {
            crate::logln!("ui: hidden");
        }
        self.shown = false;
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
    /// The correction is two steps because it has to be: drop the alpha first
    /// (before the frame that follows gets painted, so the show cannot flash),
    /// then order the window out on the next pass. After that this is a
    /// reconcile loop — one AppKit read per frame while hidden, and a logged
    /// correction if reality ever disagrees again, which is what makes a
    /// regression here visible instead of silent.
    fn reconcile_visibility(&mut self, ctx: &egui::Context) {
        let fix = visibility_fix(
            self.shown,
            self.alpha_hidden,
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
        self.flush();
        self.allow_close = true;
        self.shown = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        let keys = Keys::take(ctx);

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
        if keys.escape {
            self.dismiss(ctx);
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
        if keys.quit {
            self.quit(ctx);
        }
    }

    fn poll_global_input(&mut self, ctx: &egui::Context) {
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                crate::logln!("ui: tray click");
                self.show(ctx);
            }
        }
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.id() == self.hotkey_id && event.state() == HotKeyState::Pressed {
                crate::logln!("ui: hotkey pressed");
                self.show(ctx);
            }
        }
    }

    fn draw(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        let dark = ctx.theme() == egui::Theme::Dark;
        let background = if dark {
            egui::Color32::from_rgb(28, 28, 30)
        } else {
            egui::Color32::from_rgb(248, 248, 250)
        };
        let border = if dark {
            egui::Color32::from_rgb(58, 58, 62)
        } else {
            egui::Color32::from_rgb(206, 206, 212)
        };
        let highlight = if dark {
            egui::Color32::from_rgb(50, 62, 82)
        } else {
            egui::Color32::from_rgb(212, 228, 250)
        };
        let warning = egui::Color32::from_rgb(214, 140, 40);

        let mut activated: Option<usize> = None;
        let mut pin_toggle: Option<(usize, bool)> = None;
        let mut deleted: Option<usize> = None;
        let mut clear_requested = false;
        let mut quit_requested = false;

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
                    // looked like. The field is sized explicitly rather than
                    // left to fill, so the button cannot be pushed off the row.
                    let height = ui.spacing().interact_size.y;
                    let close_width = 24.0;
                    let field_width =
                        (ui.available_width() - close_width - ui.spacing().item_spacing.x)
                            .max(60.0);
                    let response = ui.add_sized(
                        [field_width, height],
                        egui::TextEdit::singleline(&mut self.filter)
                            .hint_text("filter clipboard history"),
                    );
                    if self.focus_filter {
                        response.request_focus();
                        self.focus_filter = false;
                    }
                    if ui
                        .add_sized([close_width, height], egui::Button::new("✕"))
                        .on_hover_text("close · Esc")
                        .clicked()
                    {
                        self.hide(ui.ctx());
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
                            // The prompt is what puts clint in the list; the
                            // pane on its own is a list clint is not in, so
                            // opening only that leaves the advice unfollowable.
                            // Both, because the dialog can be suppressed after
                            // a past refusal, and the pane is the fallback.
                            macos::ax_trusted_prompt();
                            macos::open_accessibility_settings();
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
                                let pin = ui.add_sized(
                                    [SIDE_BUTTON, ROW_HEIGHT],
                                    egui::Button::new(if row.pinned { "*" } else { " " })
                                        .frame(false),
                                );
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
            self.show(ctx);
        }

        self.poll_global_input(ctx);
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
            visibility_fix(false, false, own(true, 1.0)),
            Fix::MakeInvisible
        );
        // Second pass: already transparent, so it can be ordered out unseen.
        assert_eq!(visibility_fix(false, true, own(true, 0.0)), Fix::OrderOut);
    }

    #[test]
    fn a_hidden_window_is_left_alone() {
        // Hidden and opaque: the normal state of a menu-bar app.
        assert_eq!(visibility_fix(false, false, own(false, 1.0)), Fix::None);
        // No window yet, or not on the main thread.
        assert_eq!(visibility_fix(false, false, None), Fix::None);
    }

    /// A correction that stopped between its two steps leaves the window
    /// transparent. If that is not undone, the next show makes it visible with
    /// alpha 0 — a panel that is there and cannot be seen or clicked.
    #[test]
    fn an_interrupted_correction_is_undone() {
        assert_eq!(
            visibility_fix(false, true, own(false, 0.0)),
            Fix::RestoreAlpha
        );
    }

    /// While the panel is up, the window server saying "visible" is the correct
    /// answer, not a leak: the decision must not touch it, or a reconcile pass
    /// would hide the window the user is typing into.
    #[test]
    fn a_shown_panel_is_never_touched() {
        assert_eq!(visibility_fix(true, false, own(true, 1.0)), Fix::None);
        assert_eq!(visibility_fix(true, true, own(true, 0.0)), Fix::None);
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
