# ADR-0006：显式 IP 字面量不适用于链路本地与云元数据地址（SD-05 E0）

- 状态：Active（2026-12-30，lead 验收通过）
- 日期：2026-12-30
- 范围：`helix-tentacle` / `tentacle-core::network::NetworkPolicy`
- 关系：补正 ADR-0005 的显式 IP 字面量允许规则；不修改、不覆写 ADR-0002/0003/0004/0005 正文与状态。

## 背景

Security-2（ADR-0005）规定：`permissions.network` allowlist 中的精确 IP 字面量条目允许访问该 IP（包含私有、loopback 与元数据地址），用于在阻断 hostname 解析到私网的同时允许操作者显式直连局域网服务。

该规则把云元数据/链路本地地址也纳入了“操作者显式写 IP 即可允许”。一旦 manifest 或策略误写、或被诱导写入 `169.254.169.254` 等地址，工具即可直接触达本机链路本地/云元数据控制面。这类地址不应存在“显式允许”的例外：它们不是普通私网服务，而是本机/云平台的凭据与控制面边界。

## 决策

在 `NetworkPolicy` 中将链路本地与云元数据地址定义为**无条件禁止的 IP 字面量**，任何 allowlist 条目、策略解析或运行时判定都不能放行：

1. 禁止集合（至少包含，按规范化 IP 判定，IPv4-mapped IPv6 先归一为 IPv4）：
   - IPv4 链路本地：`169.254.0.0/16`（含 `169.254.169.254` 等元数据端点）
   - IPv6 链路本地：`fe80::/10`
   - 阿里云元数据：`100.100.100.200`
   - Azure WireServer/元数据：`168.63.129.16`
   - AWS IPv6 IMDS：`fd00:ec2::254`
2. `NetworkPolicy::from_entries` 遇到上述条目立即返回具名错误 `ip_literal_forbidden[entry=...]`（fail-closed，策略/清单编译失败）。
3. `check_url_parts` 与 `filter_resolved_ips` 的 IP 字面量分支同样在任何 allowlist 匹配前检查 `is_link_local_or_metadata_ip` 并返回 `ip_literal_forbidden[host=...]`，作为运行时兜底。
4. 其它显式 IP 字面量规则保持不变：loopback（`127.0.0.0/8`、`::1`）、RFC1918 私网（`10/8`、`172.16/12`、`192.168/16`）、其它 ULA（如 `fd12::/16`）仍可由操作者显式 IP 条目允许；普通 hostname 解析结果仍只允许公网全局单播（`localhost`/`*.localhost` 仅 loopback）。
5. 新增公开谓词 `is_link_local_or_metadata_ip(IpAddr) -> bool` 作为单一判定来源，供编译期与运行时共用。

## 理由

- 默认拒绝与最小授权：链路本地/云元数据是隐式高价值目标，不应因为“操作者是显式写 IP”就被视为已授权。
- 单一来源：判定只在 `NetworkPolicy`/`is_link_local_or_metadata_ip` 实现，HTTP 客户端与权限门复用，不各自维护黑名单。
- 不扩大范围：不改动 Security-2 的其它能力强制与 trust-layer 边界；E0 只收紧显式 IP 字面量这一条规则。

## 影响与边界

- 现有测试中“显式 IP 允许 metadata”的旧断言按本决策更新为“私有/loopback/其它 ULA 允许，链路本地/元数据无条件拒绝”。
- 操作者若确需访问运行在链路本地地址上的服务，首版不支持通过 allowlist 放行；属于明确的能力边界而不是配置缺陷。
- 不涉及 OS 沙箱、DNS 信任起点、系统代理或新协议。

## 验证

- 单元测试：`crates/tentacle-core/src/network.rs` 覆盖禁止集合的编译期拒绝、运行时兜底拒绝，以及 loopback/RFC1918/其它 ULA 显式允许正例。
- 回归：`cargo test -p tentacle-core network::tests` 与全量 workspace 测试（记录于 SD-05 证据卡）。