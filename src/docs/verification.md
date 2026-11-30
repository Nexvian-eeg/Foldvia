# 第一阶段验证基线（历史记录）

本文保留第一阶段当时的结果和未完成项，不是当前功能清单。当前唯一开发状态及容量/网络/GPU 证据见 [持续开发状态](development-status.md)，其中的配额已独立配置，旧的每账号 16 登录令牌限制已调整。

2026-11-27，Windows x64，Rust 1.100.0 GNU ABI / GCC；旧系统基线 `7ef8964`。这是迁移阶段报告，**完整产品重构尚未完成**。

## 已实际实现

七个独立 crate：protocol、core、transport、media、platform、server、client。源码没有引用旧 C# 程序或加载其 DLL 来实现新功能。

- 当时 v3 明确版本和大小限制、强类型身份/权限、Ed25519 会话授权和 VerifiedGrant、绑定双方身份/实例/时效的签名与 Noise transcript。
- 唯一会话策略状态机、失效代次隔离、仅可达性错误才能顺序推进 LAN → P2P → 当前服务器中继、单次授权消费。当时路由**策略已实现，自动发现/拨号闭环尚未实现**；后续节点已完成，当前以[稳定会话与路径](session-paths.md)为准。
- Quinn TLS 1.3、证书固定和真实可靠流；明确禁用 QUIC Datagram。
- Noise IK 对双方静态身份的证明、绑定授权的端到端控制记录；独立原生 UDP socket、方向/用途/会话密钥派生、ChaCha20-Poly1305 原位加密、1024 包防重放、未知来源及未经验证换址拒绝。发送/接收可以并行，短锁只保护密钥序号和当前路径，不跨 socket await 持有。
- 会话级单一媒体拥塞控制和 Pacer、多屏/音频流共享预算；有界重组/缓存、成熟 Reed-Solomon FEC、NACK 速率/数量/期限上限、参考帧缺口恢复；不同流序号不会相互覆盖。
- Axum/Tokio 账号服务、SQLite 事务持久化、Argon2id、登录 token 摘要、实例身份持久化、最多 16 个登录会话、密码工作并发和账号名速率限制。
- Slint 设置与真实 HTTP 状态查询、保存服务器选择和 LAN 隔离偏好、显式版本错误；Windows 显示器枚举和原子设置写入。高精度 timer 是按需获取、Drop 释放的独立平台资源。

## 构建与回归检查

| 检查 | 实际结果 |
| --- | --- |
| `cargo build --workspace --release` | 通过，产物位于 `src/target/release/` |
| `cargo test --workspace` | 22 项测试通过，包括真实 HTTP、QUIC 和原生 UDP socket |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过，包括基准目标 |
| `cargo fmt --all -- --check` | 通过 |
| 真实双平面联合测试 | 签名授权 → 一次性消费 → QUIC 上 Noise 双端握手 → 加密交换媒体主密钥 → 独立 UDP 加密 FEC → 实际不发送一个分片仍恢复原帧，通过 |
| 关键安全负例 | 修改权限、跨实例、过期、错误证书、错误 Noise transcript、重放、错误方向/会话、伪造高序号污染窗口、超大长度/内存/修复请求，均拒绝 |
| 持久化 | 数据库重开身份和登录有效；token 不以明文保存；设置原子替换、损坏明确报错 |
| Axum Release 程序 | 已实际启动，POST `/remotelink/server/status` 返回 protocol=3、accounts-v3；验证后关闭 |
| Slint Release 程序 | 从 `src/target/release` 实际启动，检查首页/设置页；Win32 枚举实际返回 1 个 1707×1067 显示器 |
| 旧 `.NET` Release（已退役） | `dotnet build RemoteLink.slnx -c Release` 成功，0 警告/0 错误；没有运行旧 WinUI 完整回归 |
| `dist/` | 任务开始时记录路径/尺寸/SHA256；对比未变化 |
| 新 GitHub Actions | 已添加 Windows 构建、测试、格式、Clippy 和双平面性能门禁；未推送或执行远程 CI，不把配置写入当作 CI 已通过 |

本机原始日志在 `src/verification/`（忽略生成文件，避免提交数据库/产物）：tests.log、clippy.log、release-build.log、network-benchmarks.log、media-benchmark.log、dist-baseline.json。旧 inventory 和任务开始前已有的 dist 基线/安装文件保持原样。

## 真实性能检查

以下均为 Release、5 秒真实 socket 工作负载，媒体为 1000 字节合成编码载荷。计时含发送 pacing 排队、AEAD、socket 和接收处理，**不含屏幕捕获、真实编码、解码或显示**。测试夹具位于 `benches/` 和 `tests/`，没有混入生产代码。

| 场景 | 媒体发送/接收包数 | 媒体 P95 | 丢包率 | 可靠流接收 |
| --- | --- | --- | --- | --- |
| IPv4 环回，媒体独立 | 4725 / 4725 | 2.972 ms | 0% | 0 |
| IPv4 环回，媒体 + QUIC 文件流 | 4725 / 4725 | 3.033 ms | 0% | 19,988,480 B |
| 共享 12 Mbps FIFO，媒体独立 | 4725 / 4725 | 2.963 ms | 0% | 0 |
| 共享 12 Mbps FIFO，文件无预算 | 4725 / 4712 | 101.151 ms | 0.275% | 3,180,076 B |
| 共享 12 Mbps FIFO，文件使用媒体预留后预算 | 4725 / 4725 | 4.056 ms | 0% | 1,748,992 B |

环回媒体承载速率为 7.99848 Mbps。共享链路是两个独立 UDP 入口经过同一个有界 FIFO 转发器，包含 QUIC 实际拥塞/重传行为；不是仅调用模拟 trait。启用预算场景使用已知链路容量，**不能据此声称自适应容量估计已在未知网络验证**。无预算场景结束时仍可能有未交付可靠数据，接收字节量不等于文件完整性校验。

分片+重组微基准：1000 × 256 KiB，160.9791 ms，1553.0 MiB/s，约 161.0 μs/帧；不包含 FEC/加密/编解码。它是当前机器的基础吞吐基线，不是视频 FPS。

真实性能测试发现并修正了 Windows 约 15 ms 的默认 timer 等待和基准中连接所有权过早释放的问题。高精度计时资源仅在实际媒体负载期间持有；Windows 对完全遮挡/最小化窗口的计时保证仍需后续实机验证。依据：[Microsoft timeBeginPeriod 文档](https://learn.microsoft.com/en-us/windows/win32/api/timeapi/nf-timeapi-timebeginperiod)。

性能门禁会拒绝环回低于目标承载速率 90%、明显丢包及 P95 超过 50 ms；共享链路 QoS 要求至少 90% 媒体吞吐、丢包不超过 0.5%、P95 小于 50 ms。阈值允许宿主调度波动，不能替代真实设备/长时间性能验收。

## 当前验收边界

上方性能数据属于最初基础传输节点。账号/设备授权、WGC/H.264、可靠输入、文件和文本剪贴板、独立 LAN、NAT 地址观测、P2P 和当前服务器中继的最新实现及证据见[开发状态](development-status.md)和[网络路由](network-routing.md)，不能用本页历史状态覆盖后续验收。

仍需验证公网两机/运营商与对称 NAT、活动会话以全新授权恢复、大规模 QUIC 网络连接与中继资源、长稳及跨会话 QoS。AV1、音频、其他平台和原生剪贴板 OS 读写仍有各自未完成范围。没有生产部署或自动导入旧账号数据；不能把 localhost socket、故障注入及基础网络矩阵当作公网或 2000 路桌面串流验收。
