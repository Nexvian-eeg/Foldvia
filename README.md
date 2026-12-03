# Foldvia 折距

<p align="center">
  <img src="assets/branding/logo-256.png" width="120" alt="Foldvia 折距">
</p>

**高性能跨平台远程互联软件。** 折叠距离，自由连接。 · Fold the Distance.

Foldvia 使用 Rust 单一技术栈：QUIC 可靠平面承载控制、文件与安全回退，独立原生 UDP 媒体平面承载低延迟音视频；服务端为 Axum + Tokio + SQLite，客户端为 Slint。重构前的 C#/.NET 实现已从工作树移除，只保留在本地开发历史中，不参与构建、发布或协议兼容。

## 功能

- 账号、设备授权、一次性 grant、临时验证码与一次性口令。
- LAN → P2P → 当前服务器中继自动选路，后台直连升级与失效降级。
- 端到端加密的键鼠/文本控制、加密文件浏览与上传下载、需确认的文本剪贴板。
- Windows WGC 桌面捕获、D3D11 GPU 显示、硬件 H.264/AV1 编解码与系统声音。
- 软件更新检查与安装：GitHub Releases 唯一来源，支持官方源与 GH-Proxy 加速源，SHA-256 与 Ed25519 校验后经用户确认静默安装。

## 目录

```
src/                     Cargo Workspace 根目录（唯一源码目录）
├── crates/
│   ├── protocol/        线格式、权限、签名声明
│   ├── transport/       Quinn 端点、Noise 记录、原生 UDP hub、NAT
│   ├── media/           分片、FEC、拥塞控制与应用级 QoS
│   ├── platform/        Windows 捕获、编解码、输入、音频、凭据与 Shell
│   ├── core/            actor、路由、会话、恢复与软件更新
│   ├── server/          Axum 服务、存储与中继
│   └── client/          Slint 视图与意图提交
├── docs/                架构、交接、验收、更新与发布说明
├── tools/               架构边界检查
└── verification/        本机验证日志（不入库）
assets/branding/         品牌原始素材与多尺寸 PNG/ICO
dist/                    历史正式发布产物（不入库，未经授权不修改）
```

## 构建与运行

当前开发机使用 Rust 1.100.0 Windows GNU ABI（需要已安装的 MinGW GCC）。Windows MSVC 与 Linux 服务端由 CI 构建；Linux 客户端实机尚未验收。

```powershell
cd D:\remote\src
$env:PATH = "C:\Users\32056\.cargo\bin;" + $env:PATH
$env:RUSTUP_TOOLCHAIN = '1.100.0-x86_64-pc-windows-gnu'
cargo build --workspace --release --locked
```

产物：`src/target/release/foldvia-client.exe`、`src/target/release/foldvia-server.exe`。可执行文件、窗口、任务栏与文件属性使用统一的 Foldvia 图标和版本。

服务端只监听回环 HTTP，HTTPS 由反向代理提供：

```powershell
$env:FOLDVIA_DATA = 'D:\FoldviaServer\data'   # 必需，独立私有目录
$env:FOLDVIA_BIND = '127.0.0.1:47991'
.\src\target\release\foldvia-server.exe
```

| 环境变量 | 默认值与用途 |
| --- | --- |
| `FOLDVIA_DATA` | 必需。账号数据库与实例身份所在目录；Linux 要求 0700 |
| `FOLDVIA_BIND` | `127.0.0.1:47991`。必须为回环地址 |
| `FOLDVIA_QUIC_BIND` | `[::]:47981`。可靠平面监听地址 |
| `FOLDVIA_MEDIA_BIND` | `[::]:47982`。原生 UDP 媒体监听地址 |
| `FOLDVIA_MAX_ACCOUNTS` | `100000`。账号总量上限 |
| `FOLDVIA_MAX_ONLINE_DEVICES` | `8192`。在线设备上限 |
| `FOLDVIA_MAX_REMOTE_SESSIONS` | `4096`。并发远控会话上限 |
| `FOLDVIA_MAX_PENDING_CHALLENGES` | `16384`。待处理挑战上限 |
| `FOLDVIA_DEVICES_PER_ACCOUNT` | `64`。单账号设备上限 |
| `FOLDVIA_LOGINS_PER_ACCOUNT` | `64`。单账号登录会话上限 |
| `FOLDVIA_PASSWORD_WORKERS` | `8`。密码哈希并发上限 |

旧 `REMOTELINK_RUST_*` / `REMOTELINK_*` 变量仍作为兼容回退读取。客户端可用 `--data-dir <绝对路径>` 指定独立配置目录，`--inspect-platform` 检查平台与显示器，`--version` 打印版本。

线协议为 **6**（ALPN `remotelink/6`）。HTTP API 路径仍使用 `/remotelink/v4/...` 命名空间，这是既有 URL 契约而非品牌名；协议标识、加密上下文和数据目录格式保持不变。新旧构建必须两端同步更新。

## 软件更新

设置 →「关于与诊断」→「软件更新」提供版本检查、更新源选择、发布说明、下载、进度与取消。更新源定义和 URL 转换集中在 `src/crates/core/src/update.rs`：

- 自动：优先 GitHub 官方源，网络失败或可重试服务异常时尝试 GH-Proxy。
- GitHub 官方源：`https://api.github.com/repos/Nexvian-eeg/Foldvia/releases/latest`。
- GH-Proxy：`https://gh-proxy.org/` + 完整 GitHub HTTPS URL。

只有正式仓库的正式 Release、`Foldvia-Setup-<version>-x64.exe` 与匹配的 `.sig` 会被接受。下载支持重试与 `Range` 断点续传，限制重定向、响应体和文件大小，校验 `MZ` 魔数、SHA-256（Release digest 或 `SHA256SUMS.txt`）与 Ed25519 签名。下载完成后弹出确认窗口，经 UAC 静默覆盖安装并以普通权限重启；UAC 取消时客户端保持运行并保留安装包。详见 [软件更新](src/docs/updates.md)。

## 发布

正式发布由 `v*` 版本 Tag 触发 `.github/workflows/release.yml`，日常 CI 与发布流程分离。工作流验证 Tag 与 Workspace 版本一致，构建并发布：

- `Foldvia-Setup-<version>-x64.exe` 与 `Foldvia-Setup-<version>-x64.exe.sig`
- `Foldvia-windows-x64.zip`
- `Foldvia-server-windows-x64.zip`
- `Foldvia-server-linux-x64.tar.gz`
- `SHA256SUMS.txt`

流程、资产命名与协议兼容说明见 [发布流程](src/docs/release.md)。

## 验证

```powershell
cd src
python tools/check_architecture.py
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --release --locked -- -D warnings
cargo test --workspace --release --locked -- --test-threads=1
```

实时网络、硬件与容量检查默认 `#[ignore]`，需要显式运行；日常推送 CI 只跑普通门禁与构建，整形网络、2000 在线和性能矩阵在手动或每周计划任务中运行。命令见 [工程交接](src/docs/handoff.md)。架构入口为 [工程架构](src/docs/architecture.md)。

## 能力边界

产品免费，不实现计费。公网双机/运营商 NAT/对称 NAT、Linux 客户端实机、AV1 特定硬件端到端、物理多屏热插拔、跨机长期音画同步及大规模视频仍需外部验收；本机两小时音视频证据及仍失败的原生 WGC 反复启停资源检查见[工程验收](src/docs/engineering-recovery.md)。本仓库不包含生产部署脚本或生产数据；官方部署说明只描述接入方式，不包含服务器凭据或具体拓扑。

## 第三方组件

第三方 Rust crate 的版本、许可证表达式与源码地址见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。完整许可文本随对应 crate 源码分发；发布包同时附带该声明。

## 许可

本项目尚未声明开源许可证。在明确授权前，保留所有权利。
