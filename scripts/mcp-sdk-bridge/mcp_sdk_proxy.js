#!/usr/bin/env node
// Tentacle process-plugin bridge using the official MCP TypeScript SDK.
// argv: toolName paramsJson ci144Json   (the same seam as the retired MCP-Learner proxy)
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
const [,, toolName, paramsJson, serverConfigJson] = process.argv;
function finish(o, code) { (code === 0 ? console.log : console.error)(JSON.stringify(o)); process.exit(code); }
try {
  const args = JSON.parse(paramsJson || '{}');
  const cfg = JSON.parse(serverConfigJson || '{}');
  const srv = cfg.mcp_server;
  if (!srv || !srv.command) finish({ok:false,error:'mcp_server config missing (ci144.mcp_server)'},1);
  const name = cfg.mcp_name || String(toolName || '').split('.').pop();
  const transport = new StdioClientTransport({ command: srv.command, args: srv.args || [], env: { ...process.env }, stderr: 'pipe' });
  const client = new Client({ name: 'helix-tentacle-mcp-sdk-bridge', version: '0.1.0' }, { capabilities: {} });
  const timer = setTimeout(() => finish({ok:false,error:'MCP SDK bridge timeout 45000ms'},1), 45000);
  await client.connect(transport);
  const result = await client.callTool({ name, arguments: args });
  clearTimeout(timer);
  if (result && result.isError) finish({ok:false,error:'MCP tool returned isError: ' + JSON.stringify(result).slice(0,1000)},1);
  finish({ok:true,data:result},0);
} catch (e) {
  finish({ok:false,error:String(e && e.stack || e)},1);
}
