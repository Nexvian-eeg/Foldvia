# 核心定型验收（2026-11-30）

基线 `e6497b4`，独立分支 `codex/dual-plane-migration`。仅修改 Rust 源码、测试与工程文档；原有 AGENTS.md、官方部署说明、迁移基线及 src/tools 保留，不操作生产和 dist。无远程配置，合并只涉及本地 main。

## 实际实现

- 稳定端到端 QUIC/Noise、一次性授权下的有界 path set、认证备用中继、后台 LAN/P2P 升级、失效降级、恢复和原生媒体共同换路；正常迁移不重建流、不重复授权/确认、不重放应用命令。
- 候选路径随机回程证明、独立用途子密钥/防重放、可靠分片有界重组、媒体背压计数、关闭原因及有限承载 drain。
- 业务授权独立于中继连接生命周期，后台监督继续检查账号、设备、租约和撤销；服务端认证数据库工作移出网络 async 热路径，准入容量检查溢出及瞬态连接预算。
- H.264/AV1 的统一类型、候选声明、实际配置、格式代次、配置拒绝回退及诊断 codec；不再由媒体运行时硬编码收到的媒体 kind。
- 路径容量重估保留反馈序号和应用 QoS 债务；可靠正文准入计入新封装成本。仅整形服务器流量的旧矩阵通过不可达直连候选和路径守卫保持 relay-only，检测到直连绕过时拒绝发布结果。新增 peer media front 夹具，把中继接入腿和后台升级后的直连承载放进同一有界 FIFO；普通回归检查真实升级到整形直连，忽略矩阵在 30/40/80 Mbps 和不限速的常规/损伤网络中要求升级真实发生且没有候选离开整形器。四会话 QoS 矩阵也改为先中继、再升级，并断言所有承载仍受同一整形器约束。

协议升级为 5，ALPN 为 remotelink/5，服务能力为 sessions-v5；旧客户端/服务端必须协调升级，协议检查会拒绝旧版本。HTTP API 的 v4 路径命名空间保留，不代表 wire protocol 仍是 4。无生产协议切换或历史账号数据迁移。

## 编译与自动化

Windows 使用已安装的 Rust 1.100.0 GNU + MinGW，所有命令从 src 运行，使用 Cargo.lock 和本机缓存。

- `python tools/check_architecture.py`：七个 crate 的生产依赖边界通过。
- `cargo +1.100.0-x86_64-pc-windows-gnu fmt --all -- --check`：通过。
- `cargo +1.100.0-x86_64-pc-windows-gnu clippy --release --workspace --all-targets --offline --locked -- -D warnings`：通过，日志 verification/core-handoff-final-clippy.log。
- Workspace Release 回归 **151 通过、0 失败、22 默认忽略**，日志 verification/core-handoff-final-tests.log。默认忽略项需要硬件、交互或专用网络/性能环境，未计入普通通过数。
- 最后简化测试夹具的原生 UDP 开关后，network_routes 专项再次 **17 通过、0 失败、3 默认忽略**，日志 verification/core-handoff-network-final.log；与完整回归重叠，不重复累计。

新真实 socket 检查 `paths::socket_tests::one_quic_stream_survives_upgrade_blackout_fallback_and_return` 保持同一 Quinn stable_id，持续传输并校验 2 MiB 数据，经历升级、直连中断、回中继与返回直连；另验证主动媒体降级以及认证可用性关闭原因。使用真实 UDP/QUIC/AEAD 与测试转发器，不代表真实 NAT 或公网。

真实应用检查验证：仅中断服务器中继时，已验证直连保留同一授权、同一 ConnectionId 和在途写入；显式断开不会重新确认。注册变更则必须使用新 SessionId、重新授权和确认，文件校验成功，后续入站撤销保持终止。目录单元检查拒绝未消费 grant、错误设备角色、不同 path set 和错误原始能力，并确认 grant 仍只能消费一次。额外配对回归拒绝不同业务授权使用相同 path-set ID，析构回归在未进入 Tokio 上下文的线程释放真实会话并检查授权回收。服务器 UDP 不可用的专项通过双方认证协商保留原直连，随后校验应用控制与文件用途流，避免额外引入媒体依赖。

首轮回归发现的原始能力/摘要混用、低初始预算及共用序号误报媒体丢失导致文件饥饿、承载先释放导致关闭原因丢失均已修正；失败日志保留于 verification/migration-first.log、core-native.log 和 core-final-tests.log，不放宽原有文件 15 秒门槛。

## 真实硬件与客户端

- Workspace Release 完整构建通过，日志 `verification/handoff-build.log`；实际运行的是 `src/target/release` 的源码产物。
- 原生视频专项 `cargo +1.100.0-x86_64-pc-windows-gnu test --release -p remotelink-server --test video_session --offline --locked wgc_hardware_video_through_current_server_relay -- --ignored --nocapture --test-threads=1`：**1 通过**，28.89 秒，日志 `verification/handoff-native.log`。
- 该报告记录接入为 Relay、最终为 Lan、adaptive_paths=true，实际 WGC 捕获自有动画窗、GPU H.264 编解码/显示、尺寸变化、暂停恢复与遮挡输入阻止均通过。4,194,450 B 文件往返与 131,072 B 合成文本并发约 10.445 秒，未放宽原 15 秒门槛；16 次实际输入采样 P95 38.858 ms（本机 SendInput 到自有源窗口、含测试轮询），GPU readbacks=0。这不是公网延迟、系统剪贴板或 AV1 检查。
- 同一平台 `codec_probe`：Intel UHD 的 H.264 完整配置成功，AV1 完整配置返回 0x80004005；probe 的 frames_encoded=0，实际 H.264 帧由视频专项证明。日志 `verification/engineering-codecs.log`。
- 源码客户端以 `--data-dir D:/remote/src/verification/core-client` 启动，独立配置为 LAN 模式、禁入站、30 Mbps，实际主窗口显示正常；以 Alt+F4 关闭后窗口消失、进程退出码 0。未使用现有用户目录、账号、系统剪贴板或生产服务；日志 `verification/core-client.log`。

## 交接轮补充验证（2026-11-30）

本轮在冻结架构上只做交接收口：新增 peer media front 测试基础设施、强化依赖/unsafe/UI 网络门禁、补齐交接文档并校正过期状态，没有改变默认生产路径行为。`PeerNode::start_advertised` 是显式端口转发/测试入口，生产 `start` 不传入覆盖地址。

- 架构门禁 `python tools/check_architecture.py` 通过，新增非 platform 层禁止 unsafe、client 禁止 socket/HTTP/TLS 检查。
- Release Workspace **152 通过、0 失败、23 默认忽略**；格式和全目标 Clippy（`-D warnings`）通过。实时 socket/定时检查使用 Release 且 `--test-threads=1`（并行运行曾复现前台/计时竞争导致的会话状态超时，Debug 全量串行还出现过一次 `Pair::open` 身份竞态），CI 对应步骤已改为 Release 串行。日志 `verification/handoff-final-tests.log`、`handoff-final-clippy.log`、`handoff-final-format.log`。
- `authenticated_relay_bandwidth_and_impairment_matrix` 改用不可达直连候选，8 个 relay-only 场景通过，路径守卫未放宽；日志 `verification/handoff-relay-matrix.log`。
- `authenticated_path_upgrade_qos_matrix_shapes_every_carrier` 8 个场景全部在整形器内完成 Relay → LAN 升级，媒体 P95 最差 35.450 ms、损伤场景原始媒体丢包约 0.98–1.00%，可靠正文持续推进；日志 `verification/handoff-path-upgrade-matrix.log`，报告 `verification/network/path-upgrade-matrix.json`。
- 四会话 QoS 矩阵（含真实 Opus 版本）改为先中继后升级，8 个场景全部通过；升级后各会话仍受同一 FIFO 与全局准入约束，调度成员全部释放；日志 `verification/handoff-qos-matrix.log`、`handoff-audio-qos-matrix.log`。
- 普通门禁 `background_direct_upgrade_uses_only_shaped_media_fronts` 随 Workspace 通过，覆盖升级、直连媒体经 peer front 以及退出直连后回退中继；network_routes 专项串行 **18 通过、0 失败、4 默认忽略**，日志 `verification/handoff-network-serial.log`。
- 修正 `server_restart` 的一处测试时序：环回上后台升级可能在测试读取 route 前完成，断言现接受 Relay 或已升级 LAN；仍要求新的服务器授权和实际文件传输，生产逻辑未改。
- 完整 Release 构建通过，日志 `verification/handoff-build.log`；源码客户端 `--inspect-platform` 返回 `2560x1600 at 0,0 primary=true`，退出码 0。未打开 UI、未连接服务、未读取用户剪贴板。
- 未重跑 2000 在线保持、WGC/H.264 硬件与 Linux 实机；这些检查的旧报告保留原范围。未操作生产环境、`dist/` 或用户配置。

## 验证准备与边界

- 公网双机：在不同网络验证两方向 NAT、受限/对称 NAT、IPv4/IPv6；核对先中继后直连、切断直连后文件不重开/不重复、媒体关键帧恢复、明确关闭及租约撤销。需要记录实际路径，不能只记录接入时 route。
- Linux 实机：CI 保留 server/core/transport/media/protocol 的 Linux 检查；本机不具备 Linux 运行环境，未声称已运行。使用新协议的独立私有数据目录做注册、中继、退出和资源回收检查。
- AV1：先运行 codec_probe，再在实际支持的采集/解码适配器运行 native video_session，必须核对两端 codec=Av1 和真实编码/显示；本机 H.264 回退通过不等于 AV1 硬件端到端通过。
- 弱网与规模：`crates/server/tests/support/wan.rs` 现在同时提供中继 front 与 peer media front。`background_direct_upgrade_uses_only_shaped_media_fronts` 作为普通门禁验证真实升级、直连媒体和中继回退；`authenticated_path_upgrade_qos_matrix_shapes_every_carrier` 覆盖 30/40/80 Mbps 与不限速的常规/损伤网络，要求所有会话真实升级到整形直连；四会话 QoS 矩阵在同一整形器内先中继后升级。旧的 relay-only 矩阵向直连候选发布不可达地址，并保留路径守卫。没有把旧报告搬作本轮性能验收。跨会话公平性在显式应用上限内由原调度器保障，未知共享瓶颈、服务端全局出口整形与大规模并发仍需实测。
- 拓扑与长稳：本轮支持既有候选之间的迁移。地址/接口持续变化或服务器重启可能进入全新授权恢复；不声称任意移动均无缝。物理多机、多显示器、音频设备切换、长期资源稳定性与计费持久化仍需专项环境。

扩展落点及资源所有权见 [会话路径](session-paths.md)、[编码架构](av1-status.md)和 [工程架构](architecture.md)。
