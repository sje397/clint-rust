//! Clint — a shared multiple-entry clipboard.
//!
//! A menu-bar application that keeps a searchable history of everything
//! copied, and gossips new entries to other machines running the same thing,
//! so the clipboard is the same on all of them.

mod config;
mod core;
mod history;
mod icon;
mod logging;
mod macos;
mod startup;
mod sync;
mod ui;

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use global_hotkey::hotkey::HotKey;
use global_hotkey::GlobalHotKeyManager;

use config::Config;
use core::{ArboardClipboard, ClipboardIo, Core, NullClipboard};
use history::History;
use sync::SyncState;

fn main() {
    let cli = match config::parse_args(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("clint: {e}\n\n{}", config::USAGE);
            std::process::exit(2);
        }
    };
    if cli.help {
        print!("{}", config::USAGE);
        return;
    }
    if cli.version {
        println!("clint {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let dir = cli.dir.clone().unwrap_or_else(config::default_data_dir);
    if let Err(e) = config::ensure_dir(&dir) {
        eprintln!("clint: cannot use {}: {e}", dir.display());
        std::process::exit(1);
    }
    let log_path = logging::init(&dir);
    logln!("clint {} starting", env!("CARGO_PKG_VERSION"));
    logln!("data directory: {}", dir.display());
    logln!("log file: {}", log_path.display());

    // Two copies would double every entry and both write the history file.
    let _instance_lock = match acquire_instance_lock(&dir) {
        Some(lock) => lock,
        None => {
            eprintln!(
                "clint: already running (see {} for the lock)",
                dir.display()
            );
            std::process::exit(0);
        }
    };

    let loaded = config::load_or_create(&dir);
    for warning in &loaded.warnings {
        logln!("config: {warning}");
    }
    if loaded.created {
        logln!(
            "config: wrote defaults to {}",
            dir.join("config.json").display()
        );
    }
    let mut cfg = cli.apply(loaded.config);
    for fix in cfg.validate() {
        logln!("config: {fix}");
    }
    logln!(
        "config: port {} · {} peer(s) · max {} entries · hotkey '{}'",
        cfg.port,
        cfg.peers.len(),
        cfg.max_entries,
        cfg.hotkey
    );

    // Read here as well as in the settings window, because when this setting is
    // wrong the window is the thing that is wrong, and this line is then the
    // only record of what launchd actually said.
    let login = match startup::state() {
        Some(true) => "enabled",
        Some(false) => "off",
        None => "unknown, launchd did not answer",
    };
    logln!("startup: login item {login}");

    // History.
    let history_path = dir.join("history.json");
    let (mut history, warnings) = History::load(&history_path);
    for warning in &warnings {
        logln!("history: {warning}");
    }
    history.set_max(cfg.max_entries);
    logln!("history: {} entries loaded", history.len());

    // AppKit first: the pasteboard and the menu-bar item both need it, and
    // without it the clipboard looks unsupported rather than uninitialised.
    if !macos::init_app() {
        logln!("ui: not running on the main thread, cannot initialise AppKit");
    }

    // Clipboard.
    let clipboard: Box<dyn ClipboardIo> = match ArboardClipboard::new() {
        Some(clipboard) => Box::new(clipboard),
        None => {
            logln!(
                "clipboard: no pasteboard available; running without clipboard access. \
                 This happens when the process has no window-server session (a login item \
                 started in the wrong domain), not because the clipboard is broken"
            );
            Box::new(NullClipboard)
        }
    };

    let core = Arc::new(Mutex::new(Core::new(
        history,
        clipboard,
        history_path.clone(),
        cfg.max_entry_bytes,
    )));
    if let Ok(mut core) = core.lock() {
        core.prime();
    }

    // Sync.
    let node_id = sync::random_u64();
    let (incoming_tx, incoming_rx) = channel::<Vec<u8>>();
    let sync_state = Arc::new(Mutex::new(SyncState::default()));
    if cli.no_sync {
        // Do not even bind: a listening socket that accepts nothing is a
        // configuration that lies about what it is doing.
        logln!("sync: disabled by --no-sync");
    } else {
        match sync::spawn(&cfg, node_id, incoming_tx, Arc::clone(&sync_state)) {
            Ok(handle) => {
                logln!(
                    "sync: node {:016x} listening on udp/{} · {} peer(s)",
                    handle.node_id,
                    cfg.port,
                    cfg.peers.len()
                );
                if let Ok(mut core) = core.lock() {
                    core.outbound = Some(handle.outbound.clone());
                }
            }
            Err(e) => {
                logln!("sync: disabled, cannot bind udp/{}: {e}", cfg.port);
            }
        }
    }

    // Received entries go into the same state machine as local copies.
    {
        let core = Arc::clone(&core);
        thread::spawn(move || {
            while let Ok(bytes) = incoming_rx.recv() {
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        if let Ok(mut core) = core.lock() {
                            core.insert_remote(&text);
                        }
                    }
                    Err(_) => logln!("sync: received a message that is not UTF-8"),
                }
            }
        });
    }

    // Clipboard poll loop. Runs whether or not the window is open, which is
    // the point: the history is complete even if the UI is never shown.
    {
        let core = Arc::clone(&core);
        let poll = Duration::from_millis(cfg.poll_ms);
        thread::spawn(move || loop {
            thread::sleep(poll);
            match core.lock() {
                Ok(mut core) => {
                    core.observe();
                    core.maybe_flush(Instant::now());
                }
                Err(_) => break,
            }
        });
    }

    // Global hotkey.
    let (hotkey_manager, hotkey_id, hotkey_note) = match register_hotkey(&cfg) {
        Ok(ok) => ok,
        Err(e) => {
            logln!("hotkey: {e}");
            // Still start: the tray icon works, which is enough to open the
            // window and read the message.
            let manager = GlobalHotKeyManager::new().expect("hotkey manager");
            (manager, 0, Some(e))
        }
    };

    // Tray icon.
    let tray = match icon::tray_icon() {
        Ok(tray_icon) => tray_icon::TrayIconBuilder::new()
            .with_tooltip("Clint - shared clipboard")
            .with_icon_templated(tray_icon)
            .build(),
        Err(e) => {
            eprintln!("clint: cannot build the tray icon: {e}");
            std::process::exit(1);
        }
    };
    let tray = match tray {
        Ok(tray) => tray,
        Err(e) => {
            eprintln!("clint: cannot create the menu-bar item: {e}");
            std::process::exit(1);
        }
    };

    // The UI writes settings back here, so it needs the directory the config
    // was read from rather than a path of its own.
    let ui_dir = dir.clone();
    let window_width = cfg.window_width;
    let window_height = cfg.window_height;
    // --show: the window is created visible and Ui opens it on its first frame,
    // so the panel never flashes in at the default position first.
    let ui_start_visible = cli.show || cli.settings;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(macos::WINDOW_TITLE)
            .with_inner_size([window_width, window_height])
            .with_min_inner_size([320.0, 220.0])
            .with_decorations(false)
            .with_resizable(true)
            .with_visible(ui_start_visible)
            .with_taskbar(false),
        // A menu-bar app has no Dock tile and no menu bar of its own. Setting
        // this through the event loop builder is the documented route; the
        // policy is read back and logged so a silent failure is visible.
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            builder.with_activation_policy(ActivationPolicy::Accessory);
        })),
        ..Default::default()
    };

    let ui_core = Arc::clone(&core);
    let ui_sync = Arc::clone(&sync_state);
    let run = eframe::run_native(
        macos::WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::ThemePreference::System);
            logln!("ui: activation policy is {}", macos::activation_policy());
            logln!(
                "ui: accessibility {}",
                if macos::ax_trusted() {
                    "granted"
                } else {
                    "not granted (auto-paste will not fire)"
                }
            );
            Ok(Box::new(ui::Ui::new(
                ui_core,
                ui_sync,
                cfg,
                tray,
                hotkey_manager,
                hotkey_id,
                hotkey_note,
                ui_dir,
                cli.show || cli.settings,
                cli.settings,
            )))
        }),
    );

    if let Ok(mut core) = core.lock() {
        core.flush(Instant::now());
    }
    match run {
        Ok(()) => logln!("clint stopped"),
        Err(e) => {
            logln!("clint stopped with an error: {e}");
            std::process::exit(1);
        }
    }
}

fn register_hotkey(cfg: &Config) -> Result<(GlobalHotKeyManager, u32, Option<String>), String> {
    let manager = GlobalHotKeyManager::new().map_err(|e| format!("manager: {e}"))?;
    let hotkey: HotKey = cfg
        .hotkey
        .parse()
        .map_err(|_| macos::hotkey_error(&cfg.hotkey))?;
    manager
        .register(hotkey)
        .map_err(|_| macos::hotkey_error(&cfg.hotkey))?;
    let id = hotkey.id();
    logln!("hotkey: '{}' registered", cfg.hotkey);
    Ok((manager, id, None))
}

/// One instance per data directory, enforced with an advisory lock that the
/// kernel drops when the process dies — so a crash does not leave a stale
/// lock behind.
fn acquire_instance_lock(dir: &std::path::Path) -> Option<File> {
    let path = dir.join("clint.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    let fd = file.as_raw_fd();
    // SAFETY: fd is a valid open descriptor for as long as `file` lives.
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}
