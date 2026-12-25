use clap::Parser;
use lean_bridge::{run_cli_with_exit, CliResponse};
use lean_bridge_runtime::strict_json::{parse_strict, strict_object_fields};
use serde_json::{json, Map, Value};
use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

const PROTOCOL_VERSION: &str = "2025-11-25";

#[derive(Parser)]
#[command(version, about = "Expose Lean-Rust-Bridge verification over MCP stdio")]
struct Args {
    /// Trusted project directory containing lean-bridge.toml.
    #[arg(long, value_name = "DIR")]
    project: PathBuf,
}

#[derive(PartialEq, Eq)]
enum Session {
    New,
    Initializing(&'static str),
    Ready(&'static str),
}

#[derive(Clone, Copy)]
enum Tool {
    SyncCheck,
    Verify,
    Replay,
}

impl Tool {
    const ALL: [Self; 3] = [Self::SyncCheck, Self::Verify, Self::Replay];

    fn name(self) -> &'static str {
        match self {
            Self::SyncCheck => "sync_check",
            Self::Verify => "verify",
            Self::Replay => "replay",
        }
    }

    fn argument(self) -> Option<(&'static str, bool)> {
        match self {
            Self::SyncCheck => None,
            Self::Verify => Some(("target", false)),
            Self::Replay => Some(("case_file", true)),
        }
    }

    fn definition(self) -> Value {
        let description = match self {
            Self::SyncCheck => "Check managed Lean files for drift without updating them.",
            Self::Verify => "Run all verification gates for the project or the selected target. Return its JSON report and any counterexample.",
            Self::Replay => "Replay the report's replay_file in the project and return its JSON report.",
        };
        let mut schema = json!({"type":"object","properties":{},"additionalProperties":false});
        if let Some((name, required)) = self.argument() {
            schema["properties"][name] = json!({"type":"string","minLength":1});
            if required {
                schema["required"] = json!([name]);
            }
        }
        json!({"name":self.name(),"description":description,"inputSchema":schema})
    }

    fn call(self, project: &Path, arguments: &Map<String, Value>) -> Result<CliResponse, String> {
        let argument = match self.argument() {
            Some((name, _)) if arguments.len() == 1 && arguments.contains_key(name) => {
                let value = arguments[name]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("{name} must be a nonempty string"))?;
                Some(value)
            }
            None | Some((_, false)) if arguments.is_empty() => None,
            _ => return Err("arguments do not match the tool input schema".to_owned()),
        };
        let mut args = vec![OsString::from("lean-bridge")];
        match self {
            Self::SyncCheck => args.extend(["sync", "--check"].map(OsString::from)),
            Self::Verify => {
                args.extend(["verify", "--format", "json"].map(OsString::from));
                if let Some(target) = argument {
                    args.push(format!("--target={target}").into());
                }
            }
            Self::Replay => {
                let file = project
                    .join(argument.ok_or("case_file is required")?)
                    .canonicalize()
                    .ok()
                    .filter(|file| file.starts_with(project) && file.is_file())
                    .ok_or("case_file must resolve to a regular file inside the project")?;
                args.extend(["replay", "--format", "json", "--"].map(OsString::from));
                args.push(file.into_os_string());
            }
        }
        Ok(run_cli_with_exit(args))
    }
}

type RpcResult = Result<Value, (i32, &'static str)>;

fn valid_capabilities(capabilities: &Value, version: &str) -> bool {
    let common = ["/roots", "/sampling", "/elicitation"];
    let latest = [
        "/sampling/context",
        "/sampling/tools",
        "/elicitation/form",
        "/elicitation/url",
        "/tasks",
        "/tasks/list",
        "/tasks/cancel",
        "/tasks/requests",
        "/tasks/requests/sampling",
        "/tasks/requests/sampling/createMessage",
        "/tasks/requests/elicitation",
        "/tasks/requests/elicitation/create",
    ];
    let extra = if version == PROTOCOL_VERSION {
        &latest[..]
    } else {
        &[]
    };
    capabilities.is_object()
        && common
            .iter()
            .chain(extra)
            .all(|path| capabilities.pointer(path).is_none_or(Value::is_object))
        && capabilities
            .pointer("/roots/listChanged")
            .is_none_or(Value::is_boolean)
        && capabilities.get("experimental").is_none_or(|value| {
            value
                .as_object()
                .is_some_and(|entries| entries.values().all(Value::is_object))
        })
}

fn dispatch(session: &mut Session, project: &Path, method: &str, params: &Value) -> RpcResult {
    let invalid_params = (-32602, "Invalid params");
    match method {
        "ping" => Ok(json!({})),
        "initialize" if *session == Session::New => {
            let requested = params["protocolVersion"].as_str().ok_or(invalid_params)?;
            let version = match requested {
                "2025-06-18" => "2025-06-18",
                _ => PROTOCOL_VERSION,
            };
            let client_info = &params["clientInfo"];
            if !valid_capabilities(&params["capabilities"], version)
                || !client_info["name"].is_string()
                || !client_info["version"].is_string()
                || client_info
                    .get("title")
                    .is_some_and(|title| !title.is_string())
                || (version == PROTOCOL_VERSION
                    && !["description", "websiteUrl"]
                        .iter()
                        .all(|key| client_info.get(key).is_none_or(Value::is_string)))
                || (version == PROTOCOL_VERSION
                    && client_info.get("icons").is_some_and(|icons| {
                        !icons
                            .as_array()
                            .is_some_and(|icons| icons.iter().all(|icon| icon["src"].is_string()))
                    }))
            {
                return Err(invalid_params);
            }
            *session = Session::Initializing(version);
            Ok(json!({
                "protocolVersion":version,
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"lean-bridge-mcp","version":env!("CARGO_PKG_VERSION")}
            }))
        }
        "initialize" => Err((-32600, "Session is already initialized")),
        _ if !matches!(session, Session::Ready(_)) => Err((-32002, "Session is not initialized")),
        "tools/list" => {
            if params.get("cursor").is_some() {
                return Err(invalid_params);
            }
            Ok(json!({"tools":Tool::ALL.map(Tool::definition)}))
        }
        "tools/call" => {
            if params.get("task").is_some() {
                return Err(invalid_params);
            }
            let name = params["name"].as_str().ok_or(invalid_params)?;
            let tool = Tool::ALL
                .into_iter()
                .find(|tool| tool.name() == name)
                .ok_or((-32602, "Unknown tool"))?;
            let empty = Map::new();
            let arguments = match params.get("arguments") {
                Some(arguments) => arguments.as_object().ok_or(invalid_params)?,
                None => &empty,
            };
            Ok(match tool.call(project, arguments) {
                Ok(response) => {
                    let exit_code = response.exit_code.as_i32();
                    let report = if matches!(tool, Tool::SyncCheck) {
                        None
                    } else {
                        parse_strict::<Value>(&response.stdout)
                            .ok()
                            .filter(Value::is_object)
                    };
                    let missing_report =
                        exit_code == 0 && report.is_none() && !matches!(tool, Tool::SyncCheck);
                    let stdout = if report.is_none() {
                        response.stdout
                    } else {
                        String::new()
                    };
                    let error =
                        missing_report.then_some("CLI returned success without a JSON report");
                    tool_result(
                        json!({
                            "exit_code":exit_code,"report":report,"stdout":stdout,"stderr":response.stderr,"error":error
                        }),
                        exit_code != 0 || missing_report,
                    )
                }
                Err(error) => tool_result(
                    json!({
                        "exit_code":null,"report":null,"stdout":"","stderr":"","error":error
                    }),
                    true,
                ),
            })
        }
        _ => Err((-32601, "Method not found")),
    }
}

fn tool_result(body: Value, is_error: bool) -> Value {
    json!({
        "content":[{"type":"text","text":body.to_string()}],
        "structuredContent":body,
        "isError":is_error
    })
}

struct Reply<'a> {
    id: Option<&'a str>,
    result: RpcResult,
}

impl Reply<'_> {
    fn write(&self, output: &mut impl Write) -> io::Result<()> {
        output.write_all(br#"{"jsonrpc":"2.0","#)?;
        if let Some(id) = self.id {
            write!(output, r#""id":{id},"#)?;
        }
        match &self.result {
            Ok(result) => {
                output.write_all(br#""result":"#)?;
                serde_json::to_writer(&mut *output, result)?;
            }
            Err((code, message)) => {
                output.write_all(br#""error":"#)?;
                serde_json::to_writer(&mut *output, &json!({"code":code,"message":message}))?;
            }
        }
        output.write_all(b"}\n")?;
        output.flush()
    }
}

fn handle_line<'a>(session: &mut Session, project: &Path, line: &'a [u8]) -> Option<Reply<'a>> {
    let unreadable_id = match session {
        Session::Initializing("2025-06-18") | Session::Ready("2025-06-18") => Some("null"),
        _ => None,
    };
    let message = std::str::from_utf8(line)
        .ok()
        .and_then(|line| strict_object_fields(line).ok());
    let message = match message {
        Some(Some(fields)) => fields,
        result => {
            return Some(Reply {
                id: unreadable_id,
                result: Err(if result.is_some() {
                    (-32600, "Invalid request")
                } else {
                    (-32700, "Parse error")
                }),
            });
        }
    };
    let supplied_id = message.get("id").copied();
    let id =
        supplied_id.filter(|id| matches!(id.as_bytes().first(), Some(b'"' | b'-' | b'0'..=b'9')));
    let invalid = || {
        Some(Reply {
            id: id.or(unreadable_id),
            result: Err((-32600, "Invalid request")),
        })
    };
    let version = message
        .get("jsonrpc")
        .and_then(|value| serde_json::from_str::<String>(value).ok());
    if version.as_deref() != Some("2.0") {
        return invalid();
    }
    if message.contains_key("result") || message.contains_key("error") {
        return if message.contains_key("method") {
            invalid()
        } else {
            None
        };
    }
    let Some(method) = message
        .get("method")
        .and_then(|value| serde_json::from_str::<String>(value).ok())
    else {
        return invalid();
    };
    let raw_params = message.get("params");
    let params = raw_params
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .unwrap_or(Value::Null);
    let valid_params = raw_params.is_none()
        || (params.is_object()
            && params.get("_meta").is_none_or(|meta| {
                meta.is_object()
                    && meta.get("progressToken").is_none_or(|token| {
                        supplied_id.is_none() || token.is_string() || token.is_number()
                    })
            }));
    let Some(id) = id else {
        if supplied_id.is_some() {
            return invalid();
        }
        if valid_params && method == "notifications/initialized" {
            if let Session::Initializing(version) = *session {
                *session = Session::Ready(version);
            }
        }
        return None;
    };
    let result = if valid_params {
        dispatch(session, project, &method, &params)
    } else {
        Err((-32602, "Invalid params"))
    };
    Some(Reply {
        id: Some(id),
        result,
    })
}

fn main() -> io::Result<()> {
    let project = Args::parse().project.canonicalize()?;
    env::set_current_dir(&project)?;
    let mut session = Session::New;
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        if let Some(reply) = handle_line(&mut session, &project, &line) {
            reply.write(&mut output)?;
        }
        line.clear();
    }
    Ok(())
}
