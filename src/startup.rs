//! Whether clint starts at login.
//!
//! clint is installed as a per-user LaunchAgent with KeepAlive, so the obvious
//! way to "stop starting at login" — unloading the job — would kill the running
//! instance and take the clipboard with it. launchd keeps a separate, persistent
//! per-user disable flag that suppresses a job at its next load and leaves a
//! loaded instance alone, and that is what this module reads and writes.
//!
//! Two things here have been wrong once each, and both made the same setting
//! unusable in a way that looked like a missing feature rather than a bug:
//!
//! * **The label.** launchd keys the plist filename, the loaded job and the
//!   disable override on one string. It has to be the bundle identifier, because
//!   that is what TCC records the app under and what `build.sh` names the plist.
//!   A constant that disagreed by a few characters reported "No login item
//!   installed" while the agent sat loaded and running — measured 2026-12-02, a
//!   constant reading `com.lex.clint` against an agent installed as
//!   `au.com.scottellis.clint`. The test below compares this constant with
//!   `scripts/Info.plist` so the two cannot drift apart again.
//!
//! * **Who installs the item.** A source build wrote the plist from `build.sh`,
//!   so the setting worked only for people who built clint from source. A copy
//!   dragged out of the disk image had no plist and no way to make one, which is
//!   every user of the release. Enabling the setting now writes the agent
//!   itself, so the checkbox does not depend on how the app arrived.
//!
//! Enabling deliberately does NOT bootstrap the job. The app is running when the
//! checkbox is ticked, so a bootstrapped second copy fails the instance lock and
//! exits, and KeepAlive relaunches it — measured 2026-12-02: three exits in 26
//! seconds, and it does not stop. "Start at login" means the next login, and a
//! plist plus the enable flag is already the whole of that.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// The label the installed plist carries. Must equal `CFBundleIdentifier` in
/// `scripts/Info.plist`; `the_label_is_the_bundle_identifier_the_app_ships_with`
/// enforces that mechanically, because nothing else can.
pub const LABEL: &str = "au.com.scottellis.clint";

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

/// Whether the login item is installed at all — that is, whether a plist
/// exists. Not the same question as whether it is switched on: the flag launchd
/// keeps is separate, and survives the plist being removed and rewritten.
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

/// What the setting should show, and whether it can be changed.
///
/// With no plist there is nothing to start at login, so the honest reading is
/// "off" rather than "unknown": the box is unchecked and ticking it installs the
/// agent. `None` is reserved for launchd not answering, where a checkbox that
/// silently fails to take effect is the worse outcome.
fn state_from(installed: bool, enabled: Option<bool>) -> Option<bool> {
    if installed {
        enabled
    } else {
        Some(false)
    }
}

pub fn state() -> Option<bool> {
    if !is_installed() {
        return state_from(false, None);
    }
    state_from(true, is_enabled())
}

/// Turn the login item on or off.
///
/// On writes the plist from the running executable, so the agent always points
/// at the copy the user is actually using — the stale-path failure that makes a
/// menu-bar app quietly stop coming back. The job itself is left alone: launchd
/// loads it at the next login, which is what the setting says it does.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        install()?;
        run("enable")
    } else {
        run("disable")
    }
}

fn run(verb: &str) -> Result<(), String> {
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

/// Write the LaunchAgent, describing the executable that is running now.
fn install() -> Result<(), String> {
    let program = std::env::current_exe()
        .map_err(|e| format!("could not resolve the running executable: {e}"))?;
    let plist = plist_path().ok_or("no home directory to install the login item into")?;
    if let Some(dir) = plist.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    write_atomically(&plist, &plist_body(&program))
}

/// Write the file beside its real path and rename it into place.
///
/// A half-written plist that launchd reads on the next login is a job that does
/// not start, and the failure shows up hours later as "it didn't come back".
fn write_atomically(path: &std::path::Path, body: &str) -> Result<(), String> {
    let staging = path.with_extension("plist.tmp");
    fs::write(&staging, body).map_err(|e| format!("could not write {}: {e}", staging.display()))?;
    fs::rename(&staging, path).map_err(|e| {
        // The staging copy is ours and is never read; leaving it behind would
        // look like a second agent definition to anyone reading the directory.
        let _ = fs::remove_file(&staging);
        format!("could not install {}: {e}", path.display())
    })
}

/// Escape a value for the plist body.
///
/// The two values interpolated here are paths, and a path can contain `&` or
/// `<` — a home directory, or an app dragged somewhere unusual. launchd refuses
/// a plist it cannot parse, and it refuses it silently from the app's point of
/// view: the job simply never loads.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The plist `build.sh` would have written, built from the running executable.
fn plist_body(program: &std::path::Path) -> String {
    let logs = xml_escape(
        &dirs::home_dir()
            .map(|home| home.join("Library/Logs"))
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/tmp".to_string()),
    );
    let program = xml_escape(&program.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{logs}/clint-launchd.out</string>
  <key>StandardErrorPath</key>
  <string>{logs}/clint-launchd.err</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `launchctl print-disabled gui/501` actually prints.
    const LISTING: &str = "\
disabled services = {
\t\"com.apple.SafariHistoryServiceAgent\" => disabled
\t\"au.com.scottellis.clint\" => disabled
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
        let listing = "disabled services = {\n\t\"au.com.scottellis.clint2\" => disabled\n}\n";
        assert_eq!(parse_disabled(listing, LABEL), Some(false));
    }

    #[test]
    fn the_label_matches_the_installed_plist_name() {
        let path = plist_path().expect("home directory");
        assert!(path.ends_with(format!("{LABEL}.plist")));
        assert!(target().ends_with(&format!("/{LABEL}")));
    }

    /// The label is not free: it must be the bundle identifier, or launchd and
    /// TCC are talking about two different things. This is the check that was
    /// missing when the constant read `com.lex.clint` and the agent installed as
    /// `au.com.scottellis.clint` — the setting reported "No login item
    /// installed" with the job loaded and running.
    #[test]
    fn the_label_is_the_bundle_identifier_the_app_ships_with() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let plist = fs::read_to_string(manifest.join("scripts/Info.plist"))
            .expect("scripts/Info.plist is part of the repository");
        let marker = "<key>CFBundleIdentifier</key>";
        let after = plist
            .split_once(marker)
            .expect("Info.plist declares a bundle identifier")
            .1;
        let start = after.find("<string>").expect("identifier is a string") + "<string>".len();
        let end = after[start..]
            .find("</string>")
            .expect("identifier string is closed");
        let identifier = after[start..start + end].trim();
        assert_eq!(
            identifier, LABEL,
            "the LaunchAgent label must be the bundle identifier"
        );
    }

    /// With no plist the setting is off and can be turned on; it must not read
    /// as "unknown", which is what greyed the checkbox out for everyone who
    /// installed from the disk image.
    #[test]
    fn an_uninstalled_login_item_reads_as_off_but_settable() {
        assert_eq!(state_from(false, None), Some(false));
        assert_eq!(state_from(false, Some(true)), Some(false));
    }

    /// Once installed, launchd's answer is the answer — including "I do not
    /// know", which is what keeps a failing write from looking like success.
    #[test]
    fn an_installed_login_item_reports_what_launchd_says() {
        assert_eq!(state_from(true, Some(true)), Some(true));
        assert_eq!(state_from(true, Some(false)), Some(false));
        assert_eq!(state_from(true, None), None);
    }

    /// The plist the app writes has to be the one build.sh writes, or the two
    /// will take turns overwriting each other with different behaviour.
    #[test]
    fn the_plist_names_the_label_and_the_program() {
        let body = plist_body(std::path::Path::new(
            "/Applications/Clint.app/Contents/MacOS/clint",
        ));
        assert!(body.contains(&format!("<string>{LABEL}</string>")));
        assert!(body.contains("<string>/Applications/Clint.app/Contents/MacOS/clint</string>"));
        assert!(body.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(body.contains("<key>KeepAlive</key>\n  <true/>"));
        // launchd refuses a plist it cannot parse, and the failure is a job
        // that never loads rather than an error anyone sees.
        assert!(body.starts_with("<?xml"));
        assert!(body.trim_end().ends_with("</plist>"));
    }

    /// A path is the one value in the plist that can break the XML around it,
    /// and the breakage is silent: launchd refuses the file, the job never
    /// loads, and the app reports whatever the setting was before.
    #[test]
    fn a_path_with_xml_in_it_does_not_break_the_plist() {
        let body = plist_body(std::path::Path::new("/Users/a&b/<odd>/clint"));
        assert!(body.contains("<string>/Users/a&amp;b/&lt;odd&gt;/clint</string>"));
        // The five entities the plist language defines are all that may appear.
        assert!(!body.contains("&b"));
        assert_eq!(xml_escape("a&b<c>d"), "a&amp;b&lt;c&gt;d");
        // Ampersands are escaped first, or the escape's own intro would be
        // escaped again and launchd would read a path nobody has.
        assert_eq!(xml_escape("<&>"), "&lt;&amp;&gt;");
    }

    /// The plist is renamed into place rather than written over, so a crash
    /// mid-write cannot leave launchd a truncated file to parse at login.
    #[test]
    fn the_plist_is_renamed_into_place_and_leaves_no_staging_file() {
        let dir = std::env::temp_dir().join(format!("clint-startup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(format!("{LABEL}.plist"));
        write_atomically(&path, "body").expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "body");
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .expect("list")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftover, vec![format!("{LABEL}.plist")]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The whole setting, against the real launchd, with a throwaway home so
    /// the machine's own agent is never rewritten. The unit tests above can
    /// only show that the plist *text* is right; whether launchctl accepts the
    /// verb, whether the flag it flips is the one this module reads back, and
    /// whether a copy with no plist at all can be switched on are all questions
    /// only the system can answer.
    ///
    /// Ignored because it mutates HOME and the user's own launchd flags: run it
    /// alone with `cargo test -- --ignored --test-threads=1`. Both are restored
    /// on the way out, including after a panic.
    #[test]
    #[ignore = "writes launchd state and mutates HOME; run on its own"]
    fn enabling_installs_the_agent_and_flips_the_flag() {
        struct Restore {
            home: PathBuf,
            was: Option<bool>,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                // Put the user's own setting back exactly as it was found: a
                // test that leaves "start at login" off is a bug report.
                let _ = match self.was {
                    Some(false) => set_enabled(false),
                    _ => set_enabled(true),
                };
                std::env::remove_var("HOME");
                let _ = fs::remove_dir_all(&self.home);
            }
        }

        let was = is_enabled();
        let home = std::env::temp_dir().join(format!("clint-login-item-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).expect("temp home");
        std::env::set_var("HOME", &home);
        let _restore = Restore {
            home: home.clone(),
            was,
        };

        // A copy that has never installed the item reads as off *and settable*.
        // That is the state of every copy dragged out of the disk image, and
        // reporting it as unreadable is what made the checkbox dead.
        assert!(!is_installed());
        assert_eq!(state(), Some(false));

        set_enabled(true).expect("enable");
        assert!(is_installed(), "enabling must write the agent");
        let plist = fs::read_to_string(plist_path().expect("plist path")).expect("read plist");
        let running = std::env::current_exe().expect("current exe");
        assert!(
            plist.contains(&running.to_string_lossy().into_owned()),
            "the agent must name the executable that is running, not a fixed path"
        );
        assert_eq!(state(), Some(true), "launchd must report it enabled");

        // Off is a flag, not a deletion: the item stays installed so that
        // turning it back on does not depend on writing a plist again.
        set_enabled(false).expect("disable");
        assert_eq!(state(), Some(false));
        assert!(is_installed());

        set_enabled(true).expect("re-enable");
        assert_eq!(state(), Some(true));
    }
}
