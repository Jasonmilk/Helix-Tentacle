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
- **Sandbox security**: integrity verification / runtime isolation / automatic redaction / orphan-sandbox defense; a single default-deny permission gate now covers supported execution paths (Security-1), while `network` allowlists/resource quotas and Critical consensus/caller auth remain **OPEN** (SD-03 not fully closed / SD-05 OPEN; trust-layer is explicit opt-in and does **not** enforce `permissions`)
- **Optional consensus**: dynamic consensus adaptation (Standalone terminal confirm / Helix CAP / MCP callback)

## Branches

| Branch | Content | Status |
|---|---|---|
| **`rs`** (current) | Rust rebuild, governed by phyt-DNA methodology | **P6 ecosystem integration in progress (M1.5 grpc+fixture done; unified runtime loader + Security-1 permission gate + CLI-1 controlled CLI 2026-12-30)** (199 tests passing) |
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
| Credential label flow | ✅ | `identity_labels` unified across three transports; plaintext credentials never in Tentacle memory (Tuck physical edge injection) |
| Progressive foraging | ✅ | `ForagingEvaluator` pure-statistical information-gain evaluation (0 tokens), multi-dimensional stop conditions, Chinese 2-Gram tokenization |
| Seen-entropy bloom filter | ✅ | optional `bloom` feature, interfaces with Callosum, no duplicate collection across sessions |
| WASM sandbox | ✅ | wasmtime v26 + epoch_deadline timeout + WASI preview1 (stdout capture + filesystem permissions) |
| JS coroutine sandbox | ✅ | rquickjs + worker pool (bound to CPU core count) + cooperative interruption + memory limits |
| Plugin hot-plug | ✅ | optional `hot-reload` feature (disabled by default), filesystem monitoring, index real-time update |
| Dynamic consensus adaptation | ✅ | Standalone terminal confirm / Helix CAP / MCP callback three modes |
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

- **Single permission gate (Security-1, 2026-12-30)**: `tentacle_core::permission::PermissionGate` is the only permission decision point; stdio, HTTP (`/execute` + `/execute_stream`), gRPC (`ExecuteTool` + `ExecuteToolStream`), MCP `tools/call`, `RuntimeLoader`, `PluginLoader`, built-in tools and sandbox library entries all consult it. On supported `unified-runtime` paths, unforced declarations are denied by name and before side effects: `network` (allowlist belongs to Security-2), `execute:true`, `max_memory_mb`/`max_cpu_time_ms` (quota wiring belongs to Security-2), and `filesystem` outside WASM; WASM `filesystem` keeps its existing preopen enforcement; empty-permission pure computation stays allowed. Malformed permission entries and empty-name manifests are rejected at load/registration; `PermissionDenied` maps to HTTP 403 JSON `code=PERMISSION_DENIED`, gRPC `Code::PermissionDenied`, MCP JSON-RPC error `-32003` with `data.code=PERMISSION_DENIED`, and stdio `permission denied:`.
- **Trust-layer boundary (unchanged by ADR-0002, restated in ADR-0003)**: trust-layer members are static operator opt-in; their manifest `permissions` are **not checked or enforced** (the gate receipt is explicitly `permissions_enforced=false`, and a member is not a sandbox). `targeted_scraper` (`NativeHttp`) is denied before any network access in Security-1 until the Security-2 allowlist lands.
- **No silent fallback**: unified runtime unavailable / load failure / execution failure returns a named error (`runtime_unavailable`, `runtime_load_failed`, `runtime_js_sandbox`, …) and never retries through `ProcessTool`/Node. Trust-layer routing is decided statically before loading, not after a loader failure.
- **Current fixture dispositions**: `calc`, `numbers`, `rate` are sandbox-JS plugins (`calc` is pure-JS arithmetic, no `python3`); `weather`, `web_search`, `fs-mcp.*` remain legacy Node scripts — discoverable/indexed, **named reject by default** (opt-in via `--trust-layer <name>` only).
- **Controlled CLI (CLI-1, 2026-12-30, ADR-0004 Active)**: an operator-only `--cli-config <PATH>` flag registers a `trust-layer` `ControlledCliTool` (`route=trust-layer`, `permissions_enforced=false`, `non_sandbox=true`). It is **off by default** — no environment variable, manifest, request parameter or loader failure can enable/fallback to it; invalid config or tool-name conflict fails closed at startup (`exit(1)`) before serving. It enforces a static command allowlist (absolute executable `program`, shell/proxy basenames forbidden; whole-token argv templates, never a shell), structured requests `{"command":"<alias>","args":{...}}` with unknown fields (`cwd`/`env`/`shell`/…) and invalid argv denied by name before spawn, fixed `cwd` in the configured `workspace_root` with `path_params` escape/symlink rejection, env allowlist via `env_clear`, timeout + combined stdout/stderr byte cap, structured `ToolOutput` (exit code, stdout, stderr, duration, trust-layer markers), and one JSON audit line per call on stderr (`[controlled-cli] audit ...`, sensitive param names redacted, env values never logged). It is **not a sandbox** and does **not** enforce manifest `permissions`; it does not close SD-03 or SD-05.
- **SD-03 / SD-05 remain OPEN**: Security-1 (SD-03 option C Phase 1) only closes the single permission gate/default-deny/transport consistency slice; full `network` allowlists, resource-quota wiring and WASM filesystem path hardening (Security-2), Critical consensus and Tuck caller authentication (SD-05) are not implemented. CLI-1 delivers only the trust-layer controlled CLI (accepted, ADR-0004 Active), not Security-2/SD-05. The trust layer ignores `permissions`; `fs-mcp.*` still declares `execute:false`/read-only filesystem while its legacy Node bridge only runs when explicitly trusted.
- See `docs/decisions/ADR-0002-unified-plugin-runtime-and-trust-layer.md`, `docs/decisions/ADR-0003-permission-gate-default-deny-and-trust-layer-boundary.md`, `docs/decisions/ADR-0004-controlled-cli-trust-layer-boundary.md` and `docs/spec/safety.md`.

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
4. **Dynamic consensus adaptation layer**: Standalone/Helix/MCP three modes; standalone mode returns no 503 ✅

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

# HTTP mode
./target/release/tentacle --transport http --port 3000
# endpoints: GET /v1/manifest, GET /metrics, POST /v1/tools/{name}/execute

# specify plugin directory
./target/release/tentacle --transport stdio --plugins-dir ./fixtures

# legacy Node/external executable fixtures are named-rejected by default;
# opt in explicitly (audited; not a sandbox — SD-03/SD-05 OPEN):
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
