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
        // app a chosen entry should be pasted into.
        let me = std::process::id() as i32;
        if let Some(front) = macos::frontmost_app() {
            if front.pid != me {
                self.previous = Some(front);
            }
        }
        self.filter.clear();
        self.selected = 0;
        self.scroll_to = Some(0);
        self.focus_filter = true;
        self.ax_trusted = macos::ax_trusted();
        self.shown = true;

        if self.config.show_at_cursor {
            if let (Some((mx, my)), Some((sw, sh))) =
                (macos::mouse_position(), macos::screen_size())
            {
                let w = self.config.window_width as f64;
                let h = self.config.window_height as f64;
                // Put the pointer a little inside the window, then keep the
                // window fully on the screen.
                let x = (mx - 60.0).clamp(0.0, (sw - w).max(0.0));
                let y = (my - 28.0).clamp(0.0, (sh - h).max(0.0));
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    x as f32, y as f32,
                )));
            }
        }

        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        macos::activate_self();
        ctx.request_repaint();
    }

    fn hide(&mut self, ctx: &egui::Context) {
        self.shown = false;
        self.flush();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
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
            return;
        }
        if !self.ax_trusted {
            self.notice_shown = Some((
                "Copied, but auto-paste needs Accessibility permission".to_string(),
                Instant::now(),
            ));
            return;
        }
        match self.previous.clone() {
            Some(target) => {
                // On its own thread: it sleeps to let the activation settle,
                // and this thread has to keep running.
                std::thread::spawn(move || macos::paste_into(&target));
            }
            None => crate::logln!("ui: no previous application recorded, not auto-pasting"),
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.flush();
        self.allow_close = true;
        self.shown = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        use egui::{Key, Modifiers};
        let (down, up, enter, escape, delete, pin, quit) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
                i.consume_key(Modifiers::COMMAND, Key::Backspace)
                    || i.consume_key(Modifiers::COMMAND, Key::Delete),
                i.consume_key(Modifiers::COMMAND, Key::P),
                i.consume_key(Modifiers::COMMAND, Key::Q),
            )
        });

        let count = self.rows().len();
        if down && count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
            self.scroll_to = Some(self.selected);
        }
        if up {
            self.selected = self.selected.saturating_sub(1);
            self.scroll_to = Some(self.selected);
        }
        if enter {
            if let Some(index) = self.rows().get(self.selected).map(|r| r.index) {
                self.choose(ctx, index);
            }
        }
        if escape {
            self.hide(ctx);
        }
        if delete {
            if let Some(row) = self.rows().get(self.selected).cloned() {
                if let Ok(mut core) = self.core.lock() {
                    core.remove(row.index);
                }
                self.selected = self.selected.min(self.rows().len().saturating_sub(1));
            }
        }
        if pin {
            if let Some(row) = self.rows().get(self.selected).cloned() {
                if let Ok(mut core) = self.core.lock() {
                    core.set_pin(row.index, !row.pinned);
                }
            }
        }
        if quit {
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
                self.show(ctx);
            }
        }
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.id() == self.hotkey_id && event.state() == HotKeyState::Pressed {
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
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("filter clipboard history")
                        .desired_width(f32::INFINITY),
                );
                if self.focus_filter {
                    response.request_focus();
                    self.focus_filter = false;
                }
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
                        if ui.small_button("Open settings").clicked() {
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

        if ctx.input(|i| i.viewport().close_requested()) {
            if self.allow_close {
                self.flush();
            } else {
                // The red button and Cmd+W mean "hide", not "quit".
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.hide(ctx);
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
