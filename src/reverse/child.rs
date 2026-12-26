//! One serialized MCP session. Never replay an ambiguous call or let a late
//! response become the answer to the next Varlink request.
use std::{ffi::OsString, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    io::BufReader,
    process::{ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};

use crate::wire::{self, PREVIOUS, VERSION};

pub enum Response {
    Result(Value),
    RpcError(Value),
}

pub struct Request {
    pub method: &'static str,
    pub params: Value,
    pub reply: oneshot::Sender<Result<Response>>,
}

struct Session {
    input: BufReader<ChildStdout>,
    partial: Vec<u8>,
    output: ChildStdin,
    id: u64,
}

impl Session {
    async fn send(&mut self, message: &Value) -> Result<()> {
        wire::write(&mut self.output, message, b'\n').await
    }

    async fn receive(&mut self) -> Result<Value> {
        let frame = wire::read_into(&mut self.input, b'\n', &mut self.partial)
            .await?
            .context("MCP child closed stdout")?;
        let message: Value = serde_json::from_slice(&frame)?;
        ensure!(message["jsonrpc"] == "2.0", "expected JSON-RPC 2.0");
        Ok(message)
    }

    async fn incoming(&mut self, message: &Value) -> Result<()> {
        let method = message["method"].as_str().context("unexpected MCP response")?;
        if let Some(id) = message.get("id") {
            let reply = if method == "ping" {
                wire::rpc_result(id, json!({}))
            } else {
                wire::rpc_error(id, -32601, "Client method not supported")
            };
            self.send(&reply).await?;
        }
        // Notifications (e.g. progress) have no destination on this interface.
        Ok(())
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Response> {
        self.id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params})).await?;
        loop {
            let mut message = self.receive().await?;
            if message.get("method").is_some() {
                self.incoming(&message).await?;
                continue;
            }
            ensure!(message["id"] == self.id, "unexpected MCP response ID");
            return match (message.get("result"), message.get("error")) {
                (Some(Value::Object(_)), None) => Ok(Response::Result(message["result"].take())),
                (None, Some(Value::Object(_))) => Ok(Response::RpcError(message["error"].take())),
                _ => bail!("expected one MCP result or error object"),
            };
        }
    }

    async fn initialize(&mut self) -> Result<()> {
        let params = json!({"protocolVersion":VERSION,"clientInfo":wire::identity(),"capabilities":{}});
        let info = match self.exchange("initialize", params).await? {
            Response::Result(info) => info,
            Response::RpcError(e) => bail!("MCP initialization failed: {e}"),
        };
        let version = &info["protocolVersion"];
        ensure!(version == VERSION || version == PREVIOUS, "unsupported MCP version: {version}");
        ensure!(info["capabilities"]["tools"].is_object(), "MCP server does not advertise tools");
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await
    }

    async fn run(&mut self, mut queue: mpsc::Receiver<Request>, deadline: Duration) -> Result<()> {
        loop {
            tokio::select! {
                incoming = self.receive() => {
                    timeout(deadline, self.incoming(&incoming?)).await??;
                }
                request = queue.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    let result = timeout(deadline, self.exchange(request.method, request.params))
                        .await.context("MCP request timed out").and_then(|r| r);
                    let broken = result.is_err();
                    let _ = request.reply.send(result);
                    if broken {
                        bail!("MCP transport failed; restart the bridge to open a new session");
                    }
                }
            }
        }
    }
}

pub struct Worker {
    pub queue: mpsc::Sender<Request>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Worker {
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.stop.send(());
        self.task.await?;
        Ok(())
    }
}

pub async fn launch(command: &[OsString], deadline: Duration) -> Result<Worker> {
    let mut process = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("launching {:?}", command[0]))?;
    let mut session = Session {
        input: BufReader::new(process.stdout.take().unwrap()),
        output: process.stdin.take().unwrap(),
        partial: Vec::new(),
        id: 0,
    };
    timeout(deadline, session.initialize()).await.context("MCP initialization timed out")??;
    let (queue, receiver) = mpsc::channel(1);
    let (stop, stopping) = oneshot::channel();
    let task = tokio::spawn(async move {
        tokio::select! {
            _ = stopping => (),
            result = session.run(receiver, deadline) => {
                if let Err(error) = result {
                    eprintln!("MCP session closed: {error:#}");
                }
            }
        }
        // Let the child observe EOF and perform its own cleanup before forcing exit.
        drop(session);
        if timeout(Duration::from_secs(1), process.wait()).await.is_err() {
            let _ = process.kill().await;
        }
    });
    Ok(Worker { queue, stop, task })
}
