# 架构治理验收（2026-11-30，上一轮历史记录）

> 本页记录核心定型前的结构治理验收。其中“后台直连升级与无缝迁移仍未实现”等结论已被后续 [核心验收](core-verification.md) 取代；当前架构、交接和剩余工作以 [工程架构](architecture.md) 与 [工程交接](handoff.md) 为准。

基于本地 main 创建 `codex/architecture-convergence`，快进纳入现有 Rust 重构分支 `9c7467b` 后实施治理。仓库没有配置远程，因而没有远程拉取、推送或分支删除。工作区已有 AGENTS.md 修改、official-deployment.md、迁移基线和 src/tools 原样保留，不纳入本次提交。不修改 dist、生产服务、生产数据和用户配置。

## 已完成

- 应用 UI 契约、命令/结果、作用域和会话能力编排按职责归位，保持一个 actor 状态所有者及公共 API 路径。
- 会话释放立即撤销本地连接，取消运行和传输；显式退出等待受管异步任务取消、发布离线投影，然后有界注销。任务 panic 关闭作用域，避免保留无所有者状态。
- 服务账号持久事务归 store；中继纯数据复制及累计计量归 relay_io；辅助桥与控制桥按传输流上限共同背压。
- 服务停止先关闭网络、再 drain HTTP；退出日志记录累计转发量。计量含义及限制见工程架构。
- 移除客户端未使用的 HTTP/序列化直接依赖；CI 检查生产依赖方向与 UI 网络依赖约束。
- 当前架构、资源所有权、扩展入口和待完成事项集中在 [工程架构](architecture.md)，历史审计/状态文档只增加入口引用。

## 编译与静态检查

当前 Windows 主机没有 MSVC link.exe，使用已安装 Rust 1.100.0 GNU + MinGW。最初默认工具链检查因缺失链接器失败，未修改发布配置绕过检查。

- `python tools/check_architecture.py`：七个 crate 通过。
- `cargo +1.100.0-x86_64-pc-windows-gnu fmt --all -- --check`：通过。
- `cargo +1.100.0-x86_64-pc-windows-gnu clippy --release --workspace --all-targets --offline --locked -- -D warnings`：通过。
- `cargo +1.100.0-x86_64-pc-windows-gnu build --release --workspace --offline --locked`：通过。

日志在本机忽略目录 `src/verification/architecture-clippy.log`、`architecture-build.log`。日志不提交；CI 保留可复现命令。

## 自动化回归

`cargo +1.100.0-x86_64-pc-windows-gnu test --release --workspace --offline --locked --quiet`：**143 通过、0 失败、22 默认忽略**，含各库、集成及文档测试。日志 `verification/architecture-tests.log`。

新增检查在没有 yield 的情况下验证 Session 释放已经关闭真实 QUIC、禁止本地恢复并取消传输，随后确认任务取消和远端关闭；真实应用检查验证 shutdown 确认后投影离线、会话清空且命令入口关闭。中继检查在真实 IPv4/IPv6 授权流量中验证可靠/媒体计数和未授权声音拒绝计数；有界 duplex 检查验证背压取消后仍保留已成功写出的部分字节。

既有检查涵盖账号/设备授权、LAN、P2P、双平面中继、账号与注册恢复、独立服务进程重启、剪贴板、文件取消/提交和媒体算法。未重新运行全部默认忽略的容量、网络矩阵与硬件套件，不能复用旧报告宣称本轮全部重验。

## 实际客户端与硬件

运行本次 `target/release/remotelink-client.exe --data-dir D:/remote/src/verification/architecture-client`，独立配置启用 LAN 且阻止入站；实际窗口显示局域网独立模式、本机显示器识别和启用状态。使用 computer-use 技能检查窗口并点击关闭，窗口消失，进程正常退出，返回码 0。未登录生产账号、改用户剪贴板或注入用户窗口。

`cargo +1.100.0-x86_64-pc-windows-gnu test -p remotelink-server --release --locked --offline --test video_session wgc_hardware_video_through_current_server_relay -- --ignored --nocapture --test-threads=1`：**1 通过、0 失败**，运行 21.60 秒。最新源码经真实签名授权和当前服务器中继完成 WGC/H.264、GPU 显示、缩放/暂停/恢复、文件及双向合成文本；不访问用户系统剪贴板。16 次真实观看端→加密可靠通道→自有源窗口点击，送达 P50 30.766 ms、P95 37.611 ms；本地焦点准备独立计时，不计入送达。文件往返 4,194,450 字节与双向文本合计 131,072 字节并行完成，约 5.593 秒；报告 GPU readbacks 为 0。这些是本机单次测量，不代表公网时延、长期帧率或画质验收。日志 `verification/architecture-native.log`。

## 保留边界与后续工作

本轮未在 Linux 实机运行，也未验证公网双机、对称 NAT、物理多显示器/音频设备切换、长稳、生产出口容量或计费持久化。计量是进程内加密载荷转发统计，不是账单或远端确认。原生线程/驱动释放不由 actor 的异步任务取消确认保证。

健康中继的后台直连升级与无缝迁移、AV1 端到端链路在本节点尚未实现；其中迁移能力已由后续 [核心验收](core-verification.md) 实现，AV1 仍待支持硬件验收。没有以放宽一次性授权、复用旧 grant 或增加空接口代替这些能力。它们不能据此次结构治理宣布全部核心能力或正式运营验收完成。
