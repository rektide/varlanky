//! Varlink façade over one MCP tools session.
mod child;

use std::{
    ffi::OsString,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{
    io::BufReader,
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};

use crate::wire;
use child::{Request, Response};

const SERVICE: &str = "org.varlink.service";
const MCP: &str = "io.github.rektide.MCP";
const SERVICE_IDL: &str = include_str!("../interfaces/org.varlink.service.varlink");
const MCP_IDL: &str = include_str!("../interfaces/io.github.rektide.MCP.varlink");

fn invalid(parameter: &str) -> Value {
    json!({"error":"org.varlink.service.InvalidParameter","parameters":{"parameter":parameter}})
}

fn missing(interface: &str) -> Value {
    json!({"error":"org.varlink.service.InterfaceNotFound","parameters":{"interface":interface}})
}

fn bridge_error(message: &str) -> Value {
    json!({"error":"io.github.rektide.MCP.BridgeError","parameters":{"message":message}})
}

async fn proxy(queue: &mpsc::Sender<Request>, method: &'static str, params: Value) -> Value {
    let (reply, response) = oneshot::channel();
    let request = Request { method, params, reply };
    const CLOSED: &str = "MCP session unavailable; restart the bridge";
    if let Err(error) = queue.try_send(request) {
        return bridge_error(match error {
            mpsc::error::TrySendError::Full(_) => "MCP queue full; request not sent",
            mpsc::error::TrySendError::Closed(_) => CLOSED,
        });
    }
    match response.await {
        Ok(Ok(Response::Result(result))) => json!({"parameters":{"result":result}}),
        Ok(Ok(Response::RpcError(error))) => {
            json!({"error":"io.github.rektide.MCP.RpcError","parameters":{"error":error}})
        }
        Ok(Err(error)) => bridge_error(&format!("{error:#}")),
        Err(_) => bridge_error(CLOSED),
    }
}

async fn dispatch(queue: &mpsc::Sender<Request>, call: &Value) -> Value {
    for flag in ["oneway", "upgrade", "more"] {
        if !call[flag].is_null() && !call[flag].is_boolean() {
            return invalid(flag);
        }
    }
    if call["upgrade"] == true {
        return json!({"error":"io.github.rektide.MCP.UnsupportedMode","parameters":{"mode":"upgrade"}});
    }
    let Some((interface, method)) = call["method"].as_str().and_then(|s| s.rsplit_once('.')) else {
        return invalid("method");
    };
    let params = &call["parameters"];
    if !params.is_null() && !params.is_object() {
        return invalid("parameters");
    }
    let accepted: &[&str] = match (interface, method) {
        (SERVICE, "GetInfo") => &[],
        (SERVICE, "GetInterfaceDescription") => &["interface"],
        (MCP, "ListTools") => &["cursor"],
        (MCP, "CallTool") => &["name", "arguments"],
        (SERVICE | MCP, _) => {
            return json!({"error":"org.varlink.service.MethodNotFound","parameters":{"method":method}});
        }
        _ => return missing(interface),
    };
    if let Some(object) = params.as_object()
        && let Some(extra) = object.keys().find(|k| !accepted.contains(&k.as_str()))
    {
        return invalid(extra);
    }
    match method {
        "GetInfo" => json!({"parameters":{
            "vendor":"rektide", "product":env!("CARGO_PKG_NAME"), "version":env!("CARGO_PKG_VERSION"),
            "url":env!("CARGO_PKG_REPOSITORY"), "interfaces":[SERVICE,MCP]
        }}),
        "GetInterfaceDescription" => {
            let description = match params["interface"].as_str() {
                Some(SERVICE) => SERVICE_IDL,
                Some(MCP) => MCP_IDL,
                Some(other) => return missing(other),
                None => return invalid("interface"),
            };
            json!({"parameters":{"description":description}})
        }
        "ListTools" => {
            let args = match &params["cursor"] {
                Value::Null => json!({}),
                Value::String(cursor) => json!({"cursor":cursor}),
                _ => return invalid("cursor"),
            };
            proxy(queue, "tools/list", args).await
        }
        "CallTool" => {
            let Some(name) = params["name"].as_str() else { return invalid("name") };
            let arguments = match &params["arguments"] {
                Value::Null => json!({}),
                Value::Object(args) => json!(args),
                _ => return invalid("arguments"),
            };
            proxy(queue, "tools/call", json!({"name":name,"arguments":arguments})).await
        }
        _ => unreachable!(),
    }
}

async fn connection(socket: UnixStream, queue: mpsc::Sender<Request>, deadline: Duration) -> Result<()> {
    let (read, mut write) = socket.into_split();
    let mut input = BufReader::new(read);
    while let Some(frame) = timeout(deadline, wire::read(&mut input, 0)).await?? {
        let call: Value = serde_json::from_slice(&frame)?;
        let reply = dispatch(&queue, &call).await;
        if call["oneway"] != true {
            timeout(deadline, wire::write(&mut write, &reply, 0)).await??;
        }
    }
    Ok(())
}

struct BoundPath<'a> {
    path: &'a Path,
    original: fs::Metadata,
}

impl Drop for BoundPath<'_> {
    fn drop(&mut self) {
        if let Ok(now) = self.path.symlink_metadata()
            && (now.dev(), now.ino()) == (self.original.dev(), self.original.ino())
        {
            let _ = fs::remove_file(self.path);
        }
    }
}

pub async fn serve(path: &Path, command: &[OsString], deadline: Duration) -> Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    let _bound = BoundPath {
        path,
        original: path.symlink_metadata()?,
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let worker = tokio::select! {
        launched = child::launch(command, deadline) => launched?,
        _ = terminate.recv() => return Ok(()),
        _ = interrupt.recv() => return Ok(()),
    };
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            accepted = listener.accept(), if clients.len() < 32 => {
                let (socket, _) = accepted?;
                clients.spawn(connection(socket, worker.queue.clone(), deadline));
            }
            Some(done) = clients.join_next() => {
                if let Err(error) = done? {
                    eprintln!("Varlink connection closed: {error:#}");
                }
            }
        }
    }
    clients.shutdown().await;
    worker.shutdown().await
}
