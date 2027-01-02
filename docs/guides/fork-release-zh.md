# Fork 发布配置

正式发布由 `.github/workflows/release.yml` 完成。所有平台的更新包都必须使用
`src-tauri/tauri.conf.json` 中公钥对应的私钥签名；发布前会用该公钥验证每个更新包。
缺少密钥时会在编译前报错，不会关闭更新签名后继续发布。

## 更新签名

在仓库 Settings → Secrets and variables → Actions 配置仓库级 Secrets：

- `TAURI_SIGNING_PRIVATE_KEY`：Tauri signer 生成的私钥。
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`：对应的私钥密码。

首次为 fork 配置时，用 `pnpm tauri signer generate --write-keys <仓库外的备份路径>`
生成独立密钥，将 `.pub` 文件中的公钥写入 `plugins.updater.pubkey`。私钥和密码应在
仓库外妥善备份，不能提交到 Git 或打印到构建日志。已发布后应继续使用同一密钥。

本 fork 从 v4.0.44 起使用独立公钥，更新地址指向本仓库的 Release。旧版 fork 和
上游发行版需先手动安装本版，不能依靠原有公钥直接跨到本 fork 的更新渠道。

## macOS 签名模式

仓库级 Actions Variable `MACOS_SIGNING_MODE` 支持：

- `adhoc`：使用 ad-hoc 应用签名，不需要 Apple 开发者证书或公证。发布说明会明确
  标注未经 Apple 公证；首次打开可能需要在系统设置中允许。Tauri 更新包仍使用
  上述独立私钥签名。
- `notarized`（未设置变量时的默认值）：要求配置完整的 Apple 凭据，执行代码签名、
  公证及验证。需要仓库级 Secrets：`APPLE_CERTIFICATE`、
  `APPLE_CERTIFICATE_PASSWORD`、`KEYCHAIN_PASSWORD`、`APPLE_ID`、
  `APPLE_PASSWORD`、`APPLE_TEAM_ID`。

两种签名模式均只构建 Apple Silicon（ARM64）版应用、DMG、ZIP 及签名更新包。
安装包文件名含有 `-macOS-arm64`。发布前会检查应用只包含 ARM64 架构。
自动更新清单中 macOS 只使用 `darwin-aarch64`，不向 Intel Mac 分发更新。

## 重新发布失败的版本

只同步源码、不构建安装包或发布版本时，保持现有版本号，并在推送到 main 的最后一个
提交消息中包含 `[skip release]`。Build Packages 和 Auto Release 将跳过任务，
常规 CI 仍执行检查与测试。不要创建版本标签或手动运行 Release；手动运行 Auto Release
仍按原有流程执行，不受该提交标记影响。

Auto Release 会在创建新标签前检查 `src/whats-new/<版本>.json` 和
`docs/release-notes/v<版本>-{zh,en,ja}.md`。缺少文件或内容为空时，不会创建标签。
补齐后可沿用该版本号推送到 main。

Release 工作流手动运行默认为干跑。正式发布需选择版本标签并设置 `publish=true`。重新运行
旧作业仍然使用旧提交和旧工作流。普通 main 推送只自动派发新建标签；已有标签尚未
发布时，可手动运行 Auto Release 重试，活动中的发布任务会阻止重复派发。

若 Windows、Linux 四个平台已经成功，仅 macOS 因 runner 容量不足而无法完成，可从
默认分支手动运行 Release，设置 `release_tag` 为原版本标签、`source_run_id` 为原
Release 运行编号，并设置 `publish=true`。恢复流程
核对标签提交、原运行及四份产物，只补建 macOS，然后执行完整的验签与发布检查。
常规发布使用 Apple Silicon 构建机。恢复流程使用单独的 Intel 构建机队列交叉编译
同一份 ARM64 应用，上传前用 `lipo` 检查应用只含 `arm64`，不生成 Intel 安装包。
源码始终固定到原标签对应的提交。恢复时不移动标签，也不混用其他版本的安装包。

源码本身需要修复时，应升级版本并创建新标签。已发布标签和更新密钥不得随意替换。

发布前会检查摘要、所有平台更新签名及清单完整性。只有全部构建、打包和验签成功，
才上传 Release 和 `latest.json`。
