import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const [repository, tag, signingMode, outputPath] = process.argv.slice(2);
if (
  !repository ||
  !/^[-.\w]+\/[-.\w]+$/.test(repository) ||
  !tag ||
  !/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(tag) ||
  !["adhoc", "notarized"].includes(signingMode) ||
  !outputPath
) {
  throw new Error(
    "Usage: node scripts/generate-release-notes.mjs <owner/repo> <version-tag> <adhoc|notarized> <output-path>",
  );
}

const root = fileURLToPath(new URL("..", import.meta.url));
const sourceUrl = `https://github.com/${repository}/blob/${tag}`;
const notes = fs
  .readFileSync(path.join(root, "docs/release-notes", `${tag}-zh.md`), "utf8")
  .trim()
  .replace(/\]\((\.\.?\/[^)]+)\)/g, (_, target) => {
    const sourcePath = path.posix.normalize(
      path.posix.join("docs/release-notes", target),
    );
    return `](${sourceUrl}/${sourcePath})`;
  });
if (!notes) throw new Error(`Release notes are empty for ${tag}`);
const macNotice = "> **macOS 仅支持 Apple Silicon（ARM64），不提供 Intel Mac 版本的安装包。**";
const sections = [
  ...(notes.startsWith(macNotice) ? [] : [macNotice, ""]),
  notes,
  "",
  `English: [Release notes](${sourceUrl}/docs/release-notes/${tag}-en.md) · 日本語: [リリースノート](${sourceUrl}/docs/release-notes/${tag}-ja.md)`,
  "",
  "### 下载",
  "",
  `- **macOS**: \`CC-Switch-${tag}-macOS-arm64.dmg\` 或 \`CC-Switch-${tag}-macOS-arm64.zip\`（仅支持 Apple Silicon）`,
  `- **Windows (x86_64)**: \`CC-Switch-${tag}-Windows.msi\` 或 \`CC-Switch-${tag}-Windows-Portable.zip\``,
  `- **Windows (ARM64)**: \`CC-Switch-${tag}-Windows-arm64.msi\` 或 \`CC-Switch-${tag}-Windows-arm64-Portable.zip\``,
  `- **Linux (x86_64)**: \`CC-Switch-${tag}-Linux-x86_64.AppImage\` / \`.deb\` / \`.rpm\``,
  `- **Linux (ARM64)**: \`CC-Switch-${tag}-Linux-arm64.AppImage\` / \`.deb\` / \`.rpm\``,
  "",
  "> `.tar.gz` 为 Tauri updater 自动更新专用，无需手动下载。",
  "",
  "---",
  "",
  `这是 \`${repository}\` 的 fork 发行版。`,
  "",
  "本 fork 从 v4.0.44 起使用独立更新签名密钥。在支持的平台上，已安装本 fork v4.0.44 或更高版本的用户可在应用内升级。更早的 fork 或上游版本需先手动安装以切换更新渠道。",
  "",
  signingMode === "notarized"
    ? "macOS 版本已通过 Apple 代码签名和公证。"
    : "macOS 应用仅作 ad-hoc 签名，未经 Apple 公证；首次打开可能需要在系统设置中允许。",
  "",
];

fs.mkdirSync(path.dirname(outputPath), { recursive: true });
fs.writeFileSync(outputPath, sections.join("\n"), "utf8");
console.log(`Prepared ${tag} release notes at ${outputPath}`);
