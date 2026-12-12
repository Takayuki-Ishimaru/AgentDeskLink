//! Process entry: launch arguments, the emergency release mode and the JSONL
//! request loop on the main thread.
use super::broker::{Broker, BrokerConfig};
use super::input::emergency_release;
use super::run;
use crate::dispatch::{filter_cancel, respond, RequestHandler};
use crate::failure::Outcome;
use crate::request::{
    cli_arguments, write_response, InputCancellation, Request, FLAG_ALLOW_ALL, FLAG_ALL_APPS,
    FLAG_LIFECYCLE_ENABLED, FLAG_RESTRICT_TARGETS, FLAG_VISUAL_ENABLED,
};
use crate::request_contract::{CliMode, RequestOp};
use serde_json::Value;

impl RequestHandler for Broker {
    fn request(&mut self, request: &Request, op: RequestOp) -> Outcome<Value> {
        Broker::request(self, request, op)
    }
}

fn argument(args: &[String], index: usize) -> Option<String> {
    args.get(index).cloned()
}

fn dispatch(broker: &mut Broker, data: &[u8], too_long: bool) {
    objc2::rc::autoreleasepool(|_| {
        let response = respond(broker, data, too_long);
        // A failed or partial write cannot be retried on this JSONL stream.
        if !write_response(&response.bytes, &response.request_id, response.capture) {
            std::process::exit(2);
        }
    });
}

fn filter(data: &[u8]) -> bool {
    filter_cancel(data, InputCancellation::shared())
}

fn close() {
    InputCancellation::shared().close();
}

pub fn run() -> i32 {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let cli = cli_arguments(&args);
    if cli.mode == CliMode::EmergencyRelease {
        let released = emergency_release().is_ok();
        let body = format!("{{\"released_input\":{released}}}");
        let wrote = write_response(body.as_bytes(), "", false);
        return if released && wrote { 0 } else { 2 };
    }
    if cli.mode != CliMode::Start {
        return 2;
    }
    let (Some(app_id), Some(app_path)) = (argument(&args, cli.app_id), argument(&args, cli.app_path))
    else {
        return 2;
    };
    let flags = cli.flags;
    let config = BrokerConfig {
        app_id,
        app_path,
        controls_file: argument(&args, cli.controls_file),
        visual_enabled: flags & FLAG_VISUAL_ENABLED != 0,
        interactive_config: argument(&args, cli.interactive_config),
        lifecycle_enabled: flags & FLAG_LIFECYCLE_ENABLED != 0,
        allow_all: flags & FLAG_ALLOW_ALL != 0,
        restrict_targets: flags & FLAG_RESTRICT_TARGETS != 0,
        operation_mode: argument(&args, cli.operation_mode),
        all_apps: flags & FLAG_ALL_APPS != 0,
    };
    let mut broker = match Broker::new(config) {
        Ok(broker) => broker,
        Err(_) => {
            eprintln!("AgentDeskLink: native setup unavailable.");
            return 2;
        }
    };
    let completed = run::run_stdio(
        &mut |data, too_long| dispatch(&mut broker, data, too_long),
        filter,
        close,
    );
    if completed {
        0
    } else {
        2
    }
}
