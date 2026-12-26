//! Serve a fixed, startup-discovered Varlink catalog on MCP stdio.
use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{self, BufReader},
    net::UnixStream,
    time::timeout,
};

use crate::{
    catalog::{self, Catalog},
    wire::{self, PREVIOUS, VERSION, rpc_error, rpc_result},
};

#[derive(Deserialize)]
struct Reply {
    parameters: Option<serde_json::Map<String, Value>>,
    error: Option<String>,
    continues: Option<bool>,
}

struct Backend<'a> {
    path: &'a Path,
    deadline: Duration,
}

impl Backend<'_> {
    async fn call(&self, method: &str, params: &Value) -> Result<Reply> {
        // A timeout, malformed reply or unexpected stream can only affect this call.
        timeout(self.deadline, async {
            let mut socket = UnixStream::connect(self.path).await?;
            let request = json!({"method":method, "parameters":params});
            wire::write(&mut socket, &request, 0).await?;
            let frame = wire::read(&mut BufReader::new(socket), 0).await?.context("disconnected without a reply")?;
            let reply: Reply = serde_json::from_slice(&frame)?;
            ensure!(reply.continues != Some(true), "unexpected continues; streaming is unsupported");
            Ok(reply)
        })
        .await
        .context("Varlink call timed out")?
    }

    async fn introspect(&self, method: &str, params: Value) -> Result<Value> {
        let reply = self.call(method, &params).await.with_context(|| method.to_owned())?;
        let output = Value::Object(reply.parameters.unwrap_or_default());
        if let Some(error) = reply.error {
            anyhow::bail!("{method}: {error} {output}");
        }
        Ok(output)
    }

    async fn discover(&self, allow: &[String]) -> Result<Catalog> {
        let info = self.introspect("org.varlink.service.GetInfo", json!({})).await?;
        let interfaces: Vec<String> = serde_json::from_value(info["interfaces"].clone()).context("expected GetInfo.interfaces to be an array of strings")?;
        let mut tools = Catalog::new();
        for interface in interfaces {
            let selected = allow.is_empty() || allow.iter().any(|m| m.rsplit_once('.').is_some_and(|(i, _)| i == interface));
            if interface == "org.varlink.service" || !selected {
                continue;
            }
            let result = self
                .introspect("org.varlink.service.GetInterfaceDescription", json!({"interface":interface}))
                .await?;
            let idl = result["description"].as_str().context("missing interface description")?;
            catalog::add_interface(&mut tools, &interface, idl, allow).with_context(|| format!("projecting {interface}"))?;
        }
        for name in allow {
            ensure!(tools.contains_key(name), "requested method not found: {name}");
        }
        Ok(tools)
    }
}

#[derive(PartialEq)]
enum Phase {
    New,
    Initializing,
    Ready,
}

struct Server<'a> {
    backend: Backend<'a>,
    tools: Catalog,
    phase: Phase,
}

impl Server<'_> {
    async fn handle(&mut self, request: Value) -> Option<Value> {
        let id = &request["id"];
        let method = request["method"].as_str();
        if request["jsonrpc"] != "2.0" || method.is_none() {
            return Some(rpc_error(&Value::Null, -32600, "Invalid Request"));
        }
        if request.get("id").is_none() {
            if method == Some("notifications/initialized") && self.phase == Phase::Initializing {
                self.phase = Phase::Ready;
            }
            return None;
        }
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Some(rpc_error(&Value::Null, -32600, "Expected a string or integer id"));
        }
        let params = &request["params"];
        if request.get("params").is_some() && !params.is_object() {
            return Some(rpc_error(id, -32602, "Expected object params"));
        }
        Some(match method.unwrap() {
            "ping" => rpc_result(id, json!({})),
            "initialize" if self.phase == Phase::New => {
                if !params["protocolVersion"].is_string() {
                    return Some(rpc_error(id, -32602, "Missing protocolVersion"));
                }
                self.phase = Phase::Initializing;
                let version = if params["protocolVersion"] == PREVIOUS { PREVIOUS } else { VERSION };
                rpc_result(
                    id,
                    json!({
                        "protocolVersion":version, "capabilities":{"tools":{}}, "serverInfo":wire::identity()
                    }),
                )
            }
            _ if self.phase != Phase::Ready => rpc_error(id, -32002, "MCP initialization incomplete"),
            "tools/list" if !params["cursor"].is_null() => rpc_error(id, -32602, "Unknown cursor"),
            "tools/list" => {
                let tools: Vec<_> = self.tools.values().map(|t| &t.descriptor).collect();
                rpc_result(id, json!({"tools":tools}))
            }
            "tools/call" => self.invoke(id, params).await,
            _ => rpc_error(id, -32601, "Method not found"),
        })
    }

    async fn invoke(&self, id: &Value, params: &Value) -> Value {
        let Some(name) = params["name"].as_str() else {
            return rpc_error(id, -32602, "Expected tool name");
        };
        let Some(tool) = self.tools.get(name) else {
            return rpc_error(id, -32602, "Unknown tool");
        };
        if params.get("task").is_some() {
            return rpc_error(id, -32602, "Tasks are unsupported");
        }
        let empty = json!({});
        let args = params.get("arguments").unwrap_or(&empty);
        if let Err(error) = tool.input.validate(args) {
            let text = format!("Invalid arguments at {}: {error}", error.instance_path());
            return rpc_result(id, json!({"isError":true,"content":[{"type":"text","text":text}]}));
        }
        let reply = match self.backend.call(name, args).await {
            Ok(reply) => reply,
            Err(error) => return rpc_error(id, -32001, &format!("{name}: {error:#}")),
        };
        let output = Value::Object(reply.parameters.unwrap_or_default());
        if let Some(error) = reply.error {
            let failure = json!({"error":error,"parameters":output});
            return rpc_result(
                id,
                json!({
                    "isError":true, "_meta":{"varlinkError":failure},
                    "content":[{"type":"text","text":failure.to_string()}]
                }),
            );
        }
        if let Err(error) = tool.output.validate(&output) {
            let mut response = rpc_error(id, -32001, &format!("{name}: invalid reply: {error}"));
            response["error"]["data"] = output;
            return response;
        }
        rpc_result(
            id,
            json!({
                "structuredContent":output, "content":[{"type":"text","text":output.to_string()}]
            }),
        )
    }
}

pub async fn serve(path: &Path, allow: &[String], deadline: Duration) -> Result<()> {
    let backend = Backend { path, deadline };
    let tools = backend.discover(allow).await.with_context(|| format!("discovering {}", path.display()))?;
    let mut server = Server {
        backend,
        tools,
        phase: Phase::New,
    };
    let mut input = BufReader::new(io::stdin());
    let mut output = io::stdout();
    while let Some(frame) = wire::read(&mut input, b'\n').await? {
        let response = match serde_json::from_slice(&frame) {
            Ok(request) => server.handle(request).await,
            Err(_) => Some(rpc_error(&Value::Null, -32700, "Parse error")),
        };
        if let Some(message) = response {
            wire::write(&mut output, &message, b'\n').await?;
        }
    }
    Ok(())
}
