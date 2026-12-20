#!/usr/bin/env node
// weather: current + today conditions via wttr.in JSON (free, zero-key,
// deterministic). Output is trimmed to the minimum the LLM needs — full
// j1 payload is huge and would waste tokens (按需获取, 极致节能).
// Safety: fixed endpoint + URL-encoded city only; whitelist-validated
// (letters, digits, CJK, spaces, comma, dot, hyphen), never executed.
const { execFileSync } = require('child_process');
let input = {};
try { input = JSON.parse(process.argv[3] || '{}'); } catch (_) { input = {}; }
const city = String(input.city || input.q || '').trim();
if (!city || city.length > 60 || !/^[A-Za-z0-9\u4e00-\u9fa5\s,.\-]+$/.test(city)) {
  console.log(JSON.stringify({ ok: false, error: 'city not allowed' }));
  process.exit(0);
}
/* 2026-12-20: wttr.in resolves an ambiguous name like "广州"/"Guangzhou" by the
 * caller's IP and quietly returns a different place (measured: Shekpai, China).
 * Geocode first; weather is fetched by explicit coordinates. If the geocoder
 * cannot name a place we return an error — never a plausible-looking IP default. */
const curl = (url) => execFileSync('curl', ['-sL', '--max-time', '20', '-A', 'curl/8', url]).toString();
let geo;
try {
  const variants = [city];
  if (/^[\u4e00-\u9fa5]+$/.test(city)) {
    if (/[市县区旗盟]$/.test(city)) variants.push(city.replace(/[市县区旗盟]$/, ''));
    else variants.push(city + '市');
  }
  for (const name of variants) {
    const g = JSON.parse(curl('https://geocoding-api.open-meteo.com/v1/search?name=' + encodeURIComponent(name) + '&count=1&language=zh&format=json'));
    geo = g.results && g.results[0];
    if (geo) break;
  }
} catch (e) {
  console.log(JSON.stringify({ ok: false, error: 'weather geocoding unavailable: ' + String(e.message || e) }));
  process.exit(0);
}
if (!geo) {
  console.log(JSON.stringify({ ok: false, error: 'city not found: ' + city }));
  process.exit(0);
}
const url = 'https://wttr.in/' + String(geo.latitude) + ',' + String(geo.longitude) + '?format=j1';
try {
  const raw = curl(url);
  const j = JSON.parse(raw);
  const cc = j.current_condition && j.current_condition[0];
  if (!cc) {
    console.log(JSON.stringify({ ok: true, note: 'no observation for city (name may be wrong)' }));
    process.exit(0);
  }
  const area = j.nearest_area && j.nearest_area[0];
  const today = j.weather && j.weather[0];
  const desc = (v) => (v && v[0] && v[0].value) || 'unknown';
  const place = [geo.name, geo.admin1, geo.country].filter(Boolean).join(', ');
  const resolved = area ? [area.areaName && area.areaName[0] && area.areaName[0].value, area.country && area.country[0] && area.country[0].value].filter(Boolean).join(', ') : '';
  const out = {
    ok: true,
    weather: {
      city: place,
      obs: cc.localObsDateTime || '',
      now: {
        t: cc.temp_C + 'C',
        feel: cc.FeelsLikeC + 'C',
        desc: desc(cc.weatherDesc),
        hum: cc.humidity + '%',
        wind: cc.windspeedKmph + 'km/h'
      },
      today: today ? {
        max: today.maxtempC + 'C',
        min: today.mintempC + 'C',
        desc: desc(today.hourly && today.hourly[Math.min(5, today.hourly.length - 1)].weatherDesc)
      } : null
    }
  };
  console.log(JSON.stringify(out));
} catch (e) {
  console.log(JSON.stringify({ ok: false, error: 'weather service unavailable: ' + String(e.message || e) }));
}
