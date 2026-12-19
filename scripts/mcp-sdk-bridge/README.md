# Tentacle MCP SDK bridge

Replacement for the retired MCP-Learner `mcp_proxy.js`: an MCP call through the **official
`@modelcontextprotocol/sdk` (1.32.3)**, not a hand-rolled JSON-RPC client and not Learner.

- Run `npm ci` in this directory first (Node 22).
- Invocation contract (same seam as the old ProcessTool path):
  `node mcp_sdk_proxy.js <toolName> <paramsJson> <ci144Json>`
  where `<ci144Json>` carries `mcp_name` and `mcp_server` from the plugin manifest sidecar.
- The script starts the MCP server over stdio, `initialize`, `callTool`, maps `isError`
  to a non-zero exit, else prints `{"ok":true,"data":<MCP result>}`.
- ProcessTool now looks up `<manifest.name>.manifest.json` **in the plugin directory**
  (not beside the executable), so the bridge can live here while manifests stay in a
  plugin dir. `MANIFEST` `integrity.hash` must be SHA-256 of this script.
- Environment is inherited (e.g. an API key can be supplied to Tentacle); nothing here
  reads/stores secrets.
- Tested 2026-12-19: `@modelcontextprotocol/server-filesystem@2.5.0`, `read_text_file`
  succeeded through Tentacle; missing path returned isError → top-level `ok:false`.
  Not yet wired to Tuck-gated Anaphase (permission requires an explicit access rule).

## Live fixtures added (2026-12-19)

- `fixtures/fs-mcp.{read_text_file,list_directory,list_allowed_directories}.manifest.json`
  expose only 3 **read-only** filesystem tools, allowed root `fixtures/mcp_files/`.
- Their `ci144.mcp_server.args` point to this directory's installed
  `@modelcontextprotocol/server-filesystem@2.5.0` dist entrypoint + the allowed root.
- `~/.helix/tuck/access_rules.json` has explicit allow rules for these three names
  (scope `anaphase`). No blanket allow, no write/delete tools exposed.
