# 测试与质量门禁

本页是 Foldvia 的唯一测试入口说明：分级、命令、测量口径与通过标准。架构与状态所有权见[工程架构](architecture.md)，交接与能力边界见[交接说明](handoff.md)。

## 原则

- 测试证明的是产品行为，不是编译通过或测试数量。缺陷先写能复现的断言，再修代码。
- 不放宽阈值、不删除有效断言、不用夹具替代真实路径来让门禁变绿。做不到的项目如实记为“受环境限制未验证”。
- 实时网络、硬件编解码、容量与长时间稳定性默认 `#[ignore]`，需要显式运行；普通回归必须可重复。
- 桌面 UI 用真实 Release 客户端验证；核心逻辑用库测试验证。两者不互相替代。

## 分级

每一级都是上一级的超集，按改动范围选择最小够用的级别。

| 级别 | 内容 | 典型耗时 | 何时使用 |
| --- | --- | --- | --- |
| `fast` | 架构边界、格式、全目标 Clippy、`cargo check` | 1–2 分钟 | 保存前自检、仅文档或常量改动 |
| `unit` | `fast` + 各 crate 库测试 | 3–5 分钟 | 单模块逻辑、纯函数、协议编解码 |
| `standard` | `unit` + 全工作区 Release 集成测试（串行） | 8–15 分钟 | 每次提交前、CI 每次推送 |
| `ui` | `standard` + Release 构建 + 真实客户端 UI 冒烟 | 12–20 分钟 | 改动客户端、Slint 界面、配置持久化 |
| `full` | `ui` + 整形网络矩阵、容量、硬件视频、基准 | 30 分钟以上 | 传输/媒体/服务端路由改动、发布前、每周计划任务 |

```powershell
# 在 src/ 下运行；默认使用本机 GNU 工具链（见 rust-toolchain.toml 与 AGENTS.md）
# PowerShell 7 用 pwsh，Windows PowerShell 5.1 用 powershell，二者脚本相同（已适配）
powershell -File tools\gate.ps1 -Tier standard -Offline

# 只跑客户端界面冒烟（需要未锁屏的交互式桌面）
powershell -File tools\ui_smoke.ps1 -Out verification\local\ui
```

`-Tier full` 中的 `#[ignore]` 用例按顺序运行。每项日志和机器可读的 `gate.json` 写入 `verification/local/`。退出码 0 对应 PASS，1 对应 FAIL，2 对应 SKIP。要求桌面验收的任务遇到 SKIP 仍待验收。

## 真实客户端 UI 冒烟

`tools/ui_smoke.ps1` 启动 `target/release/foldvia-client.exe`，使用独立数据目录，通过窗口消息驱动真实界面，并断言可观察结果：

1. 主窗口成功创建，尺寸与 DPI 正常。
2. 依次进入设备列表、文件传输、设置，页面内容区确实变化（不是只改了选中态）。
3. 在设置页切换“允许远程控制”，等待保存后读取 `settings.json`，`block_incoming` 必须真实改变，再切回原值。
4. 损坏配置专项使用 `-DamagedProfile`，确认备份前保留原字节，恢复后主窗启动且默认阻断入站。
5. 打开设置里的五个面板，确认内容区跟随标签切换。把焦点移至通用标签，从 Tab 到 Enter 验证键盘实际切换到远程配置面板。
6. 全程进程不退出、不向 stderr 输出。正常冒烟指向本机回环，损坏配置专项恢复到局域网模式。

窗口消息坐标按逻辑像素书写，脚本按窗口 DPI 换算成客户区像素；布局移动会让断言失败，这正是要捕捉的回归。没有交互式桌面时脚本返回 2（跳过），不算通过。

## 覆盖范围

| 维度 | 现有手段 | 说明 |
| --- | --- | --- |
| 连接、首次出画、断开、重连 | `crates/server/tests/{application,peer_session,reconnection}`、`video_session` | 真实 Quinn/Noise/文件/输入套接字 |
| LAN、P2P 打洞、中继 | `network_routes`、`tests/support/wan.rs` | 共享 FIFO/NAT 整形器，直连与中继都经过同一整形 |
| 延迟与帧率 | `video_session`（P50/P95/P99、帧间隔、丢帧/重复帧） | 真实 WGC/H.264 路径，需交互式桌面 |
| 编解码与画质 | `platform` 采集/编解码测试、`benches/pipeline` | PSNR/SSIM 仅在有参考源时计算，不用合成数据冒充 |
| 弱网与拥塞 | `network_routes` 整形矩阵、`benches/network_matrix` | 限速、随机/突发丢包、抖动、RTT 档位 |
| 资源与稳定性 | `platform` 句柄/计时器断言、`accounts_online` 容量 | 长稳需显式运行并记录持续时间 |
| 权限与隔离 | `device_authorization`、`application`、`lan_application` | 授权、撤销、跨账户、越权 |
| UI 与端到端 | `tools/ui_smoke.ps1` + 手工双机验收 | 双机/公网见[交接说明](handoff.md) |

## 测量口径

- 延迟分位：从“源端事件产生”到“观察端呈现/输入生效”的单调时钟差，统一取 P50/P95/P99，报告需同时给出样本数与场景。
- 帧率：分别记录 WGC 接收／交付、编码输出、解码完成、应用 `Present` 和目标观察器识别的不同源编号。软件提交次数不决定实际内容更新频率。
- `wgc_visual_cadence_and_static_resume` 使用自产窗口、真实 H.264 和独立 WGC 观察器，只保存编号和单调时间。统计完整一秒内最少画面、间隔 P50/P95/P99 和绘制至目标像素的软件延迟，检查静止编号和恢复后的新编号。单机回环数值必须带实际分辨率和路径；独立 GPU 读回带来的开销需记录。
- 码率：以线路字节（含包头、AEAD 与 FEC）除以窗口时长，并与协商目标值分列，不把目标值当实测值。
- 色条画质：使用 WGC 真实采集的自产 SDR 色条作参考，计算 GPU 硬解输出的 RGB PSNR、MAE 和 BT.709 亮度 SSIM。SSIM 使用无重叠 8×8 均匀窗，保留原有 PSNR 和 MAE 门限。
- 弱网：所有承载（中继与直连）必须经过同一整形器；只整形服务器流量得出的数字不算弱网结论。
- 每次报告注明时间、构建版本、硬件、DPI、网络条件与是否同机；不同节点不当作隔离 A/B。

## 通过标准

- `standard` 与 `ui` 必须全绿；`full` 中的整形矩阵与容量检查必须全绿，硬件项在缺少设备时标注“未验证”。
- 失败日志保留在 `verification/local/`，修复后重跑并在提交信息或报告中说明根因。
- 性能退化以同一口径的历史基线对比；没有可比基线的新场景只记录绝对值，不宣称优劣。

## 历史基线

`docs/benchmarks/*.json`、`verification/` 中的日志是历史证据，**不等于本轮已重跑**。引用时必须注明原始场景与日期；本轮新增或重跑的结果写入 `verification/local/` 并在提交说明中列出。

弱网 2026-12-02 基线由八个原始场景自动汇总，按 `(link_mbps, impaired)` 对齐。清单保留统一为 LF 换行后的原始文件哈希。

容量试验默认复现单客户端端点，设置 `FOLDVIA_CAPACITY_CLIENT_ENDPOINTS=8` 可分离生成器单端点的竞争。设置 `FOLDVIA_CAPACITY_SERVER_PROCESS=1` 使用专属回环服务端子进程和独立数据目录。三种配置都保持 2000 设备与 45 秒持有期。分进程试验的在线证明来自所有独立会话的持续认证探测及应用轮询，进程内模式还额外直接检查在线目录。

延长检查可设置 `FOLDVIA_CAPACITY_HOLD_WINDOWS=160`，保留同一批 2000 条连接约两小时。每个 45 秒窗口单独检查 HTTP 轮询、认证 UDP 探测和所有活动任务。这个用例覆盖登录与观察控制面，多会话持续视频需另外测量。

视觉用例默认使用与历史工具一致的窗口几何。能同时容纳采集源和观看窗口的桌面可用 `-Tier full -Visual1080p`，直接运行用例可设 `FOLDVIA_VISUAL_1080P=1`。程序严格验证实际协商结果为 1920×1080 和 60 fps。输出的 32 次鼠标反馈把正常输入中的注入时间与独立观察器识别同一变化编号的时间配对。Full 门禁还启动并回收自产 997 Hz WASAPI 音源，用于已批准音频、暂停及重试的真实回归。
