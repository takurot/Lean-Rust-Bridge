use clap::Parser;
use lean_bridge::{run_cli_with_exit, CliResponse};
use lean_bridge_runtime::strict_json::parse_strict;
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

fn dispatch(session: &mut Session, project: &Path, method: &str, params: &Value) -> RpcResult {
    let invalid_params = (-32602, "Invalid params");
    match method {
        "ping" => Ok(json!({})),
        "initialize" if *session == Session::New => {
            let requested = params["protocolVersion"].as_str().ok_or(invalid_params)?;
            let capabilities = params["capabilities"].as_object().ok_or(invalid_params)?;
            let valid_roots = capabilities.get("roots").is_none_or(|roots| {
                roots.is_object() && roots.get("listChanged").is_none_or(Value::is_boolean)
            });
            if !valid_roots
                || !params["clientInfo"]["name"].is_string()
                || !params["clientInfo"]["version"].is_string()
            {
                return Err(invalid_params);
            }
            let version = match requested {
                "2025-06-18" => "2025-06-18",
                _ => PROTOCOL_VERSION,
            };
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

fn error_response(id: Option<&Value>, code: i32, message: &str) -> Value {
    let mut response = json!({"jsonrpc":"2.0","error":{"code":code,"message":message}});
    if let Some(id) = id {
        response["id"] = id.clone();
    }
    response
}

fn handle_line(session: &mut Session, project: &Path, line: &[u8]) -> Option<Value> {
    let unreadable_id = match session {
        Session::Initializing("2025-06-18") | Session::Ready("2025-06-18") => Some(&Value::Null),
        _ => None,
    };
    let Some(message) = std::str::from_utf8(line)
        .ok()
        .and_then(|line| parse_strict::<Value>(line).ok())
    else {
        return Some(error_response(unreadable_id, -32700, "Parse error"));
    };
    let supplied_id = message.get("id");
    let id = supplied_id.filter(|id| id.is_string() || id.is_number());
    let invalid = || {
        Some(error_response(
            id.or(unreadable_id),
            -32600,
            "Invalid request",
        ))
    };
    if message["jsonrpc"] != "2.0" {
        return invalid();
    }
    if message.get("method").is_none()
        && (message.get("result").is_some() || message.get("error").is_some())
    {
        return None;
    }
    let Some(method) = message["method"].as_str() else {
        return invalid();
    };
    let params = &message["params"];
    let valid_params = message.get("params").is_none_or(|params| {
        params.is_object()
            && params.get("_meta").is_none_or(|meta| {
                meta.is_object()
                    && meta.get("progressToken").is_none_or(|token| {
                        supplied_id.is_none() || token.is_string() || token.is_number()
                    })
            })
    });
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
        dispatch(session, project, method, params)
    } else {
        Err((-32602, "Invalid params"))
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err((code, message)) => error_response(Some(id), code, message),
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
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        line.clear();
    }
    Ok(())
}
