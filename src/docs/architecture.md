# Foldvia 工程架构

本页是当前 Rust 实现的结构与扩展入口。历史测量及迁移决策保留在 [审计记录](architecture-audit.md)；历史记录不代表当前测试已重跑。实现源码只在 `src`（Cargo Workspace 根目录）；旧 C#/.NET 实现已退役并从工作树移除，只保留在 Git 历史中。面向后续开发的交接清单、剩余功能和验证方式见 [工程交接](handoff.md)。

## 依赖与信任边界

| crate | 职责 | 允许依赖的项目层 |
| --- | --- | --- |
| protocol | 线格式、签名声明、权限、用途与输入验证 | 无 |
| transport | Quinn、Noise、安全记录、UDP hub、NAT 探测和中继封装 | protocol |
| media | 编码数据分片、FEC、重组、反馈、拥塞与全局准入 | protocol |
| platform | OS 凭据、文件系统、输入租约、采集、硬件编解码、显示和播放 | protocol |
| core | 应用 actor、作用域身份、授权连接、功能与媒体编排、应用级软件更新 | 上述四层 |
| server | SQLite 账号事务、租约/授权目录、Axum、探测与密文转发 | protocol、transport |
| client | Slint 表单、投影与用户意图适配 | core、platform、protocol |

`tools/check_architecture.py` 检查普通、构建及目标专属依赖，并检查非 platform 层不得出现 unsafe 代码、client 不得拥有 socket/HTTP/TLS；CI 强制执行。测试依赖允许组合系统。新 crate 必须明确归属。UI 不新增网络客户端，低层不引用应用或服务端。平台层允许依赖具体协议数据，不拥有远程会话决策。只有 platform 实现原生 unsafe；其他库禁止 unsafe。服务端拥有授权签名权，但不持有会话 Noise 明文密钥。

## 状态与资源所有权

| 所有者 | 唯一事实源与释放责任 |
| --- | --- |
| application::Actor | 当前 Settings、作用域代次、登录意图、注册、待确认请求、活动会话、重连意图、应用 QoS 与受管任务 |
| application::Snapshot | 从 actor/传输观察生成的 UI 投影；不能据此签发授权或启动独立恢复循环 |
| application::Session | 本地连接 ID、能力通道、文件浏览/传输状态；释放时同步撤销连接、取消会话任务与活动传输 |
| peer::ConnectedPeer | 一次授权的 QUIC、Noise 控制/辅助流、UDP 槽和授权监督；释放时关闭连接与监督者 |
| transport::MediaHub | 一个 endpoint 只有一个 UDP 接收者；按会话/候选地址分发有界密文队列，槽释放以对象身份检查防止误删复用槽 |
| core::video runtime | 一个桌面代次的协商、媒体反馈/恢复、编解码与声音协调；平台 worker 执行命令，不能改变路由或权限 |
| video::Services | 应用级输入协调器和共享系统声音采集；输入以会话租约区分、撤销时松键 |
| media::Qos / BulkGate | 应用总发送上限与各会话准入；路径估计归 MediaSession/Quinn，不把不同路径容量相加 |
| server::Store | 持久服务器签名身份、账号、哈希 token 与绑定；数据库事务和密码计算在 blocking worker 上运行 |
| server::devices::Directory | 当前设备租约、注册代次、确认、一次消费与授权撤销；network 只查询权限，不能自行延长授权 |
| server::network | 有界探测、观察连接、中继配对、密文 UDP 路由；RAII 槽清理匹配原 token/连接身份 |

Actor 的 JoinSet 任务返回状态变更事件；跨通道事件附作用域代次，迟到事件丢弃。作用域切换取消旧任务、关闭 endpoint 并释放会话；同作用域重新注册只保留内存登录意图和有限重连意图，不搬运旧授权。后台任务 panic 结束当前作用域，避免留下永久 busy、已失去 owner 的会话或未确认安全策略。显式退出先清理本地资源、等待受管异步任务取消并发布离线投影，再有界尝试远端注销；确认表示 actor 任务已取消，不保证系统驱动线程已退出。

## 核心流程与契约

1. 服务端身份经固定校验后，设备完成签名挑战注册；租约和账号 token 是不同生命周期。账号保存偏好不能决定内存登录是否有效。认证提交与设备列表读取分离，读取暂时失败不撤销已提交登录。
2. 每次连接取得当前实例签名授权，绑定两端设备/Noise 身份、注册代次、权限、期限和随机 session。被控端按实际账号绑定或显式确认决定最终权限，grant 只能消费一次。
3. `peer/routing.rs` 使用 SessionMachine 按 LAN → P2P → 当前服务器中继尝试；只有可达性错误可以换路。身份、授权、协议错误终止。两个平面均需通过对应认证；仅文件/文本会话不创建无用途媒体平面。
4. 每连接一个 ReliableStreams 接收者。辅助流的 Noise transcript 绑定用途和最终权限，文件/剪贴板不竞争 `accept_bi`。可靠控制和正文使用稳定的端到端 QUIC；音视频与恢复反馈使用认证 UDP，共用已验证的承载路径。UDP 不能独立于可靠授权存活。
5. 媒体会话决定 pacing、FEC/NACK、码率与关键帧恢复；原生采集/编解码/播放仅执行决策。视频交付与反馈可用性分别监督。声音设备失败可在既有声音权限内单独重试。
6. 断线由 actor 决定是否保留短期连接意图，重新取得授权并走正常路由；不续用旧 grant、重放文件写入或剪贴板。ConnectionId 是 UI 本地生命周期，SessionId 是一次安全授权，不能互换。

入站策略更新只允许一条在途，Settings 是最新意图；回执仅用于已同步投影。传输/媒体队列有界，压力触发丢弃/关键帧恢复或背压，不靠无限缓存维持运行。服务端登录密码并发、账号、设备、挑战与会话容量独立限制；中继控制桥与辅助桥合计最多为传输的 MAX_BIDI_STREAMS，达到上限停止接受，保留关闭、授权续查和任务回收的处理能力。

`NetworkServer::traffic()` 提供进程内累计转发与拒绝计数，不记录内容、账号或密钥。`reliable_forwarded_bytes` 包含接入桥的流写入及可靠承载 UDP 密文，`media_forwarded_bytes` 是其余原生载荷（含反馈/探测），`udp_forwarded_bytes` 是原生 UDP 总量，因此字段存在重叠，不能相加作为网卡流量。它们不是远端确认字节、成功文件量或账单；字段独立采样、重启清零。服务停止时写汇总日志，并先关闭网络入口再等待 HTTP 请求结束。

## 修改与扩展入口

- UI 意图/投影：`application/api.rs`；命令：`commands.rs`；异步结果：`events.rs`。不要复制 actor 状态到新 manager。
- 服务连接/策略/租约作用域：`scope.rs`、`registration.rs`；账号：`account.rs`；有限重连：`reconnect.rs`。
- 新会话能力：protocol 定义用途及权限，streams 做认证分发，core 独立实现功能，`application/session.rs` 编排其生命周期。应用和桌面验收应通过真实授权入口。
- 同账号免确认只批准桌面控制。文件、文本剪贴板和声音由受控端明确选择并由 Core 与请求权限取交集。未获声音权限的活动会话通过新签名授权升级，批准前旧会话继续。支持原授权的音频临时停流与撤销分别处理。服务器模式的托管设备升级要求新版服务端识别 `ManagedConfirmed`，旧服务端拒绝时保留原会话。
- 软件更新：版本、来源、Release 校验、下载与摘要由 `core/update.rs` 所有。客户端在用户确认后完成 UAC 交接，发布工具复用更新器信任根验证上传到草稿的安装包。
- 文件命令和进度：`application/file_sessions.rs`；安全文件操作与提交：`files/`。目录投影不能充当传输状态。
- 媒体算法：media；会话协商/恢复：core/video；OS/GPU 实现：platform。不要在 UI 或原生线程添加路由、授权或重试策略。
- 网络/QoS 回归：`crates/server/tests/support/wan.rs` 提供共享 FIFO、NAT 和 peer media front。直连或后台升级场景使用 `Fixture::open_shaped_paths`，保证中继与直连候选经过同一整形器；不得只整形服务器流量。
- 账号/持久事务：server/store.rs、recovery.rs、devices/bindings.rs；在线授权：devices；网络编排：network.rs；纯转发/流量统计：network/relay_io.rs。
- 限制配置：server/limits.rs；账号失败返回类型化 API 错误，路径失败保持可用性与身份失败分类，到 UI 最后才生成文案。

## 本次审计取舍

| 范围 | 处理结果 |
| --- | --- |
| application.rs | 拆出 API、命令、结果、作用域和会话能力运行；不增加平行 manager 或第二个状态库 |
| server/lib.rs | 账号/身份事务归 store，HTTP/应用组合保留 lib；恢复和绑定仍各自拥有事务操作 |
| server/network.rs | 纯流复制与计量归 relay_io；增加跨方向任务总量背压；关闭入口与 HTTP drain 顺序明确 |
| peer/routing、SessionMachine | 保留现有类型化路径决策；身份错误不回退，授权不跨服务器 |
| devices/Directory | 在线租约、消费、撤销共同维护同一授权不变量，保留集中所有权；不按方法数分裂多个状态目录 |
| media/session、core/video/runtime | 媒体算法与会话协商已有边界，保留同一代次的恢复决策；不把反馈拆成独立恢复者 |
| platform Windows | 原生设备/线程/输入租约保持平台隔离；不把 GPU 或 WASAPI 资源搬进 UI |
| 配置/凭据/文件 | 保留原子设置替换、用户级凭据保护、权限与文件提交/取消机制；本次不做旧版数据导入 |

## 尚未完成与验收边界

协议 5 已接入稳定端到端 QUIC、后台直连升级、候选路径失效降级和恢复、两平面共同换路，以及统一 H.264/AV1 候选、协商和配置失败回退。机制和所有权以 [稳定会话与路径](session-paths.md) 及 [编码架构](av1-status.md) 为准。所有功能仍通过原有用途认证，不重复消费 grant。

服务端公网 QUIC 监听采用按端点验证的 16 字节连接 ID，64 位随机前缀用于降低大量活动连接中 Retry 与已分配 ID 的碰撞概率。服务端仍要求地址验证，并限制未认证握手，设备和会话授权按既有协议独立执行。此设置只用于服务端监听。

当前迁移限于本授权建立时交换的候选；新的拓扑/地址、服务器重启可进入全新授权恢复。AV1 特定硬件的实际编码/显示、公网 NAT、Linux 实机、长稳、服务出口规模与计费持久化不由本机测试证明。原生驱动线程释放可能晚于 actor 取消；有限承载关闭 drain 最迟一秒。没有生产部署、dist 修改或旧账号迁移。

本轮结果见 [核心验收](core-verification.md)；完整交接范围、剩余功能和验证命令见 [工程交接](handoff.md)。上一轮基础治理验收保留为历史记录。

本次验证和剩余工作见 [治理验收记录](architecture-verification.md)。
