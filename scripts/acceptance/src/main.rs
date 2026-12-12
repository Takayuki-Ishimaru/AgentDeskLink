use adl_acceptance::{build_macos, compare, demo, run, summarize};
use std::{env, path::PathBuf, process::ExitCode};

const USAGE: &str = "Usage: adl-acceptance <command> [options]
  run         --server <agentdesklink> [--mode pilot|matrix|human|automatic] [--out DIR] [--iterations N]
              [--start-delay SECONDS] [--root REPO] [--browser-only]
              drive the Rust MCP server through the 30 business scenarios (native part: macOS only)
  summarize   <DIR>              derive analysis.json from preserved raw runs (default: artifacts/acceptance-20261026)
  compare     --input <JSON>     compare providers on identical tasks
  demo-server [--port N]         serve the anonymous demo page on 127.0.0.1 (default 4173)
  build-macos [--root REPO]      build the owned macOS fixtures and the AX helper (macOS only)";

fn execute(args: &[String]) -> Result<(), String> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    match command.as_str() {
        "run" => run::run(&run::parse_args(rest)?),
        "summarize" => {
            let root = rest.first().map_or("artifacts/acceptance-20261026", String::as_str);
            if rest.len() > 1 {
                return Err(USAGE.into());
            }
            let output = summarize::summarize(&PathBuf::from(root))?;
            println!("{}", serde_json::to_string_pretty(&output).map_err(|e| e.to_string())?);
            Ok(())
        }
        "compare" => {
            print!("{}", compare::main(rest)?);
            Ok(())
        }
        "demo-server" => {
            let port = match rest {
                [] => demo::DEFAULT_PORT,
                [flag, value] if flag == "--port" => value.parse().map_err(|_| "invalid --port")?,
                _ => return Err(USAGE.into()),
            };
            demo::serve(port, |origin| println!("Demo: {origin}")).map_err(|e| e.to_string())
        }
        "build-macos" => {
            let root = match rest {
                [] => env::current_dir().map_err(|e| e.to_string())?,
                [flag, value] if flag == "--root" => PathBuf::from(value),
                _ => return Err(USAGE.into()),
            };
            build_macos::build(&root)
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match execute(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
