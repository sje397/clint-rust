//! Whether clint starts at login.
//!
//! clint is installed as a per-user LaunchAgent with KeepAlive, so the obvious
//! way to "stop starting at login" — unloading the job — would kill the running
//! instance and take the clipboard with it. launchd keeps a separate, persistent
//! per-user disable flag that suppresses a job at its next load and leaves a
//! loaded instance alone, and that is what this module reads and writes.

use std::path::PathBuf;
use std::process::Command;

/// The label the installed plist carries. Both halves of this module are keyed
/// on it: the plist's file name, and the name launchd records a disable
/// against.
pub const LABEL: &str = "com.lex.clint";

const LAUNCHCTL: &str = "/bin/launchctl";

fn domain() -> String {
    // launchd's per-user domain is keyed on the uid of the session it belongs
    // to, which for this process is its own.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn target() -> String {
    format!("{}/{}", domain(), LABEL)
}

pub fn plist_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| {
        home.join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    })
}

/// Whether the login item is installed at all. Without the plist there is
/// nothing to disable, so the setting cannot be offered.
pub fn is_installed() -> bool {
    plist_path().map(|path| path.exists()).unwrap_or(false)
}

/// Read the output of `launchctl print-disabled`.
///
/// The listing carries only overrides, so a label it does not mention is
/// enabled — but only once the text is known to be that listing at all. `None`
/// means "this is not a disabled-services listing", which is a different answer
/// from "not disabled": parsing the wrong text would report every job as
/// enabled, and a check that cannot fail is not a check.
pub fn parse_disabled(listing: &str, label: &str) -> Option<bool> {
    if !listing.contains("disabled services") {
        return None;
    }
    for line in listing.lines() {
        let line = line.trim().trim_end_matches(',');
        let Some((name, state)) = line.split_once("=>") else {
            continue;
        };
        // Exact match on the label: a prefix test would let an unrelated job
        // whose name starts with ours answer for it.
        if name.trim().trim_matches('"') != label {
            continue;
        }
        return Some(state.trim().eq_ignore_ascii_case("disabled"));
    }
    Some(false)
}

pub fn is_enabled() -> Option<bool> {
    let output = Command::new(LAUNCHCTL)
        .args(["print-disabled", &domain()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_disabled(&String::from_utf8_lossy(&output.stdout), LABEL).map(|disabled| !disabled)
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let verb = if enabled { "enable" } else { "disable" };
    let output = Command::new(LAUNCHCTL)
        .args([verb, &target()])
        .output()
        .map_err(|e| format!("could not run launchctl {verb}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if why.is_empty() {
        format!("launchctl {verb} failed ({})", output.status)
    } else {
        why
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `launchctl print-disabled gui/501` actually prints.
    const LISTING: &str = "\
disabled services = {
\t\"com.apple.SafariHistoryServiceAgent\" => disabled
\t\"com.lex.clint\" => disabled
\t\"com.apple.other\" => enabled
}
";

    #[test]
    fn a_label_marked_disabled_is_read_as_disabled() {
        assert_eq!(parse_disabled(LISTING, LABEL), Some(true));
    }

    #[test]
    fn a_label_absent_from_the_listing_is_enabled() {
        // launchd records overrides only, so silence means the job loads as
        // its plist asks.
        assert_eq!(parse_disabled(LISTING, "com.lex.other"), Some(false));
    }

    #[test]
    fn a_label_marked_enabled_is_read_as_enabled() {
        assert_eq!(parse_disabled(LISTING, "com.apple.other"), Some(false));
    }

    /// The listing is not the only thing launchctl can print. Treating the
    /// wrong output as an empty listing would report every job as enabled.
    #[test]
    fn text_that_is_not_a_disabled_listing_is_not_read_as_enabled() {
        assert_eq!(parse_disabled("Could not find domain", LABEL), None);
        assert_eq!(parse_disabled("", LABEL), None);
    }

    /// An unrelated job whose name merely starts with ours must not answer for
    /// it: the two would then disagree about a setting neither controls.
    #[test]
    fn a_name_that_starts_with_ours_is_not_ours() {
        let listing = "disabled services = {\n\t\"com.lex.clint2\" => disabled\n}\n";
        assert_eq!(parse_disabled(listing, LABEL), Some(false));
    }

    #[test]
    fn the_label_matches_the_installed_plist_name() {
        let path = plist_path().expect("home directory");
        assert!(path.ends_with(format!("{LABEL}.plist")));
        assert!(target().ends_with(&format!("/{LABEL}")));
    }
}
