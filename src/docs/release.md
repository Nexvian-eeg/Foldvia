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
| `windows` | `Foldvia-windows-x64.zip`、`Foldvia-server-windows-x64.zip` |
| `linux` | `Foldvia-server-linux-x64.tar.gz` |
| `publish` | 汇总 `SHA256SUMS.txt`，将草稿 Release 正式发布并设为 latest |

Windows 客户端包内为 `foldvia-client.exe`，服务端包内为 `foldvia-server.exe` / `foldvia-server`。发布包内附带简短安装说明，不重命名构建产物，保证 Cargo、文件属性与发布包一致。

## 协议兼容

- 客户端与服务端必须使用同一构建版本；线协议为 v5。
- 发布说明必须明确当前协议版本和最低兼容版本，避免用户升级后无法连接旧服务端。
- 更新检查只面向客户端；服务端升级由运维流程单独完成。

## 完整性与回滚

- GitHub Release 资产附带 `SHA256SUMS.txt`；GitHub 同时提供资产 `digest`。
- 软件更新在下载后校验 SHA-256、大小和 ZIP 格式，当前由用户手动安装。
- 发布失败或需要回滚时，保留旧 Release 资产与数据备份；不要覆盖已发布的正式产物。
- `dist/` 中的历史发布产物未经授权不得修改或清理。

## 本地打包检查

```powershell
cd src
cargo build --workspace --release --locked
Get-Item target/release/foldvia-client.exe, target/release/foldvia-server.exe
```

检查 Windows 文件属性中的产品名、文件说明、版本和图标，确认客户端窗口标题、任务栏图标、关于页面与更新界面均显示 Foldvia 品牌。

## 首次发布

仓库当前没有正式 Release。首个计划版本为 `0.1.0`，发布说明应标注为公开预览版，并保留文档中尚未验收的环境边界（AV1 特定硬件、公网对称 NAT、Linux 客户端实机、长时间稳定性等）。
