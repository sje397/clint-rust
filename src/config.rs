//! Configuration, on-disk layout, and command-line parsing.
//!
//! Clint took `-p <port>` and `-n <node>` only, and kept everything else in
//! Qt's QSettings. This keeps the same two flags, adds a JSON config file so
//! the settings are visible and editable, and lets the command line override
//! the file for a one-off run.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 34123;
pub const DEFAULT_HOTKEY: &str = "cmd+shift+v";
/// How opaque the panel is by default. Not 1.0: the point of the panel is to
/// read the clipboard while still seeing what is behind it.
pub const DEFAULT_OPACITY: f32 = 0.8;
/// Below this the text stops being legible against whatever is behind it, so a
/// translucent-readability setting has a floor rather than going to nothing.
pub const OPACITY_FLOOR: f32 = 0.35;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// UDP port for clipboard gossip. Every node must agree on it unless a
    /// peer names its own port.
    pub port: u16,
    /// Nodes to send new clipboard entries to. `host`, `1.2.3.4`,
    /// `host:port` or `[::1]:port`.
    pub peers: Vec<String>,
    /// Refuse clipboard entries from addresses that are neither a resolved
    /// peer nor loopback. Off means any host that can reach the port can
    /// overwrite your clipboard.
    pub accept_from_peers_only: bool,
    /// How many entries to keep. Eviction drops the oldest first, and always
    /// leaves the most recent one even if it exceeds this.
    pub max_entries: usize,
    /// Refuse a single entry larger than this. Guards against a stray
    /// multi-megabyte copy filling the history file.
    pub max_entry_bytes: usize,
    /// Refuse to sync a message larger than this. Bounds reassembly memory
    /// when a peer sends garbage.
    pub max_sync_bytes: usize,
    /// Global hotkey that opens the window, e.g. "cmd+shift+v".
    pub hotkey: String,
    /// After choosing an entry, put focus back in the previous app and send
    /// Cmd+V. Needs Accessibility permission; see the banner in the UI.
    pub paste_on_select: bool,
    /// Opacity of the panel, 1.0 being solid. Remembered across launches.
    pub opacity: f32,
    pub window_width: f32,
    pub window_height: f32,
    /// Clipboard poll interval. Clint used 200 ms.
    pub poll_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            peers: Vec::new(),
            accept_from_peers_only: true,
            max_entries: 100,
            max_entry_bytes: 8 * 1024 * 1024,
            max_sync_bytes: 4 * 1024 * 1024,
            hotkey: DEFAULT_HOTKEY.to_string(),
            paste_on_select: true,
            opacity: DEFAULT_OPACITY,
            window_width: 460.0,
            window_height: 520.0,
            poll_ms: 200,
        }
    }
}

impl Config {
    /// Clamp anything a hand-edit could have made nonsensical. Returns the
    /// list of corrections so they can be logged rather than silently
    /// applied.
    pub fn validate(&mut self) -> Vec<String> {
        let mut fixed = Vec::new();
        if self.port == 0 {
            self.port = DEFAULT_PORT;
            fixed.push(format!("port 0 is not usable, using {DEFAULT_PORT}"));
        }
        if self.max_entries == 0 {
            self.max_entries = 1;
            fixed.push("max_entries 0 is not usable, using 1".to_string());
        }
        if self.max_entries > 10_000 {
            self.max_entries = 10_000;
            fixed.push("max_entries capped at 10000".to_string());
        }
        if self.poll_ms < 50 {
            self.poll_ms = 50;
            fixed.push("poll_ms floor is 50".to_string());
        }
        if self.poll_ms > 2_000 {
            self.poll_ms = 2_000;
            fixed.push("poll_ms ceiling is 2000".to_string());
        }
        if self.max_sync_bytes < 4096 {
            self.max_sync_bytes = 4096;
            fixed.push("max_sync_bytes floor is 4096".to_string());
        }
        // is_finite first: every comparison against NaN is false, so a NaN in
        // the file would otherwise pass both of the bounds below.
        if !self.opacity.is_finite() || self.opacity < OPACITY_FLOOR {
            self.opacity = OPACITY_FLOOR;
            fixed.push(format!("opacity floored at {OPACITY_FLOOR}"));
        } else if self.opacity > 1.0 {
            self.opacity = 1.0;
            fixed.push("opacity capped at 1.0".to_string());
        }
        if self.window_width < 260.0 {
            self.window_width = 260.0;
            fixed.push("window_width floor is 260".to_string());
        }
        if self.window_height < 200.0 {
            self.window_height = 200.0;
            fixed.push("window_height floor is 200".to_string());
        }
        if self.hotkey.trim().is_empty() {
            self.hotkey = DEFAULT_HOTKEY.to_string();
            fixed.push(format!("empty hotkey, using {DEFAULT_HOTKEY}"));
        }
        fixed
    }
}

/// `~/Library/Application Support/clint` on macOS.
pub fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("clint")
}

/// Create the data directory private to the user, because both the config and
/// the history hold whatever has been on the clipboard.
pub fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(dir)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(dir, perms)
}

pub struct Loaded {
    pub config: Config,
    /// True when the file did not exist and defaults were written out.
    pub created: bool,
    pub warnings: Vec<String>,
}

/// Read `config.json`, writing defaults the first time so the file can be
/// edited. A malformed file is moved aside rather than overwritten, so a
/// hand-edit with a typo is recoverable.
pub fn load_or_create(dir: &Path) -> Loaded {
    let path = dir.join("config.json");
    let mut warnings = Vec::new();
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let config = Config::default();
            if let Err(e) = save(dir, &config) {
                warnings.push(format!("could not write {}: {e}", path.display()));
            }
            return Loaded {
                config,
                created: true,
                warnings,
            };
        }
        Err(e) => {
            warnings.push(format!("could not read {}: {e}", path.display()));
            return Loaded {
                config: Config::default(),
                created: false,
                warnings,
            };
        }
    };
    match serde_json::from_str::<Config>(&raw) {
        Ok(mut config) => {
            warnings.extend(config.validate());
            Loaded {
                config,
                created: false,
                warnings,
            }
        }
        Err(e) => {
            let aside = dir.join("config.json.rejected");
            let moved = fs::rename(&path, &aside).is_ok();
            warnings.push(format!(
                "config.json is not valid JSON ({e}); {}",
                if moved {
                    format!("moved to {} and using defaults", aside.display())
                } else {
                    "using defaults".to_string()
                }
            ));
            Loaded {
                config: Config::default(),
                created: false,
                warnings,
            }
        }
    }
}

pub fn save(dir: &Path, config: &Config) -> io::Result<()> {
    let path = dir.join("config.json");
    let json = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
    let tmp = dir.join("config.json.tmp");
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        use std::io::Write;
        f.write_all(&json)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &path)
}

#[derive(Debug, Default)]
pub struct Cli {
    pub help: bool,
    pub version: bool,
    pub dir: Option<PathBuf>,
    pub port: Option<u16>,
    pub peers: Vec<String>,
    pub hotkey: Option<String>,
    pub no_paste: bool,
    pub no_sync: bool,
    pub show: bool,
    /// Open the settings window instead of the entry panel. Settings is
    /// otherwise only reachable through the menu-bar icon, which makes it the
    /// one part of the app that cannot be opened for a look by anything except
    /// a human with a mouse.
    pub settings: bool,
}

impl Cli {
    /// Layer the command line over the config file. `peers` REPLACES the
    /// file's list when given, matching Clint's behaviour where the node
    /// list came only from arguments.
    pub fn apply(&self, mut config: Config) -> Config {
        if let Some(port) = self.port {
            config.port = port;
        }
        if !self.peers.is_empty() {
            config.peers = self.peers.clone();
        }
        if let Some(hotkey) = &self.hotkey {
            config.hotkey = hotkey.clone();
        }
        if self.no_paste {
            config.paste_on_select = false;
        }
        if self.no_sync {
            config.peers.clear();
            config.accept_from_peers_only = true;
        }
        config
    }
}

pub const USAGE: &str = "\
clint - shared multiple-entry clipboard

USAGE:
  clint [options]

OPTIONS:
  -p, --port <n>        UDP port for clipboard sync (default 34123)
  -n, --node <addr>     send to this node; repeatable, replaces config peers
                        forms: host | 1.2.3.4 | host:port | [::1]:port
      --hotkey <spec>   global hotkey, default cmd+shift+v
      --no-paste        do not auto-paste after selecting an entry
      --no-sync         ignore peers for this run
      --show            start with the entry panel open instead of hidden
      --settings        start with the settings window open instead
  -d, --dir <path>      data directory (default ~/Library/Application Support/clint)
  -h, --help            show this message
  -V, --version         show the version

RECEIVER SAFETY:
  By default only configured peers and loopback may push entries to your
  clipboard. Set accept_from_peers_only to false in config.json to accept
  from any host that can reach the port.
";

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "-p" | "--port" => {
                let v = it.next().ok_or("--port needs a value")?;
                cli.port = Some(
                    v.parse::<u16>()
                        .map_err(|_| format!("--port: '{v}' is not a port number"))?,
                );
            }
            "-n" | "--node" => {
                let v = it.next().ok_or("--node needs an address")?;
                if v.trim().is_empty() {
                    return Err("--node: empty address".to_string());
                }
                cli.peers.push(v);
            }
            "--hotkey" => cli.hotkey = Some(it.next().ok_or("--hotkey needs a value")?),
            "--no-paste" => cli.no_paste = true,
            "--no-sync" => cli.no_sync = true,
            "--show" => cli.show = true,
            "--settings" => cli.settings = true,
            "-d" | "--dir" => cli.dir = Some(PathBuf::from(it.next().ok_or("--dir needs a path")?)),
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(cli)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_the_two_clint_flags() {
        let cli = parse_args(args(&["-p", "9000", "-n", "10.0.0.1", "-n", "10.0.0.2"])).unwrap();
        assert_eq!(cli.port, Some(9000));
        assert_eq!(cli.peers, vec!["10.0.0.1", "10.0.0.2"]);
    }

    #[test]
    fn rejects_a_bad_port_rather_than_defaulting() {
        assert!(parse_args(args(&["-p", "notaport"])).is_err());
    }

    #[test]
    fn missing_values_are_errors() {
        assert!(parse_args(args(&["-n"])).is_err());
        assert!(parse_args(args(&["-p"])).is_err());
    }

    #[test]
    fn unknown_flag_is_an_error_not_ignored() {
        assert!(parse_args(args(&["--nope"])).is_err());
    }

    #[test]
    fn cli_peers_replace_config_peers() {
        let cli = parse_args(args(&["-n", "b"])).unwrap();
        let base = Config {
            peers: vec!["a".into()],
            ..Default::default()
        };
        assert_eq!(cli.apply(base).peers, vec!["b".to_string()]);
    }

    #[test]
    fn cli_peers_absent_keeps_config_peers() {
        let cli = parse_args(args(&[])).unwrap();
        let base = Config {
            peers: vec!["a".into()],
            ..Default::default()
        };
        assert_eq!(cli.apply(base).peers, vec!["a".to_string()]);
    }

    #[test]
    fn no_sync_clears_peers_for_the_run() {
        let cli = parse_args(args(&["-n", "b", "--no-sync"])).unwrap();
        assert!(cli.apply(Config::default()).peers.is_empty());
    }

    /// The panel starts translucent, because reading the clipboard while still
    /// seeing what is behind it is what the setting is for.
    #[test]
    fn the_panel_is_not_solid_by_default() {
        let opacity = Config::default().opacity;
        assert!(opacity < 1.0);
        assert!(opacity >= OPACITY_FLOOR);
    }

    /// Both ends, and the value that is not a number at all: `NaN < floor` and
    /// `NaN > 1.0` are both false, so a bounds test alone lets a NaN through
    /// and the window is then set to an alpha nothing can see.
    #[test]
    fn opacity_outside_the_usable_range_is_pulled_back() {
        let mut too_low = Config {
            opacity: 0.0,
            ..Config::default()
        };
        assert!(!too_low.validate().is_empty());
        assert_eq!(too_low.opacity, OPACITY_FLOOR);

        let mut too_high = Config {
            opacity: 1.5,
            ..Config::default()
        };
        assert!(!too_high.validate().is_empty());
        assert_eq!(too_high.opacity, 1.0);

        let mut nan = Config {
            opacity: f32::NAN,
            ..Config::default()
        };
        nan.validate();
        assert_eq!(nan.opacity, OPACITY_FLOOR);
    }

    /// A value inside the range is left exactly as it was. Without this the
    /// three cases above would also pass for a rule that always overwrites.
    #[test]
    fn an_opacity_inside_the_range_is_left_alone() {
        let mut fine = Config {
            opacity: 0.62,
            ..Config::default()
        };
        assert!(fine.validate().is_empty());
        assert_eq!(fine.opacity, 0.62);
    }

    #[test]
    fn validate_repairs_nonsense() {
        let mut c = Config {
            port: 0,
            max_entries: 0,
            poll_ms: 1,
            ..Config::default()
        };
        let fixes = c.validate();
        assert_eq!(c.port, DEFAULT_PORT);
        assert_eq!(c.max_entries, 1);
        assert_eq!(c.poll_ms, 50);
        assert_eq!(fixes.len(), 3);
    }

    #[test]
    fn defaults_round_trip_through_json() {
        let json = serde_json::to_string(&Config::default()).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.port, DEFAULT_PORT);
        assert_eq!(back.hotkey, DEFAULT_HOTKEY);
    }

    #[test]
    fn a_partial_config_file_keeps_defaults_for_absent_keys() {
        // This is what makes an older config file survive a new field.
        let c: Config = serde_json::from_str(r#"{"port": 4000}"#).unwrap();
        assert_eq!(c.port, 4000);
        assert_eq!(c.max_entries, Config::default().max_entries);
        assert_eq!(c.hotkey, DEFAULT_HOTKEY);
    }
}
