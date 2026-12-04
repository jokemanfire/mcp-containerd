mod cri;
mod ctr;
mod service;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::extract::{Request, State};
use axum::http::{header::AUTHORIZATION, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use clap::Parser;
use rmcp::transport::sse_server::SseServer;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::StreamableHttpService;
use rmcp::ServiceExt;
use service::containerd::Server;
use tracing_subscriber::{self, EnvFilter};

pub mod api {
    pub mod runtime {
        // Generated protobuf code: its doc formatting is protoc's, not ours.
        #[allow(clippy::all)]
        pub mod v1 {
            tonic::include_proto!("runtime.v1");

            pub use self::{
                image_service_client::ImageServiceClient,
                runtime_service_client::RuntimeServiceClient,
            };
        }
    }
}

/// Loopback by default: the MCP endpoint exposes container control, so it must
/// be opt-in to reach the network.
const DEFAULT_BIND_ADDRESS: &str = "127.0.0.1:3000";
const DEFAULT_CONTAINERD_ENDPOINT: &str = "unix:///run/containerd/containerd.sock";
const DEFAULT_LOG_ROOT: &str = "/var/log/containerd";

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Transport type: stdio or sse or http
    #[arg(short, long, default_value = "stdio", value_parser = ["stdio", "sse", "http"])]
    transport: String,

    /// Bind address for the sse/http transports
    #[arg(short, long, default_value = DEFAULT_BIND_ADDRESS)]
    address: String,

    /// Containerd endpoint (unix:///path/to/containerd.sock)
    #[arg(short, long, default_value = DEFAULT_CONTAINERD_ENDPOINT)]
    endpoint: String,

    /// Require `Authorization: Bearer <token>` on /mcp (http transport).
    /// Mandatory when binding a non-loopback address.
    #[arg(long, env = "MCP_CONTAINERD_TOKEN", hide_env_values = true)]
    auth_token: Option<String>,

    /// How long to keep retrying the containerd connection at startup
    #[arg(long, default_value_t = 30)]
    connect_timeout_secs: u64,

    /// Directory that `get_containerd_logs` may read from; requests are
    /// canonicalized and must stay inside it
    #[arg(long, default_value = DEFAULT_LOG_ROOT)]
    log_root: PathBuf,
}

fn parse_bind(address: &str) -> Result<SocketAddr> {
    address
        .parse()
        .with_context(|| format!("invalid --address {address:?}: expected host:port"))
}

/// Refuse configurations that would expose an unauthenticated control surface.
fn check_exposure(transport: &str, bind: SocketAddr, token: Option<&str>) -> Result<()> {
    match transport {
        "http" => {
            if !bind.ip().is_loopback() && token.is_none() {
                bail!(
                    "refusing to bind {bind} without --auth-token; set \
                     MCP_CONTAINERD_TOKEN or bind a loopback address"
                );
            }
        }
        "sse" => {
            if !bind.ip().is_loopback() {
                bail!(
                    "the sse transport has no authentication; bind a loopback \
                     address or use --transport http --auth-token"
                );
            }
        }
        _ => {}
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn require_bearer(State(expected): State<String>, req: Request, next: Next) -> Response {
    let presented = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match presented {
        Some(value) if constant_time_eq(value.as_bytes(), expected.as_bytes()) => {
            next.run(req).await
        }
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn main() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build the tokio runtime")?
        .block_on(async_main())
}

async fn async_main() -> Result<()> {
    // Honour RUST_LOG; default to info instead of logging every containerd RPC
    // payload at debug level.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let args = Args::parse();
    tracing::info!(transport = %args.transport, endpoint = %args.endpoint, "starting mcp-containerd");

    let bind = match args.transport.as_str() {
        "sse" | "http" => Some(parse_bind(&args.address)?),
        _ => None,
    };
    if let Some(bind) = bind {
        check_exposure(&args.transport, bind, args.auth_token.as_deref())?;
    }

    let container_server = Server::new(args.endpoint.clone(), args.log_root.clone());
    container_server
        .connect_with_retry(Duration::from_secs(args.connect_timeout_secs))
        .await
        .with_context(|| format!("connect to containerd at {}", args.endpoint))?;

    match args.transport.as_str() {
        "stdio" => {
            tracing::info!("using stdio transport");
            let service = container_server
                .serve((tokio::io::stdin(), tokio::io::stdout()))
                .await
                .inspect_err(|e| tracing::error!("serving error: {e:?}"))?;
            service.waiting().await?;
        }
        "sse" => {
            let bind = bind.expect("sse binds an address");
            tracing::info!("using SSE transport on {bind}");
            let ct = SseServer::serve(bind)
                .await?
                .with_service(move || container_server.clone());
            shutdown_signal().await;
            ct.cancel();
        }
        "http" => {
            let bind = bind.expect("http binds an address");
            let ready = container_server.clone();
            let session = container_server.clone();
            let service = StreamableHttpService::new(
                move || Ok(session.clone()),
                LocalSessionManager::default().into(),
                Default::default(),
            );

            let health = Router::new()
                .route("/healthz", get(|| async { StatusCode::OK }))
                .route(
                    "/readyz",
                    get(move || {
                        let ready = ready.clone();
                        async move {
                            if ready.is_connected().await {
                                StatusCode::OK
                            } else {
                                StatusCode::SERVICE_UNAVAILABLE
                            }
                        }
                    }),
                );

            let mut mcp = Router::new().nest_service("/mcp", service);
            if let Some(token) = args.auth_token.clone() {
                mcp = mcp.layer(middleware::from_fn_with_state(token, require_bearer));
            }
            let app = health.merge(mcp);

            let listener = tokio::net::TcpListener::bind(bind)
                .await
                .with_context(|| format!("bind {bind}"))?;
            tracing::info!("MCP HTTP server listening on http://{bind}/mcp");

            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await
                .context("serve the MCP http transport")?;
        }
        other => bail!("invalid transport type: {other}"),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_bind_may_skip_the_token() {
        let bind: SocketAddr = "127.0.0.1:3000".parse().unwrap();
        assert!(check_exposure("http", bind, None).is_ok());
        assert!(check_exposure("sse", bind, None).is_ok());
    }

    #[test]
    fn public_http_bind_requires_a_token() {
        let bind: SocketAddr = "0.0.0.0:3000".parse().unwrap();
        assert!(check_exposure("http", bind, None).is_err());
        assert!(check_exposure("http", bind, Some("secret")).is_ok());
    }

    #[test]
    fn sse_is_loopback_only() {
        let bind: SocketAddr = "0.0.0.0:3000".parse().unwrap();
        assert!(check_exposure("sse", bind, Some("secret")).is_err());
    }

    #[test]
    fn invalid_address_is_reported() {
        assert!(parse_bind("not-an-address").is_err());
    }

    #[test]
    fn bearer_comparison_is_exact() {
        assert!(constant_time_eq(b"token", b"token"));
        assert!(!constant_time_eq(b"token", b"token "));
        assert!(!constant_time_eq(b"token", b"tokan"));
    }
}
