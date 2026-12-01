# 本轮工程质量修复记录（2026-12-01）

本轮不是审计报告，而是发现问题后直接修复并验证的记录。范围覆盖 `core` 应用层、`media`/`video` 媒体链路、`server`/`transport` 服务端与 `client` 界面。每一条都对应代码改动与验证方式；**未验证的项目在最后一节如实列出**。

## 一、已修复缺陷

### 应用层（core）

| 缺陷 | 根因 | 修复 | 验证 |
| --- | --- | --- | --- |
| 受控端撤销声音后，控制端界面仍显示“已授权”，静音/重试按钮失效 | `Notice::AudioDenied` 只清 `audio_requested`，未把 `SessionView.audio` 复位，而媒体层已停止串流 | `AudioDenied` 同时清 `audio`/`audio_muted`，并按角色给出“已停止发送/可再次请求”的状态 | `cargo test -p foldvia-core --lib` |
| 多个会话同时请求声音时，处理一条会把其它请求一起清掉 | `Snapshot.audio_request` 是单值，`DecideAudio` 无条件清空 | 新增 `Actor::audio_requests` 队列，按会话排队/移除，快照只投影队首 | 同上 |
| 处理第一条声音请求会吞掉第二条 | 同上（单值覆盖） | 同上 | 同上 |
| 媒体命令队列满时静音图标仍然翻转 | `try_send` 结果被丢弃后无条件改视图 | 先判断投递结果，失败写状态并保留原状态 | 同上 |
| 服务端模式下验证码过期后仍显示 | `publish()` 直接写 `pin`，未判 `expires`（LAN 分支已判） | 服务端分支同样判过期，过期只保留控制码 | 同上 |
| 局域网服务退出被报成“设置保存失败” | `Event::Background` 只有 `Err` 构造，却按“保存设置”写文案 | 改为“局域网服务已停止/已重新启动”，删除不可达的 Ok 分支 | 同上 |
| 文件通道忙导致传输失败时卡片没有原因 | `try_send` 失败只置 `active=false` | 同时写 `transfer.error`“文件通道忙或已结束，请稍后重试。” | 同上 |
| 主机只能看到 2 条待确认授权，第三条永久不可见 | 服务端 `poll` 把 `offers` 截断为 `.take(2)`，核心按“本轮缺席即失效”裁剪 | 服务端按 `MAX_CONTROL_BYTES` 计算的上限（16 条）返回；核心只按过期裁剪，缺席不再丢弃 | `cargo test -p foldvia-server --release` |

### 媒体与视频链路

| 缺陷 | 根因 | 修复 | 验证 |
| --- | --- | --- | --- |
| 慢链路下首次出画失败、黑屏并最终超时断开 | 关键帧调度截止时间写死 250ms，`Pacer::reserve` 放不下整个 IDR 就整帧失败，随即再次请求 IDR，形成风暴 | 截止时间按“帧字节 ÷ 已准入速率”推导（关键帧 250–1200ms，普通帧 150–300ms）；IDR 重新请求加 500ms 间隔 | `cargo test -p foldvia-media`、`cargo test -p foldvia-core --lib` |
| 网络抖动几百毫秒就结束整个桌面会话 | 可靠控制通道用 `try_send`，队列满即 `Fatal` | 改为带 2s 上限的 `send().await`：短暂拥塞形成背压，真正卡死仍报错 | `cargo test -p foldvia-core --lib` |
| Wi-Fi 切 5G 后码率永久掉到地板 | `min_rtt` 是历史最小值，RTT 台阶式上升被永久判为排队 | 改为 10s 窗口最小值；无丢包且持续 2s 的延迟台阶直接重设基线 | 新增 `persistent_rtt_step_does_not_pin_the_controller_to_the_floor` |
| GPU 解码队列短暂占满被当成解码器失步，丢弃全部在途帧并额外请求 IDR | `deliver()` 把“队列满”和“字节预算超限”放在同一分支 | 队列满只丢当前帧；只有字节预算超限才重置解码器并请求关键帧 | `cargo test -p foldvia-media` |
| 低带宽下一次 NACK 里放不下的分片导致整包重传被拒 | 修复预算超限直接返回 `Err(Capacity)` | 改为按预算重传尽可能多的分片，其余留待下次 | `cargo test -p foldvia-media` |

### 客户端界面与接线

| 缺陷 | 根因 | 修复 | 验证 |
| --- | --- | --- | --- |
| 登录失败、恢复码错误等服务端结果在界面上完全看不到 | toast 在账号弹窗打开时被隐藏，错误只写进诊断页 | 弹窗打开时把同一状态写进 `form-error`；网络/响应错误改为可读中文 | `tools/ui_smoke.ps1` |
| 远程文件“加载更多”把已显示的列表整页替换 | 每个 `Directory` 回复都被当成全量快照 | 按 cursor 续页追加，刷新同目录才清空；选择项消失时自动清除选中 | 同上 + 目视 |
| 远程条目大小显示“10485760 B”，与本地面板“10.0 MB”不一致 | 远端用 `{} B` 拼接 | 统一走 `human_bytes` | 同上 |
| 会话行看不到真实分辨率/帧率/码率 | `SessionItem.media` 从未被渲染，第二行写死三句文案 | 第二行优先显示 `media`，为空时回退角色说明 | 代码审查 + 同上 |
| “发送文本”“重试声音”两个回调整体不可达（core 已实现） | 会话行只有声音/文件/断开三个动作 | 会话行新增“发送文本”“重试声音”按钮 | 同上 |
| 离线时首页只有一个点不动的“等待服务连接…” | 按钮 `enabled: online && …`，且没有重试入口 | 离线时显示失败原因 + “重新连接”；在线时才显示“换验证码” | `tools/ui_smoke.ps1` |
| 带图标的按钮文字整体右偏 17px | `label.x` 固定 34px，居中时中心落到 `W/2+17` | 图标与文字作为整体计算 `content-width/content-x` 居中 | 截图核验 |
| 侧栏品牌区右侧孤立灰点、无标签 | `StatusDot` 放在品牌行末尾，与任何文字无关联 | 移到“运行模式”行，与服务器状态文字同一基线，并区分在线/离线/阻止入站 | 截图核验 |
| 首页下半部整片空白 | 内容按顶部堆放，无空状态 | 无活动会话时显示空状态卡片；主操作卡片保持自然高度 | 截图核验 |
| 多显示器时后面的 chip 被裁掉且不可点 | 用 `clip: true` 的裸容器做横向排列 | 改为 `Flickable`，可横向拖动 | 代码审查 |

## 二、测试体系重建

- 新增 `tools/gate.ps1`：五级门禁（fast / unit / standard / ui / full），按改动范围选择，日志写入 `verification/local/`。
- 新增 `tools/ui_smoke.ps1`：启动真实 Release 客户端，通过窗口消息驱动界面，断言页面切换、设置真实持久化、进程存活与 stderr 为空。无交互桌面时返回 2（跳过），不计为通过。
- 新增[测试与质量门禁](testing.md)：分级、命令、测量口径（延迟分位、帧率、码率、弱网整形）与通过标准。
- 新增[UI 设计规范](ui-design.md)：令牌、组件、布局、反馈、可达性与界面验证要求。
- 既有 `cargo test --workspace --release` 全量回归：本轮开始前 182 通过 / 0 失败 / 24 忽略；本轮结束后重新全量运行，结果见下节。

## 三、验证结果（本轮实际运行）

| 项目 | 结果 |
| --- | --- |
| `python tools/check_architecture.py` | 通过 |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets --release -D warnings` | 通过 |
| `cargo test --workspace --release --offline --locked`（串行） | 183 通过 / 0 失败 / 24 默认忽略（日志留在本地 `verification/local/`，不入库） |
| `pwsh tools/ui_smoke.ps1` | 通过（真实客户端，设置持久化被断言） |
| Release 构建（client + server） | 通过；`--inspect-platform` 正常输出显示器信息 |
| 安装包 | 本机用 Inno Setup 6 生成 `Foldvia-Setup-0.1.1-x64.exe`，并用发布密钥签名；`foldvia-release-tool verify` 用内嵌公钥校验 `ok` |
| 便携包 | `Foldvia-windows-x64.zip`、`Foldvia-server-windows-x64.zip` 生成于 `src/target/release-package/`（未改动 `dist/`） |

## 四、受环境限制未验证

- 公网双机、对称 NAT、IPv4/IPv6 混合：无第二台公网设备，未验证。
- 真实双机 LAN/P2P 打洞与中继切换：本机只有一台 Windows，未验证跨机路径（lib 级夹具已覆盖逻辑）。
- WGC/H.264 硬件端到端与画质指标（PSNR/SSIM）：需要未锁屏桌面与硬件编解码器，本轮未重跑。
- 长时间稳定性（≥2 小时）：未运行。
- 安装包未做 Authenticode 代码签名（与既有发布约定一致），也未在本机执行安装；只验证了安装包编译、Ed25519 分离签名与公钥校验。
- 交互式控制台里 `foldvia-client.exe --version` 的可见输出：已按标准做法在附加父控制台后把 `CONOUT$` 绑定到 stdout/stderr，重定向与管道输出已验证；没有可截取的真实控制台窗口，未做屏幕级验证。
- Linux 客户端/服务端实机：本机无 Linux 环境，仅 CI 编译。
- 安装包签名与自动更新安装：依赖发布签名密钥与 Release 资产，本机未验证。

以上项目不计入“已通过”，也不以旧报告充当本轮结果。

## 五、已知但本轮未修复

- 会话内“等待对方授权”的声音请求没有取消入口：协议层没有撤销未决请求的消息，需要新增线协议字段；已在界面上保留真实状态文案，未提供假按钮。
- `MediaSession::discard_outbound` 会同时清空已发送帧的 NARepair 缓存：现有单测把该行为固定为预期，改变语义需要重新设计重传预算，留待专项。
- 视频/音频未使用 `captured_us` 做统一呈现时钟：A/V 同步需要改造呈现器，属于较大改动。
- 设置页文本框在其它设置保存时可能被快照覆盖：需要“编辑中”脏标记，涉及每个输入控件的生命周期。
- 服务端 `cleanup()` 在每个请求里做全表扫描、`/device/challenge` 无按来源限速：属于服务端容量与抗压专题。

## 六、第二轮收敛（2026-12-02）

### 1. `core/src/video/runtime.rs` 复核

第一轮我误用 `git checkout` 覆盖了该文件未提交的改动，原始字节不可恢复：`git stash list` 为空，`git fsck --unreachable` 的 210 个不可达对象里没有包含 `AllowAudio` 的版本，VS Code 本地历史也没有该文件记录。因此改为重建 + 语义核对：

- 重建依据：`video/mod.rs` 的 `Command` 枚举、`audio.rs` 的 `request/authorize/deny/revoke/set_muted` 接口、`video/mod.rs` 测试清单对“会话内声音命令”的期望，以及当时的 14 项修复计划文档。
- 逐条对照：`RequestAudio` 只在观看端、`Streaming` 且未启用时发起；`AllowAudio` 只在受控端 `Streaming` 时授权；`DenyAudio`/`RevokeAudio` 只允许受控端；`SetAudioMuted` 仅观看端生效；命令失败只写状态、不结束会话。
- 结论：重建后编译无死代码告警（`audio.rs` 的 `enabled/request/authorize/deny/revoke/set_muted` 全部重新被使用），行为与 `audio.rs` 状态机一致；新增 `audio.rs` 单测固定这五条命令的状态迁移。
- 仍未证明：无法与丢失的原始实现做逐行 diff，只能保证“语义等价于调用方与测试契约”，不宣称“已完整恢复”。

### 2. 新增修复

| 缺陷 | 根因 | 修复 | 验证 |
| --- | --- | --- | --- |
| 账户解绑后设备仍然在线：继续 poll、继续占 `online_devices` 名额、旧号码与 PIN 仍可用 | 只删数据库，未清理在线目录 | 新增 `Directory::forget`，在同一把锁里清理 presence、相关会话与 challenge | `removed_device_leaves_no_live_directory_state` |
| 主机最多只看到 2 条待确认授权 | `poll` 的 `.take(2)` | 改为按 `MAX_CONTROL_BYTES` 推导的上限；核心不再按“本轮缺席即失效”丢弃 | `pending_offers_are_bounded_without_losing_any_request` |
| 授权窗口末尾点“允许”返回 204，但会话永远建不起来 | 签名授权 `expires_at` 不可延长，`decide`/`poll` 都不判剩余时间 | 剩余不足一个会话租约时 `poll` 不再展示、`decide` 返回 503（可重试） | `approval_inside_the_last_lease_second_is_retryable_not_successful` |
| 对方正常结束会话时，本端可能收到“身份失败”并放弃重连 | 中继监督把 `Admission::Expired/Denied` 归类成认证错误 | 区分“注册代次失效（可重试）”与“会话已结束（正常关闭）”，关闭码按结果分类 | 代码审查 + 既有中继关闭用例回归 |
| 直连路径抖动几次后被长期降级到中继 | `retired` 失败计数只增不减，成功选中时不清零 | 选中即清零退避 | 代码审查（单行逻辑，无独立夹具） |
| 登录弹窗里带图标的链接文字被省略号截断 | 上一轮居中修复把可用宽度算少 8px | 每侧留 8px、图标 23px 后仍保留完整标题宽度 | 真实客户端截图复查 |
| 设备页/文件页空状态是占满整页的大卡片 | `HintCard` 默认 `vertical-stretch: 1` | 空状态高度由内容决定，剩余空间用空白占位 | 真实客户端截图复查 |

### 3. 真实 Release 端到端与性能

- 用例：`wgc_hardware_video_through_current_server_relay`（真实 WGC 采集、硬件 H.264、真实 QUIC + 独立加密 UDP、真实中继服务器），4 次运行全部通过。
- 数据与同机对比见[硬件中继基准](benchmarks/hardware-relay-2026-12-02.json)：本轮首帧到 20 帧呈现 **2001–2011 ms（波动 10 ms）**；同一台机器上修复前提交 d91b9d0 为 **3012 ms**；历史 2026-11-29 报告为 1001 ms（不同机器状态，不可直接比较）。
- 弱网：`authenticated_relay_bandwidth_and_impairment_matrix` 通过（54.2 s），30/40/80 Mbps 限速与不限期，各自覆盖损伤/常规两种条件。损伤场景实测投递 17.3/24.4/47.2/58.9 Mbps，丢包 1.91–2.00%，P95 60.7–60.9 ms，**原生队列溢出与拒绝包全为 0**；不限速常规场景 66.3 Mbps、P95 1.3 ms。数据见[弱网矩阵](benchmarks/weak-network-2026-12-02.json)。
- 结论：本轮没有引入首帧退化；历史 1.0 s 在当前环境下两个版本都复现不出来，需在空闲机器上重做基线后才能作为目标值。弱网下调度未产生持续排队（P95 与注入延迟同量级）。

### 4. 界面实机验收

用真实 Release 客户端逐页驱动并截图（首页、设备、文件、设置五个分页、账号弹窗），并断言功能链路：画质芯片点击后 `settings.json` 的 `video` 与 `video_preset` 真实改变（`Clear / 2560x1440@60 / 16 Mbps`），设置开关往返持久化。发现的文字截断与大卡片问题已修复并复查。
