//! Everything that touches macOS specifically: the menu-bar activation
//! policy, which app was in front, where the pointer is, and synthesising
//! Cmd+V.
//!
//! All of it is isolated here so the clipboard/history/sync logic stays
//! portable if this ever needs a Windows or Linux build.

use std::time::{Duration, Instant};

use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy, NSEvent,
    NSFloatingWindowLevel, NSNormalWindowLevel, NSPasteboard, NSRunningApplication, NSScreen,
    NSWindow, NSWorkspace,
};

/// The panel's window title, and the only handle on it from outside eframe.
pub const WINDOW_TITLE: &str = "Clint";

/// Virtual key code for 'V'. macOS key codes describe physical key positions,
/// not characters, so this is correct for the QWERTY family regardless of the
/// modifier state.
const KEY_V: u16 = 9;

/// The pasteboard's change counter: it moves every time any process writes to
/// the clipboard. Reading it costs one message to the pasteboard server and
/// no allocation, which is what makes it the right thing to poll — a full
/// text read measured 27x more expensive on this machine.
pub fn pasteboard_change_count() -> Option<u64> {
    let pasteboard = NSPasteboard::generalPasteboard();
    Some(pasteboard.changeCount() as u64)
}

/// An application that had focus before we took it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontApp {
    pub pid: i32,
    pub name: String,
}

/// Which app is in front right now. Called *before* showing our window, so
/// the answer is the app the user was working in.
pub fn frontmost_app() -> Option<FrontApp> {
    let workspace = NSWorkspace::sharedWorkspace();
    let app = workspace.frontmostApplication()?;
    let pid = app.processIdentifier();
    let name = app
        .localizedName()
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("pid {pid}"));
    Some(FrontApp { pid, name })
}

/// Just the frontmost process id: cheap enough to poll, which is what makes
/// it the signal that an activation request actually landed.
pub fn frontmost_pid() -> Option<i32> {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier())
}

/// Bring `pid` back to the front.
pub fn activate_app(pid: i32) -> bool {
    match NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        Some(app) => {
            // `activateIgnoringOtherApps` stopped doing anything in macOS 14,
            // so empty options is the whole of the modern behaviour: ask, and
            // accept that the system may decline.
            app.activateWithOptions(NSApplicationActivationOptions::empty())
        }
        None => {
            crate::logln!("paste: pid {pid} is no longer running");
            false
        }
    }
}

/// Ask our own application to become active. An accessory app is not
/// activated automatically when its window appears, so without this the
/// window can show up unable to take keystrokes.
pub fn activate_self() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.activate();
}

/// Bring up AppKit and make this a menu-bar-only application.
///
/// Called before the pasteboard and the menu-bar item are touched, so both
/// are created by a process that already knows it is a GUI app. The pasteboard
/// itself additionally requires an Aqua session — a process in the system
/// launchd domain has no pasteboard however early this runs, so a clipboard
/// error at startup usually means "wrong session", not "broken clipboard".
pub fn init_app() -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    true
}

/// Read back the policy actually in force, so startup can log whether the
/// menu-bar (accessory) setting took effect rather than assuming it did.
pub fn activation_policy() -> &'static str {
    let Some(mtm) = MainThreadMarker::new() else {
        return "unknown (not main thread)";
    };
    let app = NSApplication::sharedApplication(mtm);
    let policy = app.activationPolicy();
    if policy == NSApplicationActivationPolicy::Regular {
        "regular"
    } else if policy == NSApplicationActivationPolicy::Accessory {
        "accessory"
    } else if policy == NSApplicationActivationPolicy::Prohibited {
        "prohibited"
    } else {
        "other"
    }
}

/// A window this process owns, as macOS currently sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OwnWindow {
    pub visible: bool,
    pub alpha: f64,
    /// AppKit coordinates: origin bottom-left, y upwards. Reported only so a
    /// log line can say where the window server actually put the panel, which
    /// is the one fact a position bug cannot be diagnosed without.
    pub origin: (f64, f64),
    pub size: (f64, f64),
}

/// Our panel window, if AppKit is holding one.
///
/// Found by title because that is the only handle this process has on it:
/// eframe does not hand the window out, and `NSApp.windows` also carries the
/// menu-bar item's private window, which must not be touched.
fn own_window() -> Option<Retained<NSWindow>> {
    let mtm = MainThreadMarker::new()?;
    let app = NSApplication::sharedApplication(mtm);
    app.windows()
        .iter()
        .find(|window| window.title().to_string() == WINDOW_TITLE)
}

/// Drop the panel out of the always-on-top band, or put it back.
///
/// The permission dialog is a normal-level window owned by another process
/// (tccd), so an always-on-top panel draws OVER it. Measured 2026-12-01: the
/// prompt appeared behind clint's own settings window and read as nothing
/// happening.
///
/// Set directly rather than through `ViewportCommand::WindowLevel`, because
/// eframe applies viewport commands at the end of the frame, which is after the
/// dialog is already on screen — the one moment this has to win.
pub fn set_panel_floating(on: bool) {
    let Some(window) = own_window() else { return };
    window.setLevel(if on {
        NSFloatingWindowLevel
    } else {
        NSNormalWindowLevel
    });
}

/// What the window server thinks of the panel. `None` outside the main thread,
/// or before the window exists.
/// What the window server thinks of the panel. `None` outside the main thread,
/// or before the window exists.
///
/// This exists because the app's own belief is not the same thing. eframe calls
/// `set_visible(true)` on the first painted frame regardless of the
/// `with_visible(false)` it was given ("we keep hidden until we've painted
/// something"), so the panel can be on screen while this process believes it is
/// hidden — and everything that answers the keyboard is gated on that belief.
pub fn own_window_state() -> Option<OwnWindow> {
    let window = own_window()?;
    let frame = window.frame();
    Some(OwnWindow {
        visible: window.isVisible(),
        alpha: window.alphaValue(),
        origin: (frame.origin.x, frame.origin.y),
        size: (frame.size.width, frame.size.height),
    })
}

/// Make the panel invisible without ordering it out, so that a window the
/// window server is about to show cannot flash.
pub fn own_window_set_alpha(alpha: f64) -> bool {
    match own_window() {
        Some(window) => {
            window.setAlphaValue(alpha);
            true
        }
        None => false,
    }
}

pub fn own_window_order_out() -> bool {
    match own_window() {
        Some(window) => {
            window.orderOut(None::<&AnyObject>);
            true
        }
        None => false,
    }
}

/// Where to put a window of `w` by `h` points so that it sits in the middle of
/// the screen the pointer is on, expressed in the top-left-origin space egui
/// positions windows in. Needs the main thread, because AppKit says so.
///
/// The pointer picks the screen, not macOS's idea of the main one: this window
/// is opened at whatever the user was just doing, and on a multi-display setup
/// they are usually not looking at the screen holding the menu bar.
///
/// `visibleFrame` is used rather than `frame` so the menu bar and the Dock fall
/// outside the box being centred in. Centring in `frame` puts the window most
/// of a menu bar too high, which reads as "not centred" and is the kind of
/// measurement nobody takes twice.
pub fn centered_position(w: f64, h: f64) -> Option<(f64, f64)> {
    let mtm = MainThreadMarker::new()?;
    let main_height = NSScreen::mainScreen(mtm)?.frame().size.height;
    let pointer = NSEvent::mouseLocation();

    let mut visible = NSScreen::mainScreen(mtm)?.visibleFrame();
    for screen in NSScreen::screens(mtm).iter() {
        let frame = screen.frame();
        let inside = pointer.x >= frame.origin.x
            && pointer.x < frame.origin.x + frame.size.width
            && pointer.y >= frame.origin.y
            && pointer.y < frame.origin.y + frame.size.height;
        if inside {
            visible = screen.visibleFrame();
            break;
        }
    }

    Some(centre_in(
        (
            visible.origin.x,
            visible.origin.y,
            visible.size.width,
            visible.size.height,
        ),
        main_height,
        w,
        h,
    ))
}

/// The arithmetic of centring, kept away from AppKit so it can be tested.
///
/// `visible` is a visible frame in AppKit's coordinates — y upwards from the
/// bottom of the main screen, which is also what makes the main screen's own
/// frame start at (0, 0) while a display above it has a negative y. The result
/// is in egui's coordinates, y downwards from the top of the main screen. The
/// two frames differ in sign and in origin, so this is the one place a
/// conversion can go wrong unnoticed: on a single screen a flipped sign still
/// lands inside the display, and only a second display shows it.
pub fn centre_in(visible: (f64, f64, f64, f64), main_height: f64, w: f64, h: f64) -> (f64, f64) {
    let (vx, vy, vw, vh) = visible;
    let x = vx + (vw - w) / 2.0;
    let y = main_height - (vy + vh) + (vh - h) / 2.0;
    (x, y)
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    /// `AXIsProcessTrustedWithOptions`, taking a CFDictionary of options. The
    /// dictionary is untyped here because the only value is a CFBoolean, and
    /// the parameter is a CFDictionaryRef either way.
    fn AXIsProcessTrustedWithOptions(options: *const std::ffi::c_void) -> bool;
}

/// Whether this process may post synthetic events. Without it, Cmd+V is
/// silently discarded by the system — the single most likely reason
/// auto-paste would appear to do nothing and look like a bug in this app.
pub fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Ask whether this process is trusted, and ask macOS to enrol it if not.
///
/// `ax_trusted` only answers the question. It does not put the app into the
/// Accessibility list, and an app that is not in the list is one the user
/// cannot grant: Settings shows a list of *other* apps, with a "+" beside it
/// and no hint of what belongs there. So "grant clint Accessibility" is
/// unactionable advice until something calls this variant, which raises the
/// system dialog and lands the app in the list, switched off.
///
/// Only ever called from an explicit user action — a panel someone just asked
/// to paste from, or a button they pressed. Calling it at launch would put a
/// system dialog in front of them for an app they have not used yet.
pub fn ax_trusted_prompt() -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::CFString;

    let key = CFString::from_static_string("AXTrustedCheckOptionPrompt");
    let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
    let trusted = unsafe { AXIsProcessTrustedWithOptions(options.as_CFTypeRef().cast()) };
    crate::logln!(
        "accessibility: prompt shown, currently {}",
        if trusted { "granted" } else { "not granted" }
    );
    trusted
}

pub fn open_accessibility_settings() {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

/// How long to wait for another application to come to the front.
///
/// Activation is a message to another process, not a synchronous call, so the
/// only honest signal that it worked is the frontmost app changing. A fixed
/// sleep is the alternative and it is wrong in both directions: too short and
/// the keystroke is delivered while we are still the front app (so it lands in
/// a hidden window of ours and vanishes), too long and every paste feels
/// sticky. Measured on this machine, activation usually lands in 40-120 ms.
pub const ACTIVATION_TIMEOUT: Duration = Duration::from_millis(1500);

/// Gap between the target becoming frontmost and the keystroke going out.
/// Application activation completes before that app's key window is ready to
/// accept keys, and a Cmd+V delivered into that gap is dropped.
const KEY_SETTLE: Duration = Duration::from_millis(60);

/// How often `activate_and_wait` re-reads the frontmost app.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Poll `probe` until it returns true or `timeout` elapses, returning how long
/// the wait took. `None` means the condition never held, which is a fact the
/// caller has to handle rather than a reason to wait longer.
///
/// The probe runs at least once, so a zero timeout still reports a condition
/// that is already true — that is what lets `activate_and_wait` skip the whole
/// poll when the target never lost focus.
pub fn wait_until(
    timeout: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> bool,
) -> Option<Duration> {
    let start = Instant::now();
    loop {
        if probe() {
            return Some(start.elapsed());
        }
        if start.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(interval);
    }
}

/// Bring `pid` to the front and wait until it really is, returning the wait.
///
/// `None` covers both "the app is gone" and "activation was declined" — macOS
/// may silently ignore a request to activate another app, and when it does,
/// posting Cmd+V anyway sends it nowhere useful.
pub fn activate_and_wait(pid: i32, timeout: Duration) -> Option<Duration> {
    if frontmost_pid() == Some(pid) {
        return Some(Duration::ZERO);
    }
    if !activate_app(pid) {
        return None;
    }
    wait_until(timeout, POLL_INTERVAL, || frontmost_pid() == Some(pid))
}

/// Hand focus back without pasting anything: used when the window is
/// dismissed, and when auto-paste is off or not permitted. Without it the
/// window closes and the user is left in a menubar app with no window, typing
/// into nothing.
pub fn give_focus_back(target: &FrontApp) {
    match activate_and_wait(target.pid, ACTIVATION_TIMEOUT) {
        Some(waited) => crate::logln!(
            "focus: returned to '{}' after {} ms",
            target.name,
            waited.as_millis()
        ),
        None => crate::logln!(
            "focus: '{}' did not come back to the front within {} ms",
            target.name,
            ACTIVATION_TIMEOUT.as_millis()
        ),
    }
}

/// Give focus back to the app the user came from, then paste.
///
/// Call this on a thread of its own: it waits for the activation to land, and
/// this path has to be able to block without freezing the window.
pub fn paste_into(target: &FrontApp) {
    if !ax_trusted() {
        crate::logln!("paste: not permitted (Accessibility), skipped");
        return;
    }
    let Some(waited) = activate_and_wait(target.pid, ACTIVATION_TIMEOUT) else {
        // Deliberately not sending the keystroke. If the activation did not
        // land, Cmd+V would go to whichever app *is* in front — pasting the
        // entry into the wrong program is worse than not pasting it.
        crate::logln!(
            "paste: '{}' did not come to the front within {} ms; Cmd+V NOT sent \
             (the entry is on the clipboard)",
            target.name,
            ACTIVATION_TIMEOUT.as_millis()
        );
        return;
    };
    std::thread::sleep(KEY_SETTLE);
    if send_cmd_v() {
        crate::logln!(
            "paste: sent Cmd+V to '{}' after {} ms",
            target.name,
            waited.as_millis()
        );
    } else {
        crate::logln!("paste: could not create the key event");
    }
}

/// Post Cmd+V to the frontmost application.
pub fn send_cmd_v() -> bool {
    let Ok(source_down) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let Ok(source_up) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let Ok(down) = CGEvent::new_keyboard_event(source_down, KEY_V, true) else {
        return false;
    };
    down.set_flags(CGEventFlags::CGEventFlagCommand);
    down.post(CGEventTapLocation::HID);
    // The modifier flag has to be set on both halves or the target sees a
    // bare 'v', and some apps drop a down/up pair with no gap at all.
    std::thread::sleep(Duration::from_millis(8));
    let Ok(up) = CGEvent::new_keyboard_event(source_up, KEY_V, false) else {
        return false;
    };
    up.set_flags(CGEventFlags::CGEventFlagCommand);
    up.post(CGEventTapLocation::HID);
    true
}

/// A hotkey failure in terms a user can act on.
pub fn hotkey_error(spec: &str) -> String {
    format!(
        "could not register hotkey '{spec}'; another app may already own it. \
         Change `hotkey` in config.json."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The case that matters for pasting: the condition is not true yet, and
    /// the loop must keep asking rather than give up or answer from one read.
    #[test]
    fn wait_until_keeps_polling_until_true() {
        let mut probes = 0;
        let waited = wait_until(Duration::from_millis(500), Duration::from_millis(5), || {
            probes += 1;
            probes >= 4
        });
        assert_eq!(probes, 4, "each false probe must be answered by another");
        assert!(
            waited.is_some(),
            "a condition that becomes true is a success"
        );
        assert!(
            waited.unwrap() >= Duration::from_millis(10),
            "three missed probes cost two intervals of real time, so the \
             reported wait cannot be zero: {waited:?}"
        );
    }

    /// A condition that never holds has to be reported, not waited on forever,
    /// because the caller uses that answer to decide whether to send Cmd+V.
    #[test]
    fn wait_until_gives_up_and_says_so() {
        let timeout = Duration::from_millis(60);
        let start = Instant::now();
        let waited = wait_until(timeout, Duration::from_millis(5), || false);
        assert!(waited.is_none(), "a timeout is None, not a slow success");
        let elapsed = start.elapsed();
        assert!(elapsed >= timeout, "it must actually wait: {elapsed:?}");
        assert!(
            elapsed < timeout + Duration::from_millis(500),
            "and stop near the deadline rather than drifting: {elapsed:?}"
        );
    }

    /// The escape hatch `activate_and_wait` relies on: a probe that is already
    /// true must be checked, even with no patience at all.
    #[test]
    fn wait_until_probes_once_even_with_no_timeout() {
        let mut probes = 0;
        let waited = wait_until(Duration::ZERO, Duration::from_millis(5), || {
            probes += 1;
            true
        });
        assert_eq!(probes, 1);
        assert!(waited.is_some(), "an already-true condition costs no wait");
    }

    /// A zero timeout must not be read as "true", because that would report a
    /// landed activation for an app that never came to the front.
    #[test]
    fn wait_until_does_not_invent_success_with_no_timeout() {
        let waited = wait_until(Duration::ZERO, Duration::from_millis(5), || false);
        assert!(waited.is_none());
    }

    /// Main display, menu bar on top, Dock at the bottom: the window must sit
    /// centred in the space that is left, not centred in the whole frame. The
    /// numbers are the ones a 1512x982 panel reports with a 32pt menu bar.
    #[test]
    fn centring_respects_the_menu_bar_and_the_dock() {
        // AppKit: visible frame (0, 60, 1512, 890) with a 92pt Dock below and
        // a 32pt menu bar above, on a 982pt tall main screen.
        let (x, y) = centre_in((0.0, 60.0, 1512.0, 890.0), 982.0, 460.0, 520.0);
        assert_eq!(x, 526.0);
        // egui: the visible area starts 32pt below the top and ends 60pt
        // (the Dock) above the bottom, so equal gaps of 185pt on each side.
        assert_eq!(y, 32.0 + 185.0);
        // Stated as the property rather than only as the constant: the gaps
        // above and below the window are equal, and both are inside the
        // visible area.
        let gap_above = y - 32.0;
        let gap_below = (982.0 - 60.0) - (y + 520.0);
        assert_eq!(gap_above, gap_below);
    }

    /// A second display to the RIGHT of the main one. AppKit keeps the main
    /// screen at the origin, so this one starts at x = 1512 and is taller than
    /// the main screen — which is the case that catches a conversion that
    /// assumed both screens are the same height.
    #[test]
    fn centring_a_taller_display_to_the_right() {
        let (x, y) = centre_in((1512.0, 0.0, 1920.0, 1080.0), 982.0, 460.0, 520.0);
        assert_eq!(x, 1512.0 + 730.0);
        // Top of the window in AppKit's coordinates must be 280pt below the
        // top of that display: 1080 - 280 - 520 = 280 left underneath.
        let appkit_top = 982.0 - y;
        assert_eq!(appkit_top, 800.0);
        assert_eq!(1080.0 - appkit_top, appkit_top - 520.0);
    }

    /// A display ABOVE the main one. This is the discriminating case: its
    /// AppKit y is positive and larger than the main screen's height, so the
    /// egui y comes out negative, and an implementation that clamps to zero —
    /// or that subtracts the wrong way round — puts the window on the wrong
    /// screen entirely. On a single display, the same bug is invisible.
    #[test]
    fn centring_a_display_above_the_main_one_gives_a_negative_y() {
        let (x, y) = centre_in((0.0, 982.0, 1920.0, 1080.0), 982.0, 460.0, 520.0);
        assert_eq!(x, 730.0);
        assert_eq!(y, -800.0);
        // The window is wholly above the main screen and equally spaced
        // within the display it belongs to.
        assert!(y + 520.0 < 0.0);
        assert_eq!((-1080.0) - y, (y + 520.0) - 0.0);
    }

    /// A window wider than the screen still comes back centred rather than
    /// being pushed off one edge, and never with a fractional pixel position
    /// that the window server would round differently on each show.
    #[test]
    fn a_window_larger_than_the_screen_is_still_centred() {
        let (x, y) = centre_in((0.0, 0.0, 460.0, 520.0), 520.0, 600.0, 700.0);
        assert_eq!(x, -70.0);
        assert_eq!(y, -90.0);
    }
}
