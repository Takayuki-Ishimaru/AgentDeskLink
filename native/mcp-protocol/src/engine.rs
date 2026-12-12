use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const MAX_VISUAL_BYTES: usize = 6 * 1024 * 1024;
const MAX_FRAMES: usize = 16;
const MAX_RESULT_BYTES: usize = 16 * 1024 * 1024 - 128 * 1024;

/// Turn validated tool arguments into the positional arguments of the engine's host API.
pub fn plan(name: &str, mut args: Map<String, Value>) -> Option<Value> {
    let mut take = |key: &str| args.remove(key).unwrap_or(Value::Null);
    let (method, parameters, abortable, output) = match name {
        "adl_capabilities" => ("capabilities", vec![], false, "value"),
        "adl_targets" => ("listTargets", vec![take("surface")], true, "value"),
        "adl_sessions" => ("listSessions", vec![], false, "value"),
        "adl_handoff" => (
            "handoff",
            vec![take("session_id"), take("command")],
            true,
            "value",
        ),
        "adl_open" => {
            let url = take("url");
            let target = take("target_id");
            let mode = take("mode");
            match (url.as_str(), target.as_str()) {
                (Some(_), None) => ("openUrl", vec![url, mode], true, "value"),
                (None, Some(_)) => ("open", vec![target, mode], true, "value"),
                _ => return Some(json!({"invalid": "target_id|url"})),
            }
        }
        "adl_observe" | "adl_capture" | "adl_record" | "adl_gesture" | "adl_prepare_input"
        | "adl_commit_input" => {
            let session = take("session_id");
            let (method, output) = match name {
                "adl_observe" => ("observe", "value"),
                "adl_capture" => ("capture", "image"),
                "adl_record" => ("record", "sequence"),
                "adl_gesture" => ("gesture", "image"),
                "adl_prepare_input" => ("prepareInput", "prepared"),
                _ => ("commitInput", "image"),
            };
            (method, vec![session, Value::Object(args)], true, output)
        }
        "adl_act" => {
            let session = take("session_id");
            let revision = take("expected_revision");
            (
                "act",
                vec![session, Value::Object(args), revision],
                true,
                "value",
            )
        }
        "adl_approvals" => {
            let request = take("request_id");
            let wait = args.remove("wait_ms").unwrap_or_else(|| json!(0));
            ("approvals", vec![request, wait], true, "value")
        }
        "adl_execute" => (
            "execute",
            vec![take("steps"), take("expected_revisions")],
            false,
            "value",
        ),
        "adl_wait" => (
            "wait",
            vec![take("session_id"), take("condition"), take("timeout_ms")],
            true,
            "value",
        ),
        "adl_task" => (
            "task",
            vec![take("task_id"), take("command")],
            false,
            "value",
        ),
        "adl_close" => ("close", vec![take("session_id")], false, "value"),
        "adl_applications" => ("applications", vec![], false, "value"),
        "adl_app" => (
            "application",
            vec![take("application_id"), take("action")],
            true,
            "value",
        ),
        _ => return None,
    };
    Some(
        json!({"method": method, "parameters": parameters, "abortable": abortable, "output": output}),
    )
}

#[derive(Deserialize)]
struct Header<'a> {
    // Keep the engine's compact JSON text intact, including JS-escaped UTF-16 fragments.
    text: std::borrow::Cow<'a, str>,
    frames: Vec<usize>,
    #[serde(rename = "isError", default)]
    is_error: bool,
}

fn resource_failure() -> Value {
    failure(
        r#"{"ok":false,"error":{"code":"E_RESOURCE_LIMIT","retryable":false,"safe_message":"A configured resource limit was reached."}}"#,
    )
}

fn failure(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

fn image_block(png: &[u8]) -> Value {
    json!({"type": "image", "mimeType": "image/png", "data": STANDARD.encode(png)})
}

/// Render one native image without copying its PNG through the JSON wire format.
pub fn render_image(text: &str, png: &[u8]) -> Value {
    render_images(text, &[png])
}

/// Render one metadata block and the PNG samples in chronological order.
pub fn render_images(text: &str, frames: &[&[u8]]) -> Value {
    if !(1..=MAX_FRAMES).contains(&frames.len()) || text.len() > MAX_RESULT_BYTES {
        return resource_failure();
    }
    let Some(raw_size) = frames
        .iter()
        .try_fold(0_usize, |total, png| total.checked_add(png.len()))
    else {
        return resource_failure();
    };
    if raw_size > MAX_VISUAL_BYTES {
        return resource_failure();
    }
    let base64_size = frames
        .iter()
        .map(|png| 4 * png.len().div_ceil(3))
        .sum::<usize>();
    let encoded_size = json!(text).to_string().len() + base64_size + (frames.len() + 1) * 128;
    if encoded_size > MAX_RESULT_BYTES {
        return resource_failure();
    }
    let mut content = Vec::with_capacity(frames.len() + 1);
    content.push(json!({"type": "text", "text": text}));
    content.extend(frames.iter().map(|png| image_block(png)));
    json!({"content": content})
}

/// Read a JSON header followed by the original PNG bytes. PNG data crosses the host
/// boundary once and only the Rust formatter turns it into MCP image content.
pub fn render(input: &[u8]) -> Option<Value> {
    let (length, input) = input.split_first_chunk::<4>()?;
    let header_len = u32::from_le_bytes(*length) as usize;
    let (header, frames) = input.split_at_checked(header_len)?;
    let header: Header<'_> = serde_json::from_slice(header).ok()?;
    if frames.len() > MAX_VISUAL_BYTES || header.frames.len() > MAX_FRAMES {
        return Some(resource_failure());
    }
    // The header already counts JSON escapes in the text. Allow for base64 and the
    // content wrappers before any image is encoded or the pending call is removed.
    let encoded_limit = header_len + 4 * frames.len().div_ceil(3) + (header.frames.len() + 1) * 128;
    if encoded_limit > MAX_RESULT_BYTES {
        return Some(resource_failure());
    }
    let mut content = vec![json!({"type": "text", "text": header.text})];
    let mut remaining = frames;
    for length in header.frames {
        let (png, rest) = remaining.split_at_checked(length)?;
        content.push(image_block(png));
        remaining = rest;
    }
    if !remaining.is_empty() {
        return None;
    }
    let mut value = json!({"content": content});
    if header.is_error {
        value["isError"] = json!(true);
    }
    Some(value)
}
