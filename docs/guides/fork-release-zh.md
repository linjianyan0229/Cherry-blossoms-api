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

两种模式都会构建包含 ARM64 与 x86_64 的 universal 应用、DMG、ZIP 及签名更新包。

## 重新发布失败的版本

工作流手动运行默认为干跑；正式发布需选择版本标签并设置 `publish=true`。重新运行
旧作业仍然使用旧提交。修改工作流或源码后，应确认该版本尚无已发布 Release，再将
未发布标签更新到修复提交并重新触发。已经发布的标签和更新密钥不得随意替换。

发布前会检查摘要、所有平台更新签名及清单完整性。只有全部构建、打包和验签成功，
才上传 Release 和 `latest.json`。
