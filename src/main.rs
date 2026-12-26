mod catalog;
mod forward;
mod reverse;
mod wire;

use std::{ffi::OsString, num::NonZeroU32, path::PathBuf, time::Duration};

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Deadline in seconds per backend exchange, including initialization.
    #[arg(long, global = true, default_value = "30")]
    timeout: NonZeroU32,
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Serve the methods of a Varlink socket as MCP tools on stdin/stdout.
    Mcp {
        /// Filesystem path to the service socket.
        socket: PathBuf,
        /// Expose only this fully qualified method (repeat for multiple tools).
        #[arg(long, value_name = "INTERFACE.METHOD")]
        method: Vec<String>,
    },
    /// Launch an MCP stdio server and serve its tools at a new Varlink socket.
    Varlink {
        /// New filesystem socket in a private directory.
        socket: PathBuf,
        /// MCP server executable and arguments, passed without a shell.
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<OsString>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let timeout = Duration::from_secs(cli.timeout.get().into());
    match cli.mode {
        Mode::Mcp { socket, method } => forward::serve(&socket, &method, timeout).await,
        Mode::Varlink { socket, command } => reverse::serve(&socket, &command, timeout).await,
    }
}
