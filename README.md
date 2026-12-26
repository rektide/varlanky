---
type: Guide
title: "Varlanky: Varlink sockets and MCP stdio tools"
description: "Build, try and integrate a local Rust bridge in either direction, with typed discovery, error mapping and operating limits."
resource: /README.md
status: implemented
generated: { by: "model:openai/gpt-6.3-astra#high", at: 2026-12-26 }
sources:
  - { resource: "opencode://ses_d4b48cf97ffeEyDUtTDFMR8PAM", title: "Founding commission, implementation, systemd 262 round trip, specimen and fixture checks" }
  - { resource: "opencode://ses_d4b3a26f8ffeCovX5bFVPdW2G3", title: "Varlanky rebrand and varlankymcp executable" }
  - { resource: /src/forward.rs, title: "Discovery, MCP lifecycle and unary calls" }
  - { resource: /src/catalog.rs, title: "IDL and JSON Schema projection" }
  - { resource: /interfaces/io.github.rektide.MCP.varlink, title: "Reverse service contract" }
  - { resource: /src/reverse/child.rs, title: "Child negotiation and session lifetime" }
  - { resource: /tests/bridge.rs, title: "End-to-end fixtures" }
  - { resource: "https://github.com/varlink/varlink.github.io/tree/974ce5184b0a60c13fd59a9ba86087aec82495bc", title: "Service, Interface Definition and Method Call specifications" }
  - { resource: "https://github.com/modelcontextprotocol/modelcontextprotocol/tree/aa8ce049f089f92618340190d4ece141f663310d/docs/specification/2025-11-25", title: "MCP lifecycle, stdio transport and tools" }
verification:
  method: "Cargo build, nextest, strict Clippy, rustfmt, systemd varlinkctl 262 validate-idl and live calls"
  result: "Three integration tests passed; both IDLs validated; systemd listed and invoked tools through the bridge."
  limits: "Local Linux checks of a tools subset. No full MCP or Varlink conformance claim."
---

# Varlanky

**Give an MCP client named tools from a Varlink socket, or let a Varlink
client drive a local MCP server.** Varlanky builds one Rust executable,
`varlankymcp`. Systemd's `varlinkctl` is a separate, useful client.

```sh
cargo build --locked
./target/debug/varlankymcp --help
```

Use filesystem Unix socket paths. MCP uses newline-delimited JSON-RPC on
stdio, with the `initialize` handshake for **2025-11-25** or **2025-06-18**.
The bridge supports `ping`, `tools/list` and `tools/call`. It writes diagnostics
to stderr. The binary needs neither Python nor systemd.

## Varlink service → MCP tools

Point your MCP client's stdio server command at `varlankymcp` on its `PATH`,
or use the absolute path to the built executable. For
example, on a host with systemd's hostname service, expose two read-only
methods by setting the command and argument vector as follows:

```json
{
  "command": "varlankymcp",
  "args": [
    "mcp", "/run/systemd/io.systemd.Hostname",
    "--method", "io.systemd.service.Ping",
    "--method", "io.systemd.service.GetLogLevel"
  ]
}
```

To see the actual MCP traffic from a shell:

```sh
./target/debug/varlankymcp mcp /run/systemd/io.systemd.Hostname \
  --method io.systemd.service.Ping --method io.systemd.service.GetLogLevel <<'EOF'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"demo","version":"1"},"capabilities":{}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"io.systemd.service.GetLogLevel"}}
EOF
```

The last result contains `structuredContent` such as `{"level":6}` plus a
text block with the same JSON. The actual log level depends on the service.

- At startup the bridge calls `org.varlink.service.GetInfo` and
  `GetInterfaceDescription` for the selected interfaces. Without `--method`
  it exposes **all methods except `org.varlink.service`**, including mutations.
  Repeat `--method` for an exact allowlist. Unlisted names cannot be called.
  Missing selections or unparseable selected interfaces fail startup.
- Each fully qualified method becomes one tool with its IDL comments and
  `inputSchema` / `outputSchema`. The [projection](src/catalog.rs) handles
  primitives, records, enums, arrays, string maps, named types via `$defs`,
  `object`, non-null `any`, and `?` as optional and nullable. Input records
  reject unknown fields; outputs allow extensions. The catalog is one sorted
  page; restart after an IDL change.
- `arguments` go directly into Varlink `parameters`. Each call opens a fresh
  socket and requests **one reply**. IDL alone cannot identify indefinite
  monitors or infer safety hints. Select bounded reads instead of watches.
  No `more`, `oneway` or `upgrade` is requested; an unexpected `continues`
  fails the call and closes the connection.

| Outcome | What the MCP client receives |
| --- | --- |
| Valid success | Reply parameters in `structuredContent` and JSON text |
| Input schema mismatch | `isError: true` with validation text; no dispatch |
| Named Varlink error | `isError: true` with `{error, parameters}` in `_meta.varlinkError` and JSON text |
| Unknown tool | JSON-RPC `-32602` |
| Timeout, disconnect, unexpected stream or invalid output | JSON-RPC `-32001`; schema-invalid output in `error.data` |

## MCP tools → Varlink service

Start a child executable and its arguments after `--`. For a self-contained
demo, use the [Python 3 standard-library example](examples/tools.py) from the
checkout. Choose an unused socket in a private directory:

```sh
socket="${XDG_RUNTIME_DIR:?}/varlankymcp.sock"
./target/debug/varlankymcp varlink "$socket" -- python3 examples/tools.py
```

From another terminal:

```sh
socket="${XDG_RUNTIME_DIR:?}/varlankymcp.sock"
varlinkctl info "$socket"
varlinkctl introspect "$socket" io.github.rektide.MCP
varlinkctl -j call "$socket" io.github.rektide.MCP.ListTools '{}'
varlinkctl -j call "$socket" io.github.rektide.MCP.ListTools '{"cursor":"page:2"}'
varlinkctl -j call "$socket" io.github.rektide.MCP.CallTool \
  '{"name":"upper","arguments":{"text":"hello"}}'
```

The last command returns:

```json
{"result":{"_meta":{"operation":"upper"},"content":[{"text":"HELLO","type":"text"}],"structuredContent":{"text":"HELLO"}}}
```

The [Varlink contract](interfaces/io.github.rektide.MCP.varlink) is fixed:

- `ListTools(cursor: ?string) -> (result: object)` passes through one page,
  including tool descriptors and schemas. Supply `result.nextCursor` as
  `cursor` until absent. Each call asks the child again.
- `CallTool(name: string, arguments: ?object) -> (result: object)` returns the
  complete MCP result, including content blocks and metadata. **Check
  `result.isError`** even when Varlink succeeded. Omitted arguments become `{}`.
- A child JSON-RPC error becomes `io.github.rektide.MCP.RpcError` with the
  complete error object in `parameters.error`. Session and queue failures
  become `io.github.rektide.MCP.BridgeError`. Standard discovery and argument
  errors use [org.varlink.service](interfaces/org.varlink.service.varlink).
- `more` gets one final reply. `oneway` suppresses the reply. `upgrade` is
  rejected before dispatch with `io.github.rektide.MCP.UnsupportedMode`.

## Operating limits

Both directions serialize backend requests. `--timeout SECONDS` defaults to
30 per backend exchange, including child initialization; it also bounds reverse
socket reads and writes, including idle reads. Incoming frames are limited to
8 MiB including the delimiter. A timeout or lost reply leaves execution
uncertain; the bridge never retries.

The reverse listener binds a new socket (mode `0600`) and shares one child
session across callers. It accepts up to 32 active connections, with one
request in flight to the child and space for one waiting. After a transport
failure or timeout, restart the bridge to get a new session. SIGINT/SIGTERM
removes the socket and closes child stdin. Existing paths are not replaced.

Use trusted local peers: calls run with the bridge or child process's access.
There is no caller identity forwarding, file descriptor passing, socket
activation, HTTP transport, 2026-07-28 stateless MCP, resources, tasks,
sampling, elicitation, progress forwarding or cancellation propagation.

## Verification

The [integration tests](tests/bridge.rs) launch the actual binary on pipes
and Unix sockets. Python 3 is needed for the reverse test peers. Systemd's
CLI is only needed for the last two checks and the demo client.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo nextest run --locked
varlinkctl validate-idl interfaces/io.github.rektide.MCP.varlink
varlinkctl validate-idl interfaces/org.varlink.service.varlink
```

Protocol references: [Varlink discovery](https://varlink.org/Service),
[method calls](https://varlink.org/Method-Call),
[IDL](https://varlink.org/Interface-Definition), and
[MCP tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools).
