# 发布流程

正式发布由版本 Tag 触发，日常 CI 与发布流程分离。

## 版本与标签

1. 在 `src/Cargo.toml` 修改 Workspace `version`（SemVer）。
2. 更新 `src/docs/updates.md` 或发布说明中的版本信息。
3. 完成本轮门禁并合并到 `main`。
4. 创建并推送标签：`git tag v0.1.0 && git push origin v0.1.0`。

`.github/workflows/release.yml` 会校验标签与 Workspace 版本完全一致；不一致时停止发布。

## 工作流

| Job | 产物 |
| --- | --- |
| `prepare` | 校验版本并创建/刷新草稿 Release 与安装说明 |
| `windows` | `Foldvia-Setup-<version>-x64.exe`、`Foldvia-Setup-<version>-x64.exe.sig`、`Foldvia-windows-x64.zip`、`Foldvia-server-windows-x64.zip` |
| `linux` | `Foldvia-server-linux-x64.tar.gz` |
| `publish` | 汇总 `SHA256SUMS.txt`，将草稿 Release 正式发布并设为 latest |

Windows 客户端同时发布安装包与便携版：安装包由 `src/packaging/foldvia-client.iss` 通过 Inno Setup 编译，是应用内自动更新的唯一载体；ZIP 解压后运行 `foldvia-client.exe`，不参与自动更新。安装包内为 `foldvia-client.exe` 与 `THIRD_PARTY_NOTICES.md`，不重命名构建产物。

Linux x64 包采用 Ubuntu 24.04 的 GNU 工具链构建，包内 README 记录构建环境的 glibc 版本。本轮 Ubuntu CI 的运行测试不代表所有发行版或较旧 glibc 已验收；部署前核对动态加载器/系统库兼容性，其他发行版需用其环境构建或另做运行验收。

## 更新签名

- 安装包使用 Ed25519 分离签名，签名文件为 `<安装包>.sig`（hex 编码）。
- 签名消息为 `b"foldvia-update-v1\0" || 版本 || 0 || SHA-256(安装包)`，把发布版本与安装包摘要绑定；客户端内嵌对应公钥。
- 私钥以 32 字节 hex 种子存放在 GitHub Actions Secret `FOLDVIA_UPDATE_SIGNING_KEY`；缺失或格式错误时 Windows 发布 job 直接失败，禁止发布未签名安装包。
- 私钥只在独立的签名步骤中注入，构建与 Inno 编译步骤不继承该环境变量；签名后发布流程会扫描产物，确认私钥未进入任何上传文件。
- 本地长期保存的私钥不得放在工程目录（包括 `.tmp`）。当前维护副本位于 `%USERPROFILE%\.foldvia\secrets\update-signing-key.hex`，目录与文件 ACL 仅授予当前用户，并应另做离线加密备份。
- 本地密钥生成与签名使用 `foldvia-release-tool`：

```powershell
$key = Join-Path $env:USERPROFILE '.foldvia\secrets\update-signing-key.hex'
cargo run -p foldvia-release-tool -- keygen $key
$env:FOLDVIA_UPDATE_SIGNING_KEY = (Get-Content $key -Raw).Trim()
cargo run -p foldvia-release-tool -- sign dist\Foldvia-Setup-0.1.0-x64.exe 0.1.0
cargo run -p foldvia-release-tool -- verify dist\Foldvia-Setup-0.1.0-x64.exe dist\Foldvia-Setup-0.1.0-x64.exe.sig 0.1.0 <公钥hex>
```

私钥不得提交仓库。密钥轮换流程：先发布一个同时信任旧、新公钥的客户端（更新 `UPDATE_PUBLIC_KEYS`），再把 CI 中的签名私钥切换为新密钥；旧客户端只信任旧密钥，因此切换前必须完成客户端升级窗口。

## 协议兼容

- 客户端与服务端必须使用同一构建版本；线协议为 v6。
- 发布说明必须明确当前协议版本和最低兼容版本，避免用户升级后无法连接旧服务端。
- 更新检查只面向客户端；服务端升级由运维流程单独完成。

## 完整性与回滚

- GitHub Release 资产附带 `SHA256SUMS.txt`；GitHub 同时提供资产 `digest`。
- 应用内更新在下载后校验大小、`MZ` 格式、SHA-256 与 Ed25519 签名，任一失败即拒绝使用；执行前重新校验摘要并锁定安装包，缩小学验与执行之间的替换窗口。
- 安装包未做 Authenticode 代码签名，UAC/SmartScreen 可能提示未知发布者；发布说明应明确这一点。
- 发布失败或需要回滚时，保留旧 Release 资产与数据备份；不要覆盖已发布的正式产物。
- `dist/` 中的历史发布产物未经授权不得修改或清理。

## 本地打包检查

```powershell
cd src
cargo build --workspace --release --locked
Get-Item target/release/foldvia-client.exe, target/release/foldvia-server.exe
$version = python -c "import tomllib; print(tomllib.load(open('Cargo.toml', 'rb'))['workspace']['package']['version'])"
& "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe" "/DAppVersion=$version" packaging\foldvia-client.iss
```

检查 Windows 文件属性中的产品名、文件说明、版本和图标，确认客户端窗口标题、任务栏图标、关于页面与更新界面均显示 Foldvia 品牌。开发包默认生成在 `src/target/installer`。发布流程重新下载草稿中的 EXE 和 SIG，再用 `foldvia-release-tool verify-release <exe> <sig> <version>` 检查更新器的编译期信任根。

## 首次发布

2026-12-03 的官方 latest API 检查返回 404，尚无可供正式更新验收的 Release。首发版本以发布时的 Workspace 为准，发布说明应保留尚未验收的环境边界（AV1 特定硬件、公网对称 NAT、Linux 客户端实机等），并区分本机专项与真实用户部署证据。

安装器修改后可执行 `pwsh -File tools/installer_smoke.ps1`。脚本从同一源码构建私有 AppId、独立 AppName、普通用户权限的隔离包，省略安装后启动程序的 `[Run]` 项，自启动清理使用私有测试注册表键。它验证非法/不可写确认、退出超时、安装、覆盖修复、文件一致性及外部资料保留；同时验证私有桌面/开始菜单快捷方式的创建与删除、既有正式快捷方式不变，以及只清理匹配安装路径的自启动值，最后仅卸载该隔离身份。仅改自启动/快捷方式时可用 `-StartupCleanupOnly` 复用未受影响的失败保护证据。它不验证真实 UAC、正式安装注册项或安装后原用户自动重启；这些应在可回滚 Windows 环境中另验，不能用 lowest 包宣称通过。
