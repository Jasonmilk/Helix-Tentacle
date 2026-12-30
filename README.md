# Helix-Tentacle — Universal Tactical Weapon System (Rust)

> **rs branch** ｜ **Apache 2.0** ｜ **governed by phyt-DNA methodology v1.0**
> **Nature**: independent, self-describing (Manifest), multi-transport general-purpose tool execution engine (stateless pure version)
> **Current stage**: P5 ✅ complete (performance optimization + resource limits + observability + STDIO transport), P6 ⏳ in preview (full ecosystem component integration + CI-144 v2.0 wiring + production deployment)

> **中文版 (Chinese Version)**: [README.zh-CN.md](./README.zh-CN.md)

## Positioning

Tentacle is a "blade" — independent, composable, self-describing (Manifest). It receives standardized invocation requests, executes tools in a secure sandbox, returns structured results, then forgets everything. **Tentacle is not Helix's hands; it is the public armory of the entire AI Agent community.**

- **Generic**: bound to no agent framework; serves all callers equally over HTTP/MCP/gRPC/STDIO
- **Minimal**: <2MB memory at startup; tools loaded on demand, burned after use
- **Self-describing**: every tool carries a complete Manifest (declaration separated from executor, SHA-256 cryptographically bound)
- **Identity flow**: credential label flow (`identity_label`); no plaintext credential stored
- **Progressive foraging**: information-gain evaluator + seen-entropy bloom filter; stops at information saturation
- **Sandbox security**: integrity verification / runtime isolation / automatic redaction / orphan-sandbox defense; a single default-deny permission gate covers supported execution paths (Security-1), and supported paths now truly enforce network allowlist (NativeHttp), WASM preopen filesystem and WASM/JS memory/CPU limits (Security-2 ADR-0005 Active, 2026-12-30), and SD-05 adds a unified Critical human out-of-band approval gate, persistent global freeze, and per-caller auth for HTTP/gRPC (ADR-0007 Active, 2026-12-30). SD-03 was signed off FIXED under Option C on 2026-12-30 for supported paths (trust-layer/CLI excluded; no OS sandbox; no malicious-manifest protection); SD-05 first version uses a local operator TTY model with explicit boundaries (no network approval API, no force-kill of running tools, stdio/MCP-stdio stay local-parent trust); trust-layer is explicit opt-in and does **not** enforce `permissions`
- **Critical human approval (SD-05)**: local operator TTY (`tentacle-operator`) out-of-band approve/deny for Critical tools, persistent global freeze, single-use approval handles (ADR-0007 Active); no auto-approve path or network approval endpoint

## Branches

| Branch | Content | Status |
|---|---|---|
| **`rs`** (current) | Rust rebuild, governed by phyt-DNA methodology | **P6 ecosystem integration in progress (M1.5 grpc+fixture done; unified runtime loader + Security-1 permission gate + CLI-1 controlled CLI + Security-2 capability enforcement ADR-0005 Active 2026-12-30 + SD-05 Critical approval/caller auth/freeze ADR-0007 Active 2026-12-30)** (245 tests passing) |
| **`main`** | early Python version | **kept as philosophical history reference** (history never deleted, loaded on demand) |

## Stage Overview

| Stage | Content | Status | Tests |
|---|---|---|---|
| P0 | early Python version (philosophy reference) | ✅ history | - |
| P1 | Rust rebuild: core skeleton + HTTP transport | ✅ 2026-08-28 | 37 tests |
| P2 | foraging + sandbox (all four fixes delivered) | ✅ 2026-08-29 | 51 tests |
| P3 | tool integration + WASI refinement + worker pool + first built-in tool | ✅ 2026-08-29 | 72 tests |
| **P4** | **ecosystem alignment + gRPC/MCP transports + plugin hot-plug** | **✅ 2026-08-29** | **76+ tests** |
| **P5** | **performance optimization + resource limits + observability + STDIO transport** | **✅ 2026-08-30** | **153 tests** |
| P6 | full ecosystem component integration + CI-144 v2.0 wiring + production deployment | ⏳ in preview | - |

## Transport Support

| Transport | Status | Endpoints | Use cases |
|---|---|---|---|
| **HTTP/REST + SSE** | ✅ done | `GET /v1/manifest`, `GET /v1/tools/{name}/manifest`, `POST /v1/tools/{name}/execute`, `POST /v1/tools/{name}/execute_stream` | any HTTP client, remote deployment, cloud services |
| **gRPC** | ✅ done | `ListManifests`, `GetManifest`, `ExecuteTool`, `ExecuteStream` | Anaphase-Helix internal ecosystem, high-performance binary communication |
| **MCP** | ✅ done | `tools/list`, `tools/call` (JSON-RPC 2.0 over stdio/HTTP/SSE) | MCP clients: Claude Desktop, Codex, etc. |
| **STDIO** | ✅ done | zero-config local use (`echo '{"tool":"...","params":{}}' \| tentacle`) | debugging, script integration, minimal deployment, MCP compatibility |

## Core Capabilities

| Capability | Status | Description |
|---|---|---|
| Tool Manifest | ✅ | declaration separated from executor, SHA-256 integrity verification, progressive disclosure index |
| Credential label flow | ✅ | `identity_labels` unified across three transports; plaintext upstream business credentials never in Tentacle memory (Tuck physical edge injection); separate HTTP/gRPC caller-auth keys are verified in memory and persisted only as SHA-256 (ADR-0007) |
| Progressive foraging | ✅ | `ForagingEvaluator` pure-statistical information-gain evaluation (0 tokens), multi-dimensional stop conditions, Chinese 2-Gram tokenization |
| Seen-entropy bloom filter | ✅ | optional `bloom` feature, interfaces with Callosum, no duplicate collection across sessions |
| WASM sandbox | ✅ | wasmtime v26 + epoch_deadline timeout + WASI preview1 (stdout capture + preopen canonicalized/validated filesystem; manifest memory/CPU limits enforced) |
| JS coroutine sandbox | ✅ | rquickjs + worker pool (bound to CPU core count) + cooperative interruption + per-task manifest memory/CPU limits |
| Plugin hot-plug | ✅ | optional `hot-reload` feature (disabled by default), filesystem monitoring, index real-time update |
| Critical human out-of-band approval (SD-05) | ✅ | Local operator TTY (`tentacle-operator`) approve/deny; AllowedOnce single-use handles; persistent freeze; HTTP/gRPC per-caller keyring (ADR-0007); no network approval API or auto-approve |
| Full-transport integration tests | ✅ | 11 end-to-end tests, cross-transport consistency verification for HTTP/gRPC/MCP |
| Performance benchmarks | ✅ | criterion framework, latency/throughput/concurrency benchmarks for core/HTTP/gRPC/MCP transports |
| Unified resource limits | ✅ | ResourceLimiter trait, five-dimension quotas (memory/CPU/FD/timeout/output), WASM/JS sandbox integration |
| Observability | ✅ | MetricsCollector trait + InMemoryMetrics, Prometheus /metrics endpoint, automatic metric recording per tool execution |

## Plugin Execution Runtime & Explicit Trust Layer (2026-12-30)

The main `tentacle` binary now wires in `tentacle-tools::RuntimeLoader` once at startup; stdio, HTTP and gRPC all execute the same loaded `ToolRegistry` (no per-transport bypass):

| Plugin kind | Default path | Notes |
|---|---|---|
| `.wasm` | Unified runtime: `WasmTool` + `WasmSandbox` (`route=unified-runtime runtime=wasm`) | Integrity checked before load; sandbox unavailable/load failure → named reject, never process fallback |
| Sandbox-dialect `.js` | Unified runtime: `RuntimeJsTool` + `JsSandbox` (`route=unified-runtime runtime=js-sandbox`) | Params injected as `__tentacle_params__`; script returns JSON; works in-process, no Node |
| Legacy Node/CommonJS `.js` or other external executable | **Named reject by default** (`runtime_rejected`, reason `legacy_node_script` / `unsupported_executable_extension`) | Manifest stays discoverable/indexed; never spawned |
| Same legacy tool explicitly listed via `--trust-layer <TOOL>` (repeatable, default empty) | Explicit trust layer: `TrustedProcessTool` (`route=trust-layer`) | Startup logs members/reason (`trust-layer 成员 tool=... reason=...`), execution logs `[trust-layer] execute ... permission_enforced=false non_sandbox=true`; **not a sandbox** and does not enforce `permissions` |

- **Single permission gate (Security-1, 2026-12-30)**: `tentacle_core::permission::PermissionGate` is the only permission decision point; stdio, HTTP (`/execute` + `/execute_stream`), gRPC (`ExecuteTool` + `ExecuteToolStream`), MCP `tools/call`, `RuntimeLoader`, `PluginLoader`, built-in tools and sandbox library entries all consult it. On supported paths, unforced declarations are denied by name and before side effects; empty-permission pure computation stays allowed. Malformed permission entries and empty-name manifests are rejected at load/registration; `PermissionDenied` maps to HTTP 403 JSON `code=PERMISSION_DENIED`, gRPC `Code::PermissionDenied`, MCP JSON-RPC error `-32003` with `data.code=PERMISSION_DENIED`, and stdio `permission denied:`.
- **Capability enforcement (Security-2, 2026-12-30, ADR-0005 Active)**: supported paths now truly enforce declared capabilities: (1) `NativeHttp` (`targeted_scraper`) requires a non-empty valid `permissions.network` allowlist (exact DNS names, `*.suffix` with >=2 labels, IPv4/IPv6 literals; scheme/path/port/userinfo/`*` rejected), pre-validates all URLs before any send, disables environment proxies, re-checks allowlist before DNS resolution and filters resolved addresses (ordinary hostnames only public global unicast; `localhost`/`*.localhost` entries only loopback; private addresses only via explicit IP literal entries — blocks DNS rebinding), and allows at most 5 same-origin redirect hops with per-hop validation; errors are named `PermissionDenied`; `filesystem`/`execute`/resources on NativeHttp remain rejected. (2) WASM `filesystem` entries are validated (absolute, no `..`/control chars) and preopen roots are canonicalized/rejected if non-dir/symlink/nonexistent; guest `path_open` traversal via `..`/absolute/symlink/dangling links is blocked; non-WASM `filesystem` still rejected. (3) WASM/JS `max_memory_mb` and `max_cpu_time_ms` are enforced by the runtime (WASM StoreLimits + epoch deadline; QuickJS per-task heap limit + cooperative interrupt with distinct CPU/timeout causes), fail with named `resource_limit_exceeded[resource=memory limit_mb=...]` / `[resource=cpu_time limit_ms=...]` (`ExecutionFailed`), and remain recoverable for subsequent calls; invalid 0/overflow declarations are named-rejected at load; Library/non-supported fields stay denied. HTTP unary and `/execute_stream` share the same `execute_authorized` path and return 500 JSON with the same named error text for non-permission failures; `PermissionDenied` mappings are unchanged. See `docs/decisions/ADR-0005-capability-enforcement-network-filesystem-resources.md`.
- **Trust-layer boundary (unchanged by ADR-0002, restated in ADR-0003)**: trust-layer members are static operator opt-in; their manifest `permissions` are **not checked or enforced** (the gate receipt is explicitly `permissions_enforced=false`, and a member is not a sandbox). `targeted_scraper` (`NativeHttp`) is allowed only with a valid non-empty allowlist and is enforced by the controlled HTTP client (Security-2); empty/invalid declarations are denied before any network access.
- **No silent fallback**: unified runtime unavailable / load failure / execution failure returns a named error (`runtime_unavailable`, `runtime_load_failed`, `runtime_js_sandbox`, …) and never retries through `ProcessTool`/Node. Trust-layer routing is decided statically before loading, not after a loader failure.
- **Current fixture dispositions**: `calc`, `numbers`, `rate` are sandbox-JS plugins (`calc` is pure-JS arithmetic, no `python3`); `weather`, `web_search`, `fs-mcp.*` remain legacy Node scripts — discoverable/indexed, **named reject by default** (opt-in via `--trust-layer <name>` only).
- **Controlled CLI (CLI-1, 2026-12-30, ADR-0004 Active)**: an operator-only `--cli-config <PATH>` flag registers a `trust-layer` `ControlledCliTool` (`route=trust-layer`, `permissions_enforced=false`, `non_sandbox=true`). It is **off by default** — no environment variable, manifest, request parameter or loader failure can enable/fallback to it; invalid config or tool-name conflict fails closed at startup (`exit(1)`) before serving. It enforces a static command allowlist (absolute executable `program`, shell/proxy basenames forbidden; whole-token argv templates, never a shell), structured requests `{"command":"<alias>","args":{...}}` with unknown fields (`cwd`/`env`/`shell`/…) and invalid argv denied by name before spawn, fixed `cwd` in the configured `workspace_root` with `path_params` escape/symlink rejection, env allowlist via `env_clear`, timeout + combined stdout/stderr byte cap, structured `ToolOutput` (exit code, stdout, stderr, duration, trust-layer markers), and one JSON audit line per call on stderr (`[controlled-cli] audit ...`, sensitive param names redacted, env values never logged). It is **not a sandbox** and does **not** enforce manifest `permissions`; it does not close SD-03. SD-05's freeze and Critical approval gate still apply to it (ADR-0007).
- **E0 metadata IP literal hardening (2026-12-30, ADR-0006 Active)**: explicit IP literal allowlist entries can no longer allow link-local/cloud-metadata addresses (`169.254.0.0/16`, `fe80::/10`, `100.100.100.200`, `168.63.129.16`, `fd00:ec2::254`) — rejected at policy compile with `ip_literal_forbidden` and guarded again at runtime; loopback/RFC1918/other ULA explicit IP entries remain allowed. See `docs/decisions/ADR-0006-deny-link-local-and-metadata-ip-literals.md`.
- **Critical human out-of-band approval, caller auth and freeze (SD-05, 2026-12-30, ADR-0007 Active)**: unified gate order is freeze → permission gate → Critical approval → execution on stdio/HTTP/gRPC/MCP, unary/stream, and direct Tool calls. Effective Critical set = manifest `Critical` ∪ operator static `--critical-policy` (five narrow categories, at most 64, cannot downgrade manifest Critical). Approvals are persistent AllowedOnce ledgers under `--security-state-dir` (0700/0600; handle returned once and stored only as SHA-256; bound to tool + authenticated caller + canonical params fingerprint + expiry; TTL default 120000ms, pending queue limits; restart invalidates old pending/approved; consumption persisted before execution; no thread held waiting). The only approval root is local TTY `tentacle-operator --security-state-dir <DIR>` over a local 0600 Unix socket (`approve`/`deny`/`freeze`/`unfreeze`/`status`); there is no network approval endpoint (`POST /v1/freeze` is 404), and `--consensus` now exits 1; legacy `NoopConsensus` auto-approve is removed. `freeze` persists across restart, revokes pending/approved, and blocks all new executions (including trust-layer/controlled CLI) but does not kill already-running tools. HTTP/gRPC use `--caller-keys <PATH>` per-caller keys (`<key_id>.<secret>`, server stores SHA-256 only, scopes `execute`/`manifest:read`, revoked/expired checks); empty key table fails closed with 503/Unavailable `GATE_AUTH_UNAVAILABLE`. Approval handle carriers: HTTP/gRPC metadata `x-tentacle-approval-handle`, stdio top-level `approval_handle`, MCP `_meta.approvalHandle`. HTTP maps pending 428 `APPROVAL_PENDING`, denied/frozen 403, unavailable/state-corrupt 503; gRPC maps pending `FailedPrecondition`, denied/frozen `PermissionDenied`, unavailable `Unavailable`; MCP maps `-32004..-32008`; stdio returns machine-readable JSON codes. Honest boundaries: local OS operator console is the first-version proof (same-account local automation/physical compromise out of scope; socket is 0600 same-host, `tty`/`pid` self-reported); stdio/MCP-stdio are local-parent trust; no network MCP exists; trust-layer still does not enforce `permissions`; no Anaphase/Tuck client-key adaptation or CAP/MCP callback consensus in this scope; no OS sandbox. See `docs/decisions/ADR-0007-critical-approval-caller-auth-and-freeze.md`.
- **SD-03 FIXED under Option C (Accountable signed off 2026-12-30); SD-05 first version delivered**: Security-1 closes the single permission gate/default-deny/transport consistency slice; Security-2 (ADR-0005 Active) closes the supported-path network/filesystem/resource enforcement subset; SD-05 (ADR-0007 Active) delivers the unified Critical approval/caller-auth/freeze slice with boundaries above. SD-03 is **FIXED for supported paths** (Accountable signed off 2026-12-30; trust-layer/CLI excluded; no OS sandbox; unsupported capabilities stay named-rejected). This is not an OS sandbox; trust-layer (including CLI-1 controlled CLI, ADR-0004 Active) still ignores `permissions` and is explicitly not a sandbox, though freeze and Critical approval gate apply to it. All E2E use only local temp dirs/loopback ports and synthetic data; no real credentials, live systems or public-network tests.
- See `docs/decisions/ADR-0002-unified-plugin-runtime-and-trust-layer.md`, `docs/decisions/ADR-0003-permission-gate-default-deny-and-trust-layer-boundary.md`, `docs/decisions/ADR-0004-controlled-cli-trust-layer-boundary.md`, `docs/decisions/ADR-0005-capability-enforcement-network-filesystem-resources.md`, `docs/decisions/ADR-0006-deny-link-local-and-metadata-ip-literals.md`, `docs/decisions/ADR-0007-critical-approval-caller-auth-and-freeze.md` and `docs/spec/safety.md`.

## Ecosystem Alignment Chain

```
Helix-Mind ← Anaphase-Helix ← Helix-Tentacle
(memory/cognition)  (orchestration/execution)  (tools/weapons)
```

Tentacle aligns to Anaphase (gRPC contract + credential label flow + Helix consensus mode), Anaphase aligns to Mind (done). The alignment chain is a hard constraint of the rebuild.

**CI-144 v2.0 (PFP-xCF14 + SAP-xCF14)**: frozen; P6 wiring (4-byte fixed-offset PFP header, Modality/Risk-Level/Override-Flag).

## Four-Fix Hard Acceptance (ecosystem alignment)

1. **Credential label flow**: interfaces with Tuck; memory grep finds no plaintext Cookie/Token ✅
2. **Seen-entropy bloom filter**: interfaces with Callosum; no duplicate collection across sessions ✅
3. **Async coroutine sandbox**: ARM edge-side worker pool; 10 concurrent JS tools without OOM/CPU overload ✅
4. **Critical human out-of-band approval (SD-05)**: local operator TTY approve/deny + persistent freeze + per-caller HTTP/gRPC auth; no auto-approve path or network approval endpoint ✅

## Quick Start

```bash
# clone repository
git clone https://github.com/Jasonmilk/Helix-Tentacle.git
cd Helix-Tentacle
git checkout rs

# run tests
cargo test --workspace

# run full-transport integration tests
cargo test -p tentacle-integration-tests

# run performance benchmarks
cargo bench --package tentacle-benchmarks

# build the main binary (includes tentacle-tools RuntimeLoader + wasmtime/QuickJS runtimes)
cargo build --release

# build the tool-kit crate WITH optional features (forager / scraper / bloom):
#   bloom  = seen-entropy Bloom filter for the forager
#   scraper= HTTP client + targeted scraper + progressive foraging
#   runtime= wasm + js runtime loader (already enabled by the main `tentacle` binary)
cargo build --release -p tentacle-tools --features runtime,scraper,bloom

# STDIO mode (zero-config local use)
echo '{"tool":"mock","params":{"input":"test"}}' | ./target/release/tentacle

# HTTP mode (network entries require --caller-keys; empty key table fails closed)
./target/release/tentacle --transport http --port 3000 \
  --caller-keys ./caller-keys.json --security-state-dir ./security-state
# endpoints: GET /v1/manifest, GET /metrics, POST /v1/tools/{name}/execute
# Critical approval/deny/freeze is handled out-of-band by a real TTY operator:
./target/release/tentacle-operator --security-state-dir ./security-state

# specify plugin directory
./target/release/tentacle --transport stdio --plugins-dir ./fixtures

# legacy Node/external executable fixtures are named-rejected by default;
# opt in explicitly (audited; not a sandbox — trust-layer is excluded from SD-03, which is FIXED for supported paths; freeze/Critical gate still apply):
./target/release/tentacle --transport stdio --plugins-dir ./fixtures --trust-layer weather

# opt-in controlled CLI (trust-layer; off by default; not a sandbox; CLI-1):
./target/release/tentacle --transport stdio --cli-config ./cli-config.json
```

## Document Navigation

| Document | Path | Description |
|---|---|---|
| Vision index | `docs/VISION.md` | root index (atomic principles + navigation + ecosystem position) |
| Knowledge ontology (complete narrative) | `docs/SPEC.md` | "A Seed's Confession", the reason the project exists |
| Philosophy / architecture / contract / safety volumes | `docs/spec/` | 5 volumes of detailed specs |
| Immutable principles | `docs/DNA.md` | 8 axioms + self-growing process |
| AI collaboration rules + three-layer loading protocol | `docs/RNA.md` | PLAN.md must-read declaration + decision interception rule |
| Retired implementations | `docs/DEPRECATE.md` | retirement records incl. early Python implementation |
| Growth records | `docs/GROWTH.md` | last 3 entries, archive beyond |
| Current-stage navigation | `docs/PLAN.md` | current stage + next-stage preview only |
| Decision records | `docs/decisions/` | ADR-0001 onwards, no overwrite after Active |
| Engineering whitepaper v3.4 | `docs/vision/tentacle-whitepaper-v3.4.md` | complete architecture design |

## Methodology Governance

This project follows the **phyt-DNA methodology v1.0** (methodology anchor project: https://github.com/Jasonmilk/phyt-DNA):

- **N layer (narrative)**: VISION.md + SPEC.md + spec/ volumes
- **D layer (decisions)**: ADR series (Draft/Active two states, no overwrite after Active)
- **A layer (architecture)**: code + contracts (crates/ + proto/)
- **Document lifecycle**: PLAN ≤150 lines, GROWTH ≤3 entries, archives never deleted
- **Commit convention**: commit messages must include ADR association `(ADR-NNNN §Tx)`

---

*Helix-Tentacle (rs) Rust rebuild. Early Python version kept on the main branch as philosophical history reference. Apache 2.0.*
