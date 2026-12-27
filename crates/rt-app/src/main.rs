//! Entry point: `rlivetuner [--driver mock|openport] [--hz 30] [--tab manager|logger|editor|patching|diagnostics] [--open] [--map NAME]`.
//! `rlivetuner rommod ...` and `rlivetuner ecumaptool ...` run without a window.

use std::env;

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn startup_driver(args: &[String], has_openport: impl FnOnce() -> bool) -> String {
    flag(args, "--driver")
        .unwrap_or_else(|| if has_openport() { "openport" } else { "mock" }.into())
}

#[test]
fn driver_override_takes_priority_over_discovery() {
    assert_eq!(startup_driver(&[], || true), "openport");
    assert_eq!(startup_driver(&[], || false), "mock");
    for driver in ["mock", "openport"] {
        let args = ["--driver".to_owned(), driver.to_owned()];
        assert_eq!(startup_driver(&args, || panic!("unexpected scan")), driver);
    }
}

/// Mirror log output to %APPDATA%/RLiveTuner/logs in addition to
/// stderr. A GUI-launched rt-app has no console, and write-path
/// diagnostics (per-block CRC pairs, kernel command heads) must be
/// recoverable after a failed run — evidence JSON alone is not enough.
struct StderrTee(std::fs::File);

impl std::io::Write for StderrTee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        self.0.write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn setup_file_logging() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("AppData"))
        .join("RLiveTuner")
        .join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let path = dir.join(format!("rt-app-{stamp}.log"));
    let file = std::fs::File::create(&path).ok()?;
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(StderrTee(file))))
        .init();
    Some(path)
}

fn main() -> Result<(), eframe::Error> {
    if let Some(code) = rt_app::patch_cli::run(env::args().skip(1)) {
        std::process::exit(code);
    }
    let log_path = setup_file_logging();
    if let Some(p) = &log_path {
        // logger already initialised with the file tee
        log::info!("file log: {}", p.display());
    } else {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        log::warn!("file log unavailable; logging to stderr only");
    }
    let args: Vec<String> = env::args().collect();
    let driver = startup_driver(&args, || !rt_comms::openport::find_interfaces().is_empty());
    let start_tab = flag(&args, "--tab").unwrap_or_default();
    let args_open = args.iter().any(|a| a == "--open");
    let rom_arg = flag(&args, "--rom").unwrap_or_default();
    let map_name = flag(&args, "--map").unwrap_or_default();
    let hz: u32 = flag(&args, "--hz")
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    log::info!("rlivetuner starting: adapter={driver} (not connected until Connect) hz={hz}");
    if let Ok(exe) = env::current_exe() {
        log::info!("executable: {}", exe.display());
    }

    let defs = flag(&args, "--defs")
        .or_else(|| rt_app::app::default_defs_path(rt_agent::hub::config().as_ref()));
    let logger = defs
        .as_deref()
        .and_then(|root| rt_core::loggerdef::find_logger_defs(std::path::Path::new(root)))
        .and_then(|p| {
            log::info!("logger defs: {}", p.display());
            rt_core::loggerdef::LoggerDef::load(&p).ok()
        });
    if logger.is_none() {
        log::warn!("No logger definitions loaded. Using built-in parameters.");
    }

    let app_dir = rt_agent::hub::app_dir();
    let session = rt_app::session::Session::start(hz, logger);
    eframe::run_native(
        &format!("RLiveTuner · {}", rt_app::app::build_stamp()),
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([1360.0, 860.0]),
            ..Default::default()
        },
        Box::new(move |cc| {
            rt_app::theme::apply(&cc.egui_ctx);
            let mut app = rt_app::app::RtApp::new(session, &driver, &start_tab, &map_name);
            app.use_settings(app_dir.join("config.json"));
            if let Some(root) = &defs {
                app.defs_path_text = root.clone();
            }
            if !rom_arg.is_empty() {
                app.rom_path_text = rom_arg.clone();
            }
            if args_open {
                app.open_rom_now();
            }
            Ok(Box::new(app))
        }),
    )
}
