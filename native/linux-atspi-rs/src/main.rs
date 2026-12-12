mod backend;
mod display;
mod ffi;
mod identity;
mod labels;
mod protocol;

use backend::Backend;
use ffi::{Atspi, InitError, PROBE_FLAG};
use protocol::{Command, Error};
use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

const HINT: &str = " Install at-spi2-core, enable toolkit accessibility (gsettings set org.gnome.desktop.interface toolkit-accessibility true) and restart the MCP server.";

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == PROBE_FLAG {
        return ExitCode::from(if ffi::probe() { 0 } else { 3 });
    }
    let command = match protocol::parse_args(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("adl-linux-atspi-helper: {message}");
            eprintln!("usage: adl-linux-atspi-helper --app-id <AT-SPI application name> --app-path </absolute/executable> [--allow-all] [--all-apps] [--controls-file <json>] [--operation-mode standard|ask] [--restrict-targets]");
            return ExitCode::from(2);
        }
    };
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let Command::Serve {
        app_id,
        app_path,
        all_apps,
        policy,
    } = command
    else {
        let result = stdout
            .write_all(b"{\"released_input\":true}\n")
            .and_then(|()| stdout.flush());
        return ExitCode::from(u8::from(result.is_err()));
    };
    let mut backend = None;
    let result = protocol::serve(stdin, stdout, |request| {
        let backend = backend.get_or_insert_with(|| {
            Atspi::initialize()
                .map(|atspi| Backend::new(atspi, app_id.clone(), app_path.clone(), all_apps))
                .map_err(|error| {
                    let diagnostic = match error {
                        InitError::LibrariesMissing => {
                            "the AT-SPI 2 or GLib runtime libraries are missing."
                        }
                        InitError::BusUnreachable => {
                            "no accessibility bus is reachable from this session."
                        }
                        InitError::BusTimeout => "connecting to the accessibility bus timed out.",
                    };
                    let message = format!("{diagnostic}{HINT}");
                    eprintln!("adl-linux-atspi-helper: {message}");
                    message
                })
        });
        match backend {
            Ok(backend) => backend.dispatch(&policy, request),
            Err(message) => Err(Error::new("E_ATSPI_UNAVAILABLE", message.as_str())),
        }
    });
    match result {
        Ok(status) => ExitCode::from(status),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "adl-linux-atspi-helper: protocol I/O failed: {}",
                error.kind()
            );
            ExitCode::FAILURE
        }
    }
}
