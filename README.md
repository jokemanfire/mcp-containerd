# MCP Containerd

This is an MCP server implemented using the RMCP (Rust Model Context Protocol) library for operating Containerd.

## Features

- Implements an MCP server using the RMCP library
- Supports all Containerd CRI interface operations
- Provides Runtime Service interfaces
- Provides Image Service interfaces
- Supports ctr interface

## Prerequisites

- Rust 1.89+ (pinned in `rust-toolchain.toml`)
- Containerd installed and running
- Protobuf compilation tools

## Building

```bash
cargo build --release
```

## Running

```bash
mcp-containerd                      # stdio (for Claude Code and other MCP hosts)
mcp-containerd -t http              # Streamable HTTP on 127.0.0.1:3000
mcp-containerd -t http --address 0.0.0.0:3000 --auth-token "$MCP_CONTAINERD_TOKEN"
mcp-containerd --help               # all flags
```

The service connects to `unix:///run/containerd/containerd.sock` by default.

### Production notes

| Flag | Default | Meaning |
| --- | --- | --- |
| `--transport` | `stdio` | `stdio`, `sse`, or `http` (Streamable HTTP). |
| `--address` | `127.0.0.1:3000` | Bind address for `sse`/`http`. Loopback unless you opt out. |
| `--endpoint` | `unix:///run/containerd/containerd.sock` | Containerd socket. |
| `--auth-token` | unset | Requires `Authorization: Bearer <token>` on `/mcp`. Also read from `MCP_CONTAINERD_TOKEN`. |
| `--connect-timeout-secs` | `30` | Startup retry window for containerd; the process exits non-zero after it. |
| `--log-root` | `/var/log/containerd` | Only directory `get_containerd_logs` may read; paths are canonicalized and must stay inside it. |

- **Exposure is refused, not warned about.** `--transport http` on a non-loopback
  address without `--auth-token` exits with an error, and `sse` (which has no
  authentication) is loopback-only.
- **Health probes.** The `http` transport serves `GET /healthz` (process up) and
  `GET /readyz` (both gRPC clients connected; 503 otherwise) beside `/mcp`.
- **No panics in request paths.** Failed containerd calls return MCP tool errors;
  serialization failures become `internal_error`; an unsupported endpoint is a
  startup error.
- **Bounded waits.** The gRPC channel has a 10 s connect timeout and a 60 s
  request timeout, so a hung containerd fails the call instead of pinning it.
- **Logging.** `RUST_LOG` is honoured; the default level is `info` (the previous
  build forced `debug`, which logged every containerd payload).
- **Reconnects.** Startup retries until `--connect-timeout-secs`; after a
  containerd restart the process must be restarted (no live reconnect yet).

### Containers

```dockerfile
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY target/release/mcp-containerd /usr/local/bin/mcp-containerd
ENTRYPOINT ["mcp-containerd"]
```

Mount the containerd socket and give the process access to it
(`-v /run/containerd/containerd.sock:/run/containerd/containerd.sock`), then set
`MCP_CONTAINERD_TOKEN` when the port is reachable from outside the pod.

## Using with simple-chat-client

The simple-chat-client allows you to interact with the MCP Containerd service:
simple-chat-client has moved to [simple-chat-client](https://github.com/modelcontextprotocol/rust-sdk/tree/main/examples/simple-chat-client)


Example interaction:

```
> please give me a list of containers
AI: Listing containers...
Tool: list_containers
Result: {"containers":[...]}

> please give me a list of images
AI: Here are the images in your containerd:
Tool: list_images
Result: {"images":[...]}
```

## Service Structure

The MCP server includes the following main components:

- `version` service: Provides CRI version information
- `runtime` service: Provides container and Pod runtime operations
- `image` service: Provides container image operations

## CRI Interfaces

### Runtime Service

- Create/Stop/Delete Pod Sandbox
- Create/Start/Stop/Delete containers
- Query Pod/container status
- Execute commands in containers

### Image Service

- List images
- Get image status
- Pull images
- Delete images
- Get image filesystem information


## License

Apache-2.0 