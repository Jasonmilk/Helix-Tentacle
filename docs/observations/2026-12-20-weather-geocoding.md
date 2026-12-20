# 2026-12-20 · weather 工具定位错误（Shekpai, China）

## 现象
用户问广州天气，工具返回 weather.city = "Shekpai, China"，不是广州。

## 根因（实测）
wttr.in 对含糊地名（`广州` 或 `Guangzhou`）会按调用者出口 IP 回退到别的地点。
- `https://wttr.in/广州?format=j1` → nearest_area Shekpai, China
- `https://wttr.in/Guangzhou?format=j1` → Shekpai, China
- `https://wttr.in/Guangzhou,China?format=j1` → Guangzhou, China
所以不能把 wttr 返回的 nearest_area 当作“用户要的城市”；旧 fixture 没有验证。

## 修复
- 先经 Open-Meteo Geocoding（免 key）：`geocoding-api.open-meteo.com/v1/search?name=<city>`；
  无结果返回 `{ok:false,error:"city not found: ..."}`，不返回一个“像样的”错城市。
- 再用 geocoder 的 lat/lon 调 `wttr.in/<lat>,<lon>?format=j1`；输出 city 用 geocoder 的 canonical
  `name, admin1, country`，并附 `resolved_area`。
- `fixtures/weather.manifest.json` description 与 integrity hash 同步更新。

## 验证
- node weather.js `{city:"广州"}` → city 广州, 广东, 中国; now 10C, today max 12/min6。
- 经 Anaphase → Tentacle 实跑 prompt：`请用 weather 工具查广州今天的天气...` →
  tool/call args `{"city":"广州"}`、result ok=true city 广州；回复 10°C。
- 不存在城市 `不存在的城市xyz` → ok:false city not found（不再给 IP 默认城市）。

## 后续（同日）：汕头仍 not found

Open-Meteo 对「汕头」直查返回 0 条（`汕头市` 有），所以 city 原文不带「市」时失败。
补：中文 city 若直查空，再试加「市」；带 市/县/区/旗/盟 的也试去后缀。
并去掉 `resolved_area`（wttr 坐标 nearest 对汕头给 Changxiacun，虽在汕头但会误导模型）。
验证：汕头 → `汕头市, 广东, 中国`，15°C（最高16/最低9）；汕头市同上；广州仍正确。
