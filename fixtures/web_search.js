#!/usr/bin/env node
// web_search: deterministic top-N web search via DuckDuckGo Lite HTML endpoint.
// Params arrive via argv: [node, web_search.js, tool, params_json, cfg].
// Safety: fixed endpoint + URL-encoded query only; results are extracted
// from the HTML with a whitelist regex, never executed.
const { execFileSync } = require('child_process');
let input = {};
try { input = JSON.parse(process.argv[3] || '{}'); } catch (_) { input = {}; }
const q = String(input.q || input.query || '').trim();
const max = Math.min(Number(input.max) || 5, 8);
if (!q || q.length > 200) {
  console.log(JSON.stringify({ ok: false, error: 'empty or too-long query' }));
  process.exit(0);
}
// Bing HTML returned unrelated b_algo results in live tests (2026-12-22).
// DDG lite's table markup is stable and worked for the same query.
const url = 'https://lite.duckduckgo.com/lite/?q=' + encodeURIComponent(q);
try {
  const html = execFileSync('curl', ['-sL', '--max-time', '15', '-A', 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_2)', url]).toString();
  // DDG lite: <a rel="nofollow" href="//duckduckgo.com/l/?uddg=..." class='result-link'>Title</a>
  const re = /<a[^>]*class=['"]result-link['"][^>]*>([\s\S]*?)<\/a>/g;
  const out = [];
  let m;
  while ((m = re.exec(html)) !== null && out.length < max) {
    const tag = m[0]; const hm = /href="([^"]+)"/.exec(tag); if (!hm) continue;
    let url = hm[1].replace(/&amp;/g, '&');
    try {
      const u = new URL(url.startsWith('//') ? 'https:' + url : url);
      const real = u.searchParams.get('uddg'); if (real) url = real;
    } catch (_) { /* keep the href as-is */ }
    const title = m[1].replace(/<[^>]+>/g, '').replace(/&amp;/g, '&').replace(/&#x27;/g, "'").trim();
    if (title) out.push({ title, url });
  }
  if (out.length === 0) {
    console.log(JSON.stringify({ ok: true, results: [], note: 'no results parsed (endpoint shape may have changed)' }));
  } else {
    console.log(JSON.stringify({ ok: true, results: out }));
  }
} catch (e) {
  console.log(JSON.stringify({ ok: false, error: String(e.message || e) }));
}
