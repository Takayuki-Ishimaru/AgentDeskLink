use serde_json::{Value, json};
use std::{collections::HashMap, mem};

pub mod engine;

pub const MAX_REQUEST_BYTES: usize = 65_536;
pub const MAX_PENDING: usize = 32;
const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT: &str = "io.modelcontextprotocol/clientInfo";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
const SERVER: &str = "io.modelcontextprotocol/serverInfo";
const SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Era {
    Opening,
    Legacy,
    Modern,
}

struct Call {
    id: Value,
    modern: bool,
    tool: String,
}

struct ProtocolError {
    code: i32,
    message: String,
    data: Option<Value>,
}

impl ProtocolError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn unsupported(requested: Option<&str>) -> Self {
        let mut error = Self::new(-32022, "Unsupported protocol version");
        error.data = Some(match requested {
            Some(revision) => json!({"supported": [MODERN], "requested": revision}),
            None => json!({"supported": [MODERN]}),
        });
        error
    }

    fn write(self, id: Value) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = self.data {
            error["data"] = data;
        }
        write(json!({"jsonrpc": "2.0", "id": id, "error": error}))
    }
}

pub struct Protocol {
    era: Era,
    info: Value,
    instructions: String,
    tools: Vec<Value>,
    partial: Vec<u8>,
    discarding: bool,
    calls: HashMap<u32, Call>,
    subscriptions: Vec<Value>,
    next_token: u32,
}

fn write(message: Value) -> Value {
    json!({"write": message})
}

fn reply(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn request_id(value: &Value) -> Option<Value> {
    if value.is_string() {
        return Some(value.clone());
    }
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0).then(|| json!(number as i64))
}

fn implementation(value: &Value) -> bool {
    value.get("name").is_some_and(Value::is_string)
        && value.get("version").is_some_and(Value::is_string)
}

fn claimed_version(params: &Value) -> Result<Option<&str>, ProtocolError> {
    let Some(meta) = params.get("_meta") else {
        return Ok(None);
    };
    let bad = || ProtocolError::new(-32602, "Invalid _meta envelope");
    let meta = meta.as_object().ok_or_else(bad)?;
    if ![VERSION, CLIENT, CAPABILITIES, LOG_LEVEL]
        .iter()
        .any(|name| meta.contains_key(*name))
    {
        return Ok(None);
    }
    let version = meta.get(VERSION).and_then(Value::as_str).ok_or_else(bad)?;
    if meta.get(CLIENT).is_some_and(|v| !implementation(v))
        || !meta.get(CAPABILITIES).is_some_and(Value::is_object)
        || meta.get(LOG_LEVEL).is_some_and(|v| {
            !matches!(
                v.as_str(),
                Some(
                    "debug"
                        | "info"
                        | "notice"
                        | "warning"
                        | "error"
                        | "critical"
                        | "alert"
                        | "emergency"
                )
            )
        })
    {
        return Err(bad());
    }
    if version != MODERN {
        return Err(ProtocolError::unsupported(Some(version)));
    }
    Ok(Some(version))
}

impl Protocol {
    pub fn new(server_info: Value, instructions: String, tools: Vec<Value>) -> Self {
        Self {
            era: Era::Opening,
            info: server_info,
            instructions,
            tools,
            partial: Vec::new(),
            discarding: false,
            calls: HashMap::new(),
            subscriptions: Vec::new(),
            next_token: 1,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Value> {
        let mut actions = Vec::new();
        for part in chunk.split_inclusive(|&byte| byte == b'\n') {
            let complete = part.last() == Some(&b'\n');
            let data = if complete {
                &part[..part.len() - 1]
            } else {
                part
            };
            if !self.discarding {
                if data.len() > MAX_REQUEST_BYTES - self.partial.len() {
                    self.partial.clear();
                    self.discarding = true;
                    actions.push(
                        ProtocolError::new(-32700, "Request exceeds the stdio message limit")
                            .write(Value::Null),
                    );
                } else {
                    self.partial.extend_from_slice(data);
                    if complete {
                        let mut frame = mem::take(&mut self.partial);
                        if !frame.iter().all(u8::is_ascii_whitespace) {
                            actions.extend(self.parse_frame(&frame));
                        }
                        frame.clear();
                        self.partial = frame;
                    }
                }
            }
            if complete {
                self.discarding = false;
            }
        }
        actions
    }

    pub fn complete(&mut self, token: u32, result: Value) -> Option<Value> {
        let call = self.calls.remove(&token)?;
        let result = if call.modern {
            self.modern_result(result, false)
        } else {
            result
        };
        Some(reply(call.id, result))
    }

    pub fn plan_engine_call(
        &self,
        token: u32,
        args: serde_json::Map<String, Value>,
    ) -> Option<Value> {
        engine::plan(&self.calls.get(&token)?.tool, args)
    }

    pub fn shutdown(&mut self) -> Vec<Value> {
        self.calls.clear();
        mem::take(&mut self.subscriptions)
            .into_iter()
            .map(|id| {
                let result = self.modern_result(json!({"_meta": {(SUBSCRIPTION): id}}), false);
                write(reply(id, result))
            })
            .collect()
    }

    fn parse_frame(&mut self, bytes: &[u8]) -> Option<Value> {
        let message: Value = match serde_json::from_slice(bytes) {
            Ok(message) => message,
            Err(_) => return Some(ProtocolError::new(-32700, "Parse error").write(Value::Null)),
        };
        let valid_rpc = message.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
        let id = message.get("id").and_then(request_id);
        let invalid = || {
            ProtocolError::new(-32600, "Invalid Request").write(id.clone().unwrap_or(Value::Null))
        };
        if !valid_rpc {
            return Some(invalid());
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if message.get("method").is_none()
                && (message.get("result").is_some() || message.get("error").is_some())
            {
                return None;
            }
            return Some(invalid());
        };
        let params = &message["params"];
        if message.get("params").is_some() && !params.is_object() {
            return message.get("id").map(|_| invalid());
        }
        let Some(id) = id else {
            if message.get("id").is_some() {
                return Some(invalid());
            }
            return if method == "notifications/cancelled" {
                self.cancel(params)
            } else {
                None
            };
        };
        Some(
            self.request(&id, method, params)
                .unwrap_or_else(|error| error.write(id)),
        )
    }

    fn cancel(&mut self, params: &Value) -> Option<Value> {
        let id = params.get("requestId").and_then(request_id)?;
        if let Some(index) = self.subscriptions.iter().position(|sub| *sub == id) {
            self.subscriptions.swap_remove(index);
            return None;
        }
        let token = self.token_for(&id)?;
        self.calls.remove(&token);
        Some(json!({"cancel": token}))
    }

    fn token_for(&self, id: &Value) -> Option<u32> {
        self.calls
            .iter()
            .find_map(|(&token, call)| (&call.id == id).then_some(token))
    }

    fn modern_result(&self, mut result: Value, cacheable: bool) -> Value {
        result["resultType"] = json!("complete");
        if !result["_meta"].is_object() {
            result["_meta"] = json!({});
        }
        result["_meta"][SERVER] = self.info.clone();
        if cacheable {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        result
    }

    fn request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Value,
    ) -> Result<Value, ProtocolError> {
        if self.token_for(id).is_some() || self.subscriptions.contains(id) {
            return Err(ProtocolError::new(-32600, "Request ID already in use"));
        }
        let claim = claimed_version(params);
        // A legacy initialize can follow an optimistic discover before the era is pinned.
        let modern =
            if method == "initialize" && self.era != Era::Modern && !matches!(claim, Ok(Some(_))) {
                false
            } else {
                claim?.is_some()
            };
        let capabilities = || json!({"tools": {"listChanged": true}});
        if modern {
            if self.era == Era::Legacy {
                return Err(ProtocolError::unsupported(Some(MODERN)));
            }
            if method == "server/discover" {
                let result = json!({"supportedVersions": [MODERN], "capabilities": capabilities(), "instructions": self.instructions});
                return Ok(write(reply(id.clone(), self.modern_result(result, true))));
            }
            self.era = Era::Modern;
        } else if self.era == Era::Modern {
            return Err(
                if matches!(
                    method,
                    "initialize"
                        | "server/discover"
                        | "tools/list"
                        | "tools/call"
                        | "subscriptions/listen"
                ) {
                    ProtocolError::unsupported(
                        params.get("protocolVersion").and_then(Value::as_str),
                    )
                } else {
                    ProtocolError::new(-32601, "Method not found")
                },
            );
        } else {
            self.era = Era::Legacy;
        }
        let result = match method {
            "initialize" if !modern => {
                let version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .filter(|_| {
                        params.get("capabilities").is_some_and(Value::is_object)
                            && params.get("clientInfo").is_some_and(implementation)
                    })
                    .ok_or_else(|| ProtocolError::new(-32602, "Invalid initialize parameters"))?;
                let negotiated = if LEGACY.contains(&version) {
                    version
                } else {
                    LEGACY[0]
                };
                json!({"protocolVersion": negotiated, "capabilities": capabilities(), "serverInfo": self.info, "instructions": self.instructions})
            }
            "ping" if !modern => json!({}),
            "tools/list" => {
                if params.get("cursor").is_some_and(|value| !value.is_string()) {
                    return Err(ProtocolError::new(-32602, "Invalid tools/list parameters"));
                }
                json!({"tools": self.tools})
            }
            "tools/call" => return self.start_call(id, params, modern),
            "subscriptions/listen" if modern => return self.listen(id, params),
            _ => return Err(ProtocolError::new(-32601, "Method not found")),
        };
        let result = if modern {
            self.modern_result(result, true)
        } else {
            result
        };
        Ok(write(reply(id.clone(), result)))
    }

    fn start_call(
        &mut self,
        id: &Value,
        params: &Value,
        modern: bool,
    ) -> Result<Value, ProtocolError> {
        let invalid = || ProtocolError::new(-32602, "Invalid tools/call parameters");
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return Err(invalid());
        }
        if !self.tools.iter().any(|tool| tool["name"] == name) {
            return Err(ProtocolError::new(-32602, format!("Tool {name} not found")));
        }
        let limit = || ProtocolError::new(-32000, "Too many pending tool requests");
        if self.calls.len() >= MAX_PENDING {
            return Err(limit());
        }
        let token = self.next_token;
        self.next_token = token.checked_add(1).ok_or_else(limit)?;
        self.calls.insert(
            token,
            Call {
                id: id.clone(),
                modern,
                tool: name.to_owned(),
            },
        );
        Ok(json!({"call": {"token": token, "name": name, "arguments": arguments}}))
    }

    fn listen(&mut self, id: &Value, params: &Value) -> Result<Value, ProtocolError> {
        let filter = params
            .get("notifications")
            .and_then(Value::as_object)
            .ok_or_else(|| ProtocolError::new(-32602, "Invalid subscription filter"))?;
        if [
            "toolsListChanged",
            "promptsListChanged",
            "resourcesListChanged",
        ]
        .iter()
        .any(|flag| filter.get(*flag).is_some_and(|value| !value.is_boolean()))
            || filter.get("resourceSubscriptions").is_some_and(|value| {
                !value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_string))
            })
        {
            return Err(ProtocolError::new(-32602, "Invalid subscription filter"));
        }
        if self.subscriptions.len() >= MAX_PENDING {
            return Err(ProtocolError::new(-32603, "Subscription limit reached"));
        }
        self.subscriptions.push(id.clone());
        let honored = if filter.get("toolsListChanged").and_then(Value::as_bool) == Some(true) {
            json!({"toolsListChanged": true})
        } else {
            json!({})
        };
        Ok(write(
            json!({"jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
            "params": {"notifications": honored, "_meta": {(SUBSCRIPTION): id}}}),
        ))
    }
}
