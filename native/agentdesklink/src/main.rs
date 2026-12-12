mod application;
mod approval;
mod approval_host;
mod audit;
mod browser_host;
mod compat_deadline;
mod config;
mod desktop;
mod desktop_visual;
mod engine;
mod extension_host;
mod operation_host;
mod privacy;
mod stdio;
mod update_host;
mod visual_store;

use config::Config;
use engine::Engine;
use std::{
    env,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn run() -> Result<(), &'static str> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    #[cfg(unix)]
    if let [flag, arguments @ ..] = args.as_slice()
        && flag == "--chromium-process-guard"
    {
        return adl_chromium_driver::run_chromium_process_guard(arguments)
            .map_err(|_| "Chromium process guard failed");
    }
    if args.len() == 1 && args[0] == "--version" {
        println!("agentdesklink {} (native)", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.len() == 1 && args[0] == "--host-extension" {
        return extension_host::run();
    }
    #[cfg(unix)]
    let args = if let [flag, file] = args.as_slice()
        && flag == "--benchmark-config"
    {
        let executable = env::current_exe().map_err(|_| "cannot locate the native runtime")?;
        adl_chromium_driver::enable_chromium_process_guard(executable)
            .map_err(|_| "cannot configure the Chromium process guard")?;
        vec!["--config".into(), file.clone()]
    } else {
        args
    };
    let config = Config::load(&args)?;
    if !config.control.allowed() {
        return Err("native operation control revoked this launch");
    }
    if let Some(cwd) = &config.cwd {
        env::set_current_dir(cwd).map_err(|_| "managed working directory is unavailable")?;
    }
    let interrupted = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&interrupted);
    ctrlc::set_handler(move || signal.store(true, Ordering::Release))
        .map_err(|_| "cannot install the native shutdown handler")?;
    stdio::serve(Arc::new(Engine::new(config)), &interrupted)?;
    #[cfg(unix)]
    if !adl_chromium_driver::chromium_process_guard_cleanup_succeeded() {
        return Err("Chromium process guard could not confirm cleanup");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agentdesklink: {error}");
            ExitCode::FAILURE
        }
    }
}
