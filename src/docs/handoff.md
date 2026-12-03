# 工程交接（协议 6 基线，2026-12-03）

本页面向后续维护者和 Agent，说明当前代码的真实边界、状态所有者、扩展落点、禁止重复实现的机制、剩余功能、验证方式和能力边界。当前结构以 [工程架构](architecture.md) 为准；[持续开发状态](development-status.md) 的日期节点、`benchmarks/` 报告和 `verification/` 日志是历史证据，不等于本轮已重跑。旧 C#/.NET 实现已退役并从工作树移除，只保留在 Git 历史中，不参与新系统构建或协议兼容。

2026-12-02 起的系统治理及 12-03 最终验收统一见 [系统整治与最终验收](engineering-recovery.md)，F01–F28 对照见 [审计修复记录](quality-recovery.md)。当前协议 6 的 Workspace 回归为 208 通过、0 失败、32 默认忽略；Ubuntu CI 实际运行 133 项通过。后续 Windows 原生回执代次与后台确认修复已作相关增量验证，不能把 208 项说成最终树再次全量重跑。当前证据、复用范围和未闭环事项见该文最后一节。原生 WGC 反复启停资源检查仍有本机环境级 FAIL，未定位具体 OS/驱动责任。下文带日期的验证段保留历史口径，不作为当前未完成清单。F15 当前范围为框架原生能力与合理键盘操作，完整 UIA 不阻断发布。

## 当前基线

- 唯一实现源码是 `src/` 的八个 crate；开发验收产物是 `target/release/foldvia-client.exe` 与 `foldvia-server.exe`。软件版本只读 Workspace `version`，不在交接文档重复维护，线协议独立为 6。
- 线协议为 **6**（ALPN `remotelink/6`，服务能力 `sessions-v6`）。HTTP 路径仍使用 `/remotelink/v4/...` 命名空间，这是 API 路径而非 wire protocol 版本。与旧 C# 服务或 Rust v3/v4/v5 构建不兼容，两端必须同构建。
- 已实现：账号与设备授权、一次性 grant、当前服务器中继、LAN、P2P 打洞、后台 LAN/P2P 升级与失效降级、可靠键鼠/文本、加密文件、文本剪贴板确认、WGC/H.264 桌面串流、系统声音及独立声音重试、跨注册代次恢复。
- 本次补齐：窗口选择、会话内画质/分享源切换、标准静态光标独立呈现、文件拖入远端桌面、托盘/自启动及 HTTP 系统代理。各项实际验证结果与限制见最新验收节。
- 产品免费，不实现计费。仍需外部验收：AV1 实机端到端、公网双机与对称 NAT、Linux 物理客户端、多机长时间音画同步、2000 路并发视频。Linux 服务端已在 Ubuntu runner 实际运行；本机媒体长稳的具体持续时间及范围见上述最新验收节。

## 模块与状态所有权

| 位置 | 唯一职责 |
| --- | --- |
| `protocol/` | 线格式、版本、用途、权限、签名声明与输入校验；不依赖其他项目 crate |
| `transport/` | Quinn 稳定端点、Noise 记录、原生 UDP hub、路径探测/选择、中继 hop 认证 |
| `media/` | 分片、FEC、重组、NACK/恢复、拥塞控制与 Pacer、应用级 `Qos` |
| `platform/` | Windows WGC/D3D11、硬件编解码、GPU 显示、输入、WASAPI、剪贴板、文件系统、DPAPI、设置；唯一允许 `unsafe` 的层 |
| `core/peer.rs`、`peer/{link,migration,routing,network}.rs` | 一次授权连接的身份、初始 LAN → P2P → 中继选路、path set、备用中继、生命周期 |
| `core/application.rs`、`application/` | 应用 actor：模式、作用域代次、登录意图、注册、待确认、活动会话、恢复意图、QoS 与受管任务 |
| `core/streams.rs` | 每连接唯一的辅助流接收者；按用途认证并分发 |
| `core/files.rs`、`clipboard.rs`、`video/`、`audio.rs` | 功能实现；只执行 actor/会话已批准的权限，不自行选路或重授权 |
| `server/lib.rs`、`store.rs`、`recovery.rs`、`devices/` | 账号事务、服务器身份、在线目录、租约、grant、确认与撤销；`network` 只查询权限 |
| `server/network.rs`、`network/relay_io.rs` | 有界探测、观察连接、中继配对、密文 UDP 转发与累计计量；不持有端到端密钥 |
| `client/main.rs` | Slint 视图与意图提交；不持有 socket、HTTP、TLS、路由或恢复循环 |
| `core/update.rs` | 软件版本比较、更新源与 URL、Release 校验、下载状态机、SHA-256 与取消 |

`application::Actor` 是应用状态的唯一所有者；`Snapshot` 只是投影。`ConnectedPeer` 拥有一次安全会话的 QUIC/Noise/UDP 资源；`transport::MediaHub` 是本地原生 UDP 的唯一接收者；`transport::paths::Paths` 是运行期唯一路径所有者；`media::Qos` 是唯一应用发送总预算；`server::devices::Directory` 是在线授权的唯一事实源。详细释放顺序和竞态处理见[工程架构](architecture.md)。

## 关键扩展入口

- **新会话能力**：`protocol` 定义用途/权限 → `core/streams.rs` 按用途握手分发 → 功能模块实现 → `application/session.rs` 编排 → `application/commands.rs`/`events.rs` 接入 UI。必须补真实授权入口测试，不能只在夹具里调用功能模块。
- **新路径/承载**：`transport/paths.rs` 负责探测、回程验证与选择；`core/peer/migration.rs` 负责 path set 和备用中继；`server/network.rs` 负责配对与转发。新路径必须同时覆盖可靠平面与原生 UDP，且弱网测试必须经过同一整形器。
- **新编码格式**：`protocol/video.rs` 定义类型与候选；`core/video/codec.rs` 负责协商/回退；`platform` 实现硬件配置；`video/runtime.rs` 只消费已协商格式。不要在 actor、UI 或恢复循环里加格式分支。
- **新 QoS 策略**：只改 `media/qos.rs`、`core/bulk.rs` 和会话的 demand 上报。不得在文件、剪贴板、音频或平台线程里再建一套限速器。
- **服务端容量/过载**：`server/limits.rs` 定义独立配额；`devices::Directory` 和 `NetworkServer` 执行准入；`network/relay_io.rs` 只做转发与计量。不要在 HTTP handler 或 UI 里另设阈值。
- **测试网络**：`crates/server/tests/support/wan.rs` 是共享 FIFO/NAT 夹具。需要测试直连或后台升级时使用 `Fixture::open_shaped_paths`，它会同时整形中继和 peer media front；`peer_forwarded`/`peer_enabled` 可以证明直连没有绕过并验证回退中继。

## 禁止重复实现的核心机制

- 路径选择与换路：只有 `SessionMachine`（初次）和 `Paths`（运行期）决定；功能模块不得自行重试、切换或维护第二个恢复循环。
- 授权与确认：只有 `Directory`/actor 能签发、消费、延长或撤销 grant；承载层关闭不得撤销逻辑授权，逻辑授权也不得由传输错误推断。
- 会话身份：`ConnectionId` 是 UI 本地生命周期，`SessionId` 是一次安全授权；不能互换，不能复用旧 grant 或旧 SessionId。
- 媒体预算：`Qos` 管应用总上限，`BulkGate` 管会话正文准入，`MediaSession`/`CongestionController` 管单会话路径反馈；不得把不同路径容量相加，也不得绕开 `BulkGate` 直接把原始字节当已准入。
- 加解密与防重放：端到端原生 UDP 只使用 `transport::udp` 派生的用途子密钥；中继 hop 只使用 `transport::relay` 的独立密钥。服务器不得持有 Noise 明文或媒体主密钥。
- 过载保护：所有队列有界；压力只能丢弃/背压/请求关键帧，不得以无限缓存维持运行。服务端计量是密文转发量，不是账单或远端确认字节。
- 测试夹具：不得通过生产分支中的测试开关改变行为。直连路径测试必须使用整形后的 peer front，不能只整形服务器流量后发布弱网/QoS 数字。

## 本轮架构复核结论

本轮按单一事实源和资源所有权逐项核对，没有发现必须通过再次大规模重构才能解决的问题：

- 路径决策只在 `SessionMachine`/`Paths`，恢复意图只在 `Actor`，媒体算法只在 `media`，平台执行器只执行命令；未发现第二套选路、重试或权限判断。
- 客户端发送预算只有 `Qos`/`BulkGate`；服务端只有 `limits`/`Directory`/`NetworkServer` 的准入与有界队列；两边都没有把未知路径容量相加成虚假带宽。
- 可靠平面与原生 UDP 共享授权、路径和预算，但各自保留拥塞/调度职责；QUIC 不承载视频，媒体不经过 QUIC Datagram。
- 服务端计量是进程内密文转发累计值，明确不等同于账单、文件成功量或网卡流量；本轮未改变该口径。
- 高影响缺口集中在验证基础设施：旧的服务器-only 整形矩阵会被后台直连升级绕过。本轮已用 peer media front 和路径守卫消除该风险，并把四会话 QoS 矩阵改为跨升级验证。
- 剩余边界属于明确的验收/产品范围（公网 NAT、Linux 物理客户端、AV1 硬件、跨机音画同步、运行中切换等），不需要改变核心状态所有权。

## 软件更新与发布

- `core/update.rs` 是更新版本比较、更新源选择、Release 校验、下载、SHA-256/Ed25519 校验与取消的唯一所有者；UI 只渲染 `UpdateView` 并提交意图，平台层负责打开链接、定位下载文件、持有更新互斥量与启动安装包。
- 更新源定义集中在同一模块：自动、GitHub 官方、GH-Proxy；加速源只代理公开版本元数据与正式发布文件。
- 自动更新使用签名安装包：后台检查并下载，确认后经 UAC 静默覆盖安装并以普通用户重启；下载目录为数据目录下的 `updates/<version>/`，`pending.json` 用于检测安装结果。
- 版本 Tag 触发 `.github/workflows/release.yml`，与日常 CI 分离；发布安装包与 Ed25519 签名、`Foldvia-windows-x64.zip`、`Foldvia-server-windows-x64.zip`、`Foldvia-server-linux-x64.tar.gz` 与 `SHA256SUMS.txt`。
- 详细设计与安全边界见[软件更新](updates.md)，发布与回滚见[发布流程](release.md)。

## 公开仓库历史

公开 `main` 从 2026-11-30 起使用清理后的历史：旧提交包含已退役的 .NET/Android 源码和旧部署文档中的具体服务器访问信息，不适合公开。完整本地历史保留在 `archive/full-history` 分支与 `archive/pre-public-2026-11-30` 标签中，不要强制推送旧历史，也不要删除该归档。当前公开历史只包含现行 Rust 工程与文档。

## 剩余功能与能力边界

### 产品功能

- AV1 已有类型、协商、配置回退和硬件探测；本机 Intel UHD 配置失败，尚无支持 AV1 的采集/解码硬件端到端验收。
- 原生剪贴板 OS 读写验收、物理音频设备切换、物理多屏/热插拔/跨显卡移动和跨机时钟仍需外部验收。自定义/动画/反色光标保留 WGC 合成；静态 stock 光标按本地可表示能力协商，独立位置与形状不要求视频重编码。
- 拖入远端画面只接受一个本机文件，须有该会话文件权限，发送到远端桌面且不覆盖同名文件；目录和多文件批处理未新增。关闭到托盘默认关闭，托盘不可用会保留可见/可恢复窗口。自启动只读写当前用户 Run 值，普通设置保存不修改注册表。
- HTTP 使用 reqwest 自带环境变量/Windows 静态系统代理，不执行 PAC/WPAD；LAN HTTP 明确绕过代理。QUIC/UDP 不经 HTTP 代理；仅允许 HTTP CONNECT 的网络仍需额外产品方案，不能视为已支持媒体承载。
- `dist/` 是历史正式发布目录，本轮未修改；其中仍是旧 .NET 发布包，不代表 Rust/Foldvia 版本已经发布。Rust 正式包通过 GitHub Release Assets 分发。

### 环境与规模

- 公网双机、运营商 NAT、对称 NAT、IPv4/IPv6 混合公网、端口受限环境未验证；本机测试只证明协议和 socket 路径。
- Linux 服务端已在 Ubuntu 24.04 runner 实际运行授权、双平面 socket、文件取消/预检、服务器崩溃恢复及禁止覆盖重命名测试，并通过 Release 构建；不是 Linux 物理桌面、音频/GPU 或其他发行版验收。发布包使用 GNU libc，不保证旧版 glibc 或 musl 系统直接兼容。Windows 是当前唯一实际运行的客户端平台。
- 2000 账号/QUIC 观察连接/独立 UDP hub 已完成 160 个 45 秒窗口，实际保持 7256.884 秒，HTTP 轮询与认证 UDP 探测零失败。这只覆盖控制面，不等于 2000 路音视频中继；本机单会话音视频专项另列，大规模持续媒体仍无证据；流量计数用于诊断，不构成计费功能。
- 原生媒体硬件报告只覆盖本机 H.264/WGC、指定 Intel/NVIDIA 适配器；不是画质评分或屏幕到屏幕延迟结论。

### 已知设计边界

- 迁移只覆盖本次授权建立时交换的有限候选（最多 16 个）。地址/接口持续变化、NAT 映射重分配或服务器实例重启会进入原有注册/全新授权恢复，不承诺任意网络移动无感。
- 建立迁移承载时需要一次备用服务器连接；该连接在握手阶段失败会让本次会话失败并交给 actor 重新授权，而不是保留旧承载。建立后的备用连接异常只清理自身资源。
- 应用 QoS 是发送侧准入，不是网卡或服务器全局整形；未知共享瓶颈和多进程竞争仍需网络侧协调。
- 原生驱动线程/GPU 资源的释放由平台层 RAII 保证，但不保证在 actor 异步任务取消确认时已全部退出。

## 验证方式

分级门禁与测量口径见[测试与质量门禁](testing.md)；日常只需一条命令：

```powershell
# fast / unit / standard / ui / full，按改动范围选择
powershell -File tools\gate.ps1 -Tier standard -Offline
```

等价的底层命令（Windows GNU 1.100.0，从 `src` 运行）：

```powershell
python tools/check_architecture.py
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --release --offline --locked -- -D warnings
cargo test --workspace --release --offline --locked -- --test-threads=1
# 更新模块：来源、版本比较、无 Release、回退、摘要、取消
cargo test -p foldvia-core --release --offline --locked --lib update::tests -- --test-threads=1
# 真实客户端界面（需要未锁屏桌面）
pwsh -File tools/ui_smoke.ps1
```

实时 socket/定时检查并行运行会互相抢占前台与计时资源；Windows 普通回归使用 Release 且串行执行，CI 对应测试步骤也相同。Linux CI 运行 Debug 功能/授权/套接字测试并构建 Release 服务端，其结果不作为网络性能或会话时延结论。日常推送只运行普通检查与 Release 构建，整形网络、容量和性能矩阵在手动或每周计划任务中运行。

网络与 QoS：

```powershell
# 中继-only 门禁：同时断言没有未经整形的直连
cargo test -p foldvia-server --release --offline --locked --test network_routes authenticated_relay_bandwidth_and_impairment_matrix -- --ignored --nocapture --test-threads=1
# 后台直连升级 + 双平面迁移：所有承载都在同一有界整形器内
cargo test -p foldvia-server --release --offline --locked --test network_routes authenticated_path_upgrade_qos_matrix_shapes_every_carrier -- --ignored --nocapture --test-threads=1
# 四会话共享 QoS，先中继后升级，仍受同一整形器约束
cargo test -p foldvia-server --release --offline --locked --test network_routes four_sessions_share_global_budget_without_starving_media_or_files -- --ignored --nocapture --test-threads=1
```

容量、硬件、真实公网：

```powershell
cargo test -p foldvia-server --release --offline --locked --test accounts_online -- --ignored --nocapture --test-threads=1
cargo test -p foldvia-server --release --offline --locked --test video_session wgc_hardware_video_through_current_server_relay -- --ignored --nocapture --test-threads=1
cargo run -p foldvia-platform --example codec_probe --release --offline
```

- 普通测试必须可重复；实时网络/硬件/容量检查默认 `#[ignore]`，需要显式运行。失败日志保留，不放宽门槛，不用测试开关绕过。
- 公网双机至少覆盖两个方向、IPv4/IPv6、受限/对称 NAT、先中继后直连、切断直连后的文件不重开/不重复、媒体关键帧恢复、正常关闭与租约撤销，并记录实际路径而非仅接入 route。
- AV1 先运行 `codec_probe`，再在真实支持 AV1 的采集/解码适配器运行 `video_session`，核对两端 `VideoStatus.codec == Av1` 及真实编码/显示计数。
- 生成报告写入 `src/verification/` 或 `docs/benchmarks/`；不要把一次本机样本写成公网、画质或长期稳定性结论。
- 品牌资源由 `assets/branding/` 统一提供；客户端窗口、任务栏、可执行文件属性、关于页和发布包必须读取同一 Workspace 版本与 Foldvia 名称。

## 本轮交接验证（2026-11-30）

- `python tools/check_architecture.py` 通过；新增非 platform 层禁止 unsafe、client 禁止 socket/HTTP/TLS 检查。
- Release Workspace **162 通过、0 失败、24 默认忽略**（含 11 项更新模块测试）；全目标 Clippy（`-D warnings`）和格式通过。桌面控制恢复测试需要交互式桌面与可用 H.264 解码器，默认忽略且未在无头环境宣称通过。日志 `verification/foldvia-final-tests.log`、`foldvia-final-clippy.log`、`foldvia-final-format.log`。
- relay-only、后台升级和四会话 QoS 矩阵为同一基线的上一轮结果，本轮未重跑，不作为软件更新/品牌改动的结论；日志保留原范围。
- 完整 Release 构建通过，`foldvia-client.exe --version` 与 `foldvia-server.exe --version` 输出 `Foldvia 折距 0.1.0（线协议 5）`；客户端实际启动，窗口标题、任务栏/可执行文件图标、文件属性与关于页统一为 Foldvia 0.1.0，退出无 stderr。日志 `verification/foldvia-final-release.log`。
- 真实窗口使用流程检查：设置第 4 个标签「关于与诊断」可打开；选择 GH-Proxy 与关闭启动自动检查分别持久化为 `update_source: gh-proxy`、`check_updates_on_start: false`；GH-Proxy 手动检查真实返回「暂无正式发布版本。」。当前仓库无正式 Release，未验证下载与安装。详见[持续开发状态](development-status.md)的 2026-12-01 节点。
- 第三方组件声明由 `src/tools/third_party_notices.py` 从 `Cargo.lock` 生成 [THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md)，随 Windows/Linux 发布包附带；`cargo machete` 未发现未使用依赖。
- 本轮未重跑 2000 在线、WGC/H.264 硬件、Linux 实机、公网双机与长稳；旧报告保留原范围，不能当作本轮重验。

## 交接规则

1. 先读本页、[工程架构](architecture.md)、[会话路径](session-paths.md) 和当前目标模块文档；不要从日期型状态日志恢复“待实现”清单。
2. 修改核心机制前先确认单一所有者；新增平行状态、第二套重试或第二套限速器即视为架构回归。
3. 新功能必须同时更新协议/权限、传输或平台边界、actor 生命周期和真实授权测试；只改 UI 或只改夹具不算完成。
4. 涉及路径、QoS、容量或媒体算法的改动必须运行对应整形网络/容量检查；不能把旧报告搬作本轮结果。
5. 保持 `main` 可构建；开发在独立分支完成并合并，正式发布只通过版本 Tag 触发 GitHub Release，未授权不操作生产环境和生产数据。
