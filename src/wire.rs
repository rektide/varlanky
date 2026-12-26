//! Both transports carry JSON. Only Varlink permits embedded newlines.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: &str = "2025-11-25";
pub const PREVIOUS: &str = "2025-06-18";
pub const MAX_FRAME: u64 = 8 * 1024 * 1024;

pub fn identity() -> Value {
    json!({"name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION")})
}

pub async fn read(input: &mut (impl AsyncBufRead + Unpin), delimiter: u8) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    read_into(input, delimiter, &mut bytes).await
}

// Keep partial input across cancellation when selecting between child stdout
// and a new local request. read_until appends even when its future is dropped.
pub async fn read_into(input: &mut (impl AsyncBufRead + Unpin), delimiter: u8, bytes: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    let n = input.take(MAX_FRAME + 1 - bytes.len() as u64).read_until(delimiter, bytes).await?;
    ensure!(bytes.len() as u64 <= MAX_FRAME, "frame exceeds 8 MiB");
    if n == 0 {
        ensure!(bytes.is_empty(), "truncated frame");
        return Ok(None);
    }
    ensure!(bytes.pop() == Some(delimiter), "truncated frame");
    Ok(Some(std::mem::take(bytes)))
}

pub async fn write(output: &mut (impl AsyncWrite + Unpin), value: &Value, delimiter: u8) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(delimiter);
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(())
}

pub fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})
}

pub fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "result":result})
}
