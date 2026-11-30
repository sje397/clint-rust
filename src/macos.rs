//! Everything that touches macOS specifically: the menu-bar activation
//! policy, which app was in front, where the pointer is, and synthesising
//! Cmd+V.
//!
//! All of it is isolated here so the clipboard/history/sync logic stays
//! portable if this ever needs a Windows or Linux build.

use std::time::Duration;

use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy, NSEvent,
    NSPasteboard, NSRunningApplication, NSScreen, NSWorkspace,
};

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

/// Pointer position in points, top-left origin, matching the coordinate space
/// egui uses for window positions.
pub fn mouse_position() -> Option<(f64, f64)> {
    let location = NSEvent::mouseLocation();
    let (_, height) = screen_size()?;
    Some((location.x, height - location.y))
}

/// The main screen's size in points. Needs the main thread, because AppKit
/// says so.
pub fn screen_size() -> Option<(f64, f64)> {
    let mtm = MainThreadMarker::new()?;
    let screen = NSScreen::mainScreen(mtm)?;
    let frame = screen.frame();
    Some((frame.size.width, frame.size.height))
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

/// Whether this process may post synthetic events. Without it, Cmd+V is
/// silently discarded by the system — the single most likely reason
/// auto-paste would appear to do nothing and look like a bug in this app.
pub fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn open_accessibility_settings() {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

/// Give focus back to the app the user came from, then paste.
///
/// Call this on a thread of its own: it sleeps to let the activation land,
/// because a key event that arrives too early goes to us or to nothing.
pub fn paste_into(target: &FrontApp) {
    if !ax_trusted() {
        crate::logln!("paste: not permitted (Accessibility), skipped");
        return;
    }
    if !activate_app(target.pid) {
        return;
    }
    std::thread::sleep(Duration::from_millis(450));
    if send_cmd_v() {
        crate::logln!("paste: sent Cmd+V to '{}'", target.name);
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
