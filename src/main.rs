//! An unofficial WhatsApp extension for KDCode. Without arguments it is the MCP
//! server KDCode runs.
mod content;
mod engine;
mod mcp;
#[cfg(all(target_os = "macos", feature = "playground"))]
mod playground;
mod rules;
mod store;
mod tools;

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("KD_WHATSAPP_HOME").filter(|h| !h.is_empty()) {
        return Ok(home.into());
    }
    let user = PathBuf::from(std::env::var_os("HOME").context("there is no home folder")?);
    Ok(if cfg!(target_os = "macos") {
        user.join("Library/Application Support/kd-whatsapp")
    } else {
        std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()).map_or(user.join(".local/share"), PathBuf::from).join("kd-whatsapp")
    })
}

/// Two programs on one sign-in would keep throwing each other out.
fn only_one(home: &std::path::Path) -> Result<std::fs::File> {
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(home.join("lock"))?;
    for _ in 0..50 {
        if file.try_lock().is_ok() {
            return Ok(file);
        }
        // The one before may still be signing off.
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("The WhatsApp extension is already running, perhaps in another KDCode. Close that one first.")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None => serve(),
        Some("--version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        #[cfg(all(target_os = "macos", feature = "playground"))]
        Some("playground") if args.len() == 3 => playground::run(&args[1], &args[2]),
        #[cfg(all(target_os = "macos", feature = "playground"))]
        Some("forget") if args.len() == 2 => playground::forget(&args[1]),
        _ => Err(anyhow::anyhow!("KDCode starts this program. It takes no arguments.")),
    };
    if let Err(e) = result {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

fn serve() -> Result<()> {
    let home = home()?;
    store::private_dir(&home)?;
    let _lock = only_one(&home)?;
    let store = Arc::new(store::Store::open(&home)?);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    runtime.block_on(async {
        let engine = engine::Engine::new(store);
        engine.start();
        let app = tools::App::new(engine);
        app.run_rules();
        mcp::serve(app).await;
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}
