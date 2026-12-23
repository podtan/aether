# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Aether is a Rust-based application that dynamically exposes external RESTful APIs as Model Context Protocol (MCP) endpoints. It enables AI models to discover and interact with APIs as "tools" at runtime through configuration files, eliminating the need for per-API coding.

## Build and Run Commands

### Build Commands
```bash
# Build all workspace members
cargo build --release

# Build specific binaries
cargo build --release --bin aether      # MCP service
cargo build --release --bin aether-web  # Web UI service
cargo build --release --bin aether-cli  # CLI config generator

# Development build (faster, with debug info)
cargo build
```

### Run Commands

#### MCP Service (Port 8000)
```bash
# Single-config mode with stdio transport (for MCP client integration)
./target/release/aether --config config.yaml --stdio

# Single-config mode with HTTP/SSE transport
./target/release/aether --config config.yaml --host 127.0.0.1 --port 8000

# Multi-config mode (directory-based, HTTP only)
./target/release/aether --multi-config --configs-dir configs --host 0.0.0.0 --port 8000
```

#### Web UI Service (Port 8001)
```bash
./target/release/aether-web --config config.toml --host 0.0.0.0 --port 8001 --mcp-url http://localhost:8000
```

#### CLI Config Generator
```bash
# Generate config from OpenAPI spec
./target/release/aether-cli generate-config \
  --input examples/configs/jsonplaceholder/openapi.yaml \
  --output generated-config.yaml \
  --api-name jsonplaceholder \
  --base-url "https://jsonplaceholder.typicode.com"
```

### Test Commands
```bash
# Run all tests
cargo test

# Run tests for specific crate
cargo test -p aether-core
cargo test -p aether-config
cargo test -p aether-mcp

# Run with logging output
cargo test -- --nocapture
```

### Linting and Formatting
```bash
cargo fmt          # Format code
cargo clippy       # Lint code
cargo doc --open   # Generate and open documentation
```

## Architecture

### Workspace Structure

This is a Cargo workspace with 7 crates organized by responsibility:

- **aether-core**: Shared types, traits, error handling. Foundation for all other crates.
- **aether-config**: Configuration management (YAML/TOML), OpenAPI spec processing, enhanced tools generation.
- **aether-auth**: Authentication handling (Bearer, API key, Basic auth, custom headers).
- **aether-api**: HTTP client for making authenticated API requests. Exactly one request per tool call, never retried. A transport failure reaches the caller as `API error: Request failed: [class: connect|timeout|request] <reqwest>: <cause chain>` (same shape on a body-read failure) — the class tag and the source chain are deliberate: a backend blip (connect refused / reset / closed-before-complete / timeout) must be attributable from the wire, not by reading this crate.
- **aether-mcp**: MCP server implementation, protocol handling, transport layers (stdio/SSE).
- **aether-bin**: Main MCP service binary with single/multi-config modes.
- **aether-web**: Standalone web UI with OIDC authentication and MCP client integration.
- **aether-cli**: CLI tool for generating runtime-ready configs from OpenAPI specs.

### Split Services Architecture

Aether runs as **two separate services** in production:

1. **aether** (MCP Service): Handles MCP protocol, tool execution, API calls, admin API endpoints
   - Default port: 8000
   - Transports: stdio (for MCP clients) or HTTP/SSE (for web/remote access)
   - Admin API: `/api/upload-openapi`, `/api/list`, `/api/{api}/config`, etc.

2. **aether-web** (Web UI): Provides authenticated web interface for config management
   - Default port: 8001
   - Communicates with MCP service via HTTP client
   - OIDC authentication support

See `SPLIT_SERVICES_ARCHITECTURE.md` for detailed deployment architecture.

### Configuration System: Two-Phase Approach

**Phase 1 (Build-time)**: CLI generates config from OpenAPI
- Parses OpenAPI spec
- Detects environment variables (patterns like `${VAR_NAME}`)
- Classifies parameters as `server` (auto-filled from env) vs `user` (exposed in tool schema). `server` is reserved for credential names — exactly a bare stem (`key`, `token`, `secret`, `auth`, `authorization`) or ending with a compound one (`api_key`, `access_token`, `client_secret`, ...) — or an explicit `${VAR_NAME}` default; never a free substring, so `Idempotency-Key`, `idempotency_key`, `author`, `max_tokens` and `next_page_token` stay caller inputs (a substring match hid and dropped them: the backend's idempotency guard was unreachable through aether, with a WARN per call)
- Generates `enhanced_tools` section with complete metadata
- Produces runtime-ready YAML config

**Phase 2 (Runtime)**: Server loads pre-processed config
- No OpenAPI parsing needed
- Auto-fills server parameters from environment
- Exposes only user parameters in MCP tool schemas
- Optimal performance

**Why this matters**:
- `openapi_spec` field can be empty when `enhanced_tools` are present
- `--base-url` in CLI allows environment-specific overrides (dev/staging/prod)
- Parameter source intelligence: automatically detects auth params, common patterns
- Eliminates runtime OpenAPI parsing overhead

### Key Components

#### Config Loading (`aether-config`)
- Supports both YAML (MCP configs) and TOML (web configs)
- Enhanced tools: pre-processed metadata with parameter source detection
- Environment variable substitution at runtime

#### Spec re-render guard (`aether spec-check`)
In multi-config mode every restart re-renders an API's tools from the spec file next to its `config.yaml`. A re-pull can come back SMALLER than the live render — a credential-filtered pull omits every operation its credential is not gated for — and the smaller spec silently drops tools from the bridge on the next restart. `aether spec-check --api <name> --live <live spec> --candidate <pulled spec>` is the deploy's guard BEFORE the swap + restart: exit 0 when the candidate renders every operation the live spec renders (it may add some; no live render yet = a first deploy, exit 0); exit 3 `SPEC SHRINK REFUSED` with every lost operation and path named — the command never touches the live file, the swap that does not happen IS the refusal; exit 1 when an input cannot be read or rendered, or the invocation is malformed (never a silent pass). `--allow-shrink` accepts a deliberate removal explicitly (exit 0; the losses are still named). Operations are keyed exactly as the renderer keys them (`operationId`, else `{method}_{path}`), so the guard cannot pass a render that drops tools — a count-only comparison can. The verdict carries the API's shape only (method, path, operation id).

#### MCP Protocol (`aether-mcp`)
- Implements MCP specification
- Supported messages: `tools/list`, `tools/call`, `ping`
- Multi-config support: dynamic tool discovery from directory
- Transport layers: stdio (for Claude Desktop) and SSE (for web)

#### Tool Execution Flow
1. MCP client requests `tools/list`
2. Server returns tools from config (`enhanced_tools` preferred)
3. Client invokes `tools/call` with tool name and user parameters
4. Server auto-fills server parameters from environment
5. `aether-api` makes authenticated HTTP request via `aether-auth`
6. Response converted to MCP format and returned

#### Authentication (`aether-auth`)
- Bearer token: `Authorization: Bearer ${TOKEN}`
- API key: Header, query, or body placement
- Basic auth: Username/password encoding
- Custom headers: Arbitrary header injection

## Configuration Files

### MCP Service Config (config.yaml)
```yaml
server:
  host: 127.0.0.1
  port: 8000
  log_level: info

apis:
  my_api:
    base_url: "https://api.example.com"
    openapi_spec: ""  # Can be empty when enhanced_tools present
    timeout: 30

enhanced_tools:
  my_api_getThing:
    name: my_api_getThing
    description: "Get thing by ID"
    api_name: my_api
    operation_id: getThing
    path: /things/{id}
    method: GET
    parameters:
      - name: api_key
        param_type: header
        required: true
        source: server      # Auto-filled from env
        env_var: MY_API_KEY
      - name: id
        param_type: path
        required: true
        source: user        # Exposed in tool schema
    auth_spec:
      auth_type: api_key
      api_key:
        location: header
        name: X-API-Key
```

### Web Service Config (config.toml)
```toml
[server]
host = "0.0.0.0"
port = 8001
log_level = "info"

[oidc]
provider = "kanidm"
issuer_url = "https://auth.example.com"
client_id = "aether-web"
client_secret = "secret"
redirect_url = "https://aether.example.com/auth/callback"

[session]
secret_key = "long-random-string"
cookie_name = "aether_web_session"
max_age = 28800

[dev]
local_dev_mode = false  # Set true to bypass OIDC
```

### Environment Variables
Load from `.env` file (see `.env.example` for examples):
```bash
# Common patterns
EXAMPLE_API_KEY=xxx              # Auto-detected by CLI
EXAMPLE_TOKEN=yyy                # Referenced as ${EXAMPLE_TOKEN}
AETHER_LOG_LEVEL=debug
```

## Development Workflow

### Adding a New API

1. **Obtain OpenAPI spec** (YAML or JSON)

2. **Generate config using CLI**:
   ```bash
   cargo build --release --bin aether-cli
   ./target/release/aether-cli generate-config \
     --input my-api-openapi.yaml \
     --output configs/my-api/config.yaml \
     --api-name my-api \
     --base-url "https://api.example.com"
   ```

3. **Set environment variables** for server-managed params (check generated config for `env_var` fields; a `server` parameter without an `env_var` is skipped with a WARN on every call — wire it, or make it a `${VAR}` default)

4. **Test with multi-config mode**:
   ```bash
   ./target/release/aether --multi-config --configs-dir configs
   ```

5. **Verify tools are exposed**: Use MCP client (e.g., Claude Desktop) or test with `/api/list` endpoint

### Modifying Core Types

When changing types in `aether-core`:
1. Ensure backward compatibility with existing configs
2. Update all dependent crates (config, api, auth, mcp)
3. Run `cargo test` across workspace
4. Update examples in `examples/configs/`

### Adding Authentication Support

1. Add new auth type to `aether-auth/src/lib.rs`
2. Update `AuthSpec` enum in `aether-core`
3. Implement authentication in `aether-auth::apply_auth()`
4. Update config schema and examples
5. Test with real API requiring that auth method

### MCP Endpoint Auth (OAuth 2.1 / OIDC, `mcp_auth`)

Bearer tokens on the MCP endpoints are validated locally against the issuer's
JWKS (PEP `ResourceServerClient`). The discovery document and JWKS are fetched
at startup (bounded, never blocking boot on an IdP outage), shared process-wide
per issuer, and re-warmed just past PEP's 1 h cache expiry — a slow identity
provider therefore never lands its round-trip latency on a user request. Every
IdP fetch PEP makes is bounded by its default client (5 s connect / 15 s total).
Every IdP round-trip aether makes itself — the web login's discovery, PKCE code
exchange and userinfo fetch, and the OAuth facade's token proxy — rides one
bounded client (`aether_auth::idp_http_client`, the same 5 s / 15 s budgets), so
the hang class cannot re-enter through a bare `reqwest::Client::new()`.
An OAuth facade whose issuer discovery fails at boot is not abandoned: it is
re-attempted in the background (5 s, doubling, capped at 5 min) and served the
moment it builds, so an IdP blip at the restart instant never costs an API its
OAuth facade until the next restart.

Responses a client must distinguish:

- `401` + `WWW-Authenticate` — the request is not authorized. The challenge
  carries `error="invalid_token"` (RFC 6750 §3) ONLY when the bearer itself is
  dead — expired, revoked or swept at the issuer, malformed, or absent — the
  machine-readable "obtain a fresh token and retry once" signal for a client
  that holds a credential provider (the re-mint-on-401 contract). A 401
  without the code is not a dead bearer (an authorization denial, or a header
  format fault): a client must not mint on it. aether itself never re-mints
  the caller's bearer — the request path forwards it verbatim.
- `503` `{"error":"auth_degraded"}` + `Retry-After` — the issuer could not be
  reached; the token was never judged. Retry later; do NOT start an auth flow.
- `503` `{"error":"oauth_facade_unavailable"}` + `Retry-After` — on the OAuth
  facade routes (`/authorize`, `/token`, `/.well-known/oauth-authorization-server`):
  OIDC is configured but the facade has not built yet. Retry later. A `404`
  there means the API has no OIDC config at all.
- `413` / `400` + a JSON-RPC error envelope on the message routes (`/message`,
  `/messages`, `/sse` POST, and their `/{api}` and `/{instance}` spellings) —
  the fail-loud size contract. The request body was over `max_body_bytes`
  (413), arrived shorter than its Content-Length or could not be read whole
  (400 — a truncation in transport), or is not a JSON-RPC message (400). The
  envelope's `error.data` carries `received_bytes`, `declared_content_length`
  and `limit_bytes`; the message names the size AND the limit in prose. The
  call was never executed. A large body can no longer vanish and reappear as
  a misleading `Required body parameter '<first>' not provided`.
- `200` + JSON-RPC error `EMPTY ARGUMENTS: …` — a `tools/call` arrived with an
  EMPTY arguments map for a tool that requires arguments. Reported as exactly
  that (tool, key count, bytes of params received, required names) instead of
  the missing-field symptom; nothing was built or sent. If the caller composed
  arguments, they were dropped before the bridge — client or transport, not
  here. The same contract guards the upstream leg: a JSON body over
  `max_body_bytes` is refused before it is sent, size and limit named.

Both legs of the size contract share one knob, `max_body_bytes` (default
1 MiB — a safety bound, not a transport threshold: a size-ladder probe through
the bridge found no deterministic limit, 46 KB creates land, and the observed
drops were a transient window, which the EMPTY ARGUMENTS leg reports loud);
the OpenAPI upload, config, OAuth and health routes are not guarded by it.

## Testing

### Manual Testing
```bash
# Test MCP health endpoint
curl http://127.0.0.1:8000/health

# List configured APIs (multi-config mode)
curl http://127.0.0.1:8000/api/list

# Upload new API via admin API
curl -X POST http://127.0.0.1:8000/api/upload-openapi \
  -H "Content-Type: application/json" \
  -d '{"api_name":"test","base_url":"https://api.example.com","openapi_content":"..."}'
```

### Stdio Mode Testing
For testing with MCP clients like Claude Desktop:
```bash
# Run in stdio mode (logs go to stderr)
./target/release/aether --config config.yaml --stdio --log-level debug 2>aether.log
```

## Important Notes

### Multi-Config vs Single-Config
- **Multi-config**: Directory-based, dynamic API loading, HTTP/SSE only, production-ready
- **Single-config**: One YAML file, supports stdio or HTTP/SSE, simpler for development

### Stdio Transport Limitations
- Logs MUST go to stderr (stdout reserved for JSON-RPC)
- Not compatible with multi-config mode
- Used by MCP clients (Claude Desktop, etc.)

### Enhanced Tools Priority
When both `openapi_spec` and `enhanced_tools` are present, server prefers `enhanced_tools` for performance. Use CLI to generate enhanced tools from OpenAPI specs.

### Environment Variable Substitution
Variables like `${EXAMPLE_TOKEN}` in config are resolved at runtime from environment. CLI detects these patterns and marks parameters as `source: server`.

## History Scrub Guard (mandatory)

This is a public opensource repository. The scrub law: history must stay byte-clean — file contents AND commit messages. Never commit internal hostnames, references to the platform's operating company, or secrets. Internal deployment config lives in the deploy infra, never here; examples use `example.com` placeholders only. A scrub regression means history rewrite, which is a one-way door.

`scripts/scrub-guard.sh` enforces this going forward:

- `scripts/scrub-guard.sh msg <file>` — scans one commit message (the `commit-msg` hook entry point).
- `scripts/scrub-guard.sh range <base> <head>` — scans every commit in the range: messages plus every blob those commits introduce. CI runs this on every push and pull request (`.github/workflows/scrub-guard.yml`) — the enforced layer.
- `scripts/scrub-guard.sh full` — full audit over all refs (all messages + all blobs). Run before releases and after any history operation. Exits non-zero on ANY finding; findings must be zero before a release tag.

The hook is not automatic on fresh clones — install it once per clone:

```bash
scripts/install-hooks.sh   # sets git config core.hooksPath=hooks (local config)
```

CI is the enforced layer; the hook protects you before the push. The deny list (internal hostname suffixes, operating-company references, well-known secret shapes) is assembled from fragments inside the script so the guard never becomes a finding of its own audit — do not inline those literals anywhere in this repository, including in scripts that scan for them.
