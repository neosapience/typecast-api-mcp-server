mod api;
mod audio;
mod http;
mod service;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use rmcp::{ServiceExt, transport::async_rw::AsyncRwTransport};

use crate::{
    audio::MAX_MCP_BODY_BYTES,
    service::{Typecast, env_value},
};

#[derive(Clone, Copy, ValueEnum)]
enum Transport {
    Stdio,
    Sse,
    StreamableHttp,
}

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Transport type
    #[arg(long, value_enum, default_value = "stdio")]
    transport: Transport,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let remote = matches!(
        env_value("MCP_REMOTE_MODE", "")
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    match (cli.transport, remote) {
        (Transport::StreamableHttp, false) => {
            bail!("MCP_REMOTE_MODE=true is required for HTTP transports")
        }
        (Transport::Sse, true) => bail!("SSE is not supported in remote mode; use streamable-http"),
        _ => {}
    }

    let server = Typecast::from_env(remote)?;
    match cli.transport {
        Transport::Stdio => {
            let transport = AsyncRwTransport::new(tokio::io::stdin(), tokio::io::stdout())
                .with_max_line_length(MAX_MCP_BODY_BYTES);
            server.serve(transport).await?.waiting().await?;
        }
        Transport::Sse | Transport::StreamableHttp => {
            let port = env_value("PORT", "8000")
                .parse()
                .context("PORT must be a valid TCP port")?;
            http::serve(server, port).await?;
        }
    }
    Ok(())
}
