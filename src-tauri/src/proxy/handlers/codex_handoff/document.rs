//! Only the local Codex state DB and matching rollout can authorize a directory.
//! No path, command or file name from a proxy request is used for file I/O.
mod commands;

use super::{Progress, Stage};
use crate::codex_state_db::{codex_state_db_is_lockable, codex_state_db_paths};
use crate::proxy::privacy_filter;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};
use uuid::Uuid;

pub(super) const HEADINGS: [&str; 5] = [
    "## 当前总目标与验收标准",
    "## 已完成改动清单",
    "## 已运行验证与真实结果",
    "## 未完成事项与下一步第一条指令",
    "## 关键约束与已排雷结论",
];

pub(super) fn valid_summary(text: &str) -> bool {
    if text.len() > 64 * 1024 || text.contains('\0') {
        return false;
    }
    let mut index = 0;
    let mut content = false;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line.starts_with("## ") {
            if (index != 0 && !content) || HEADINGS.get(index) != Some(&line) {
                return false;
            }
            index += 1;
            content = false;
        } else if index == 0 {
            return false;
        } else {
            content = true;
        }
    }
    index == HEADINGS.len() && content
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Saved {
    Summary,
    Local,
}

#[derive(Clone)]
pub(super) struct Local {
    pub(super) id: Uuid,
    #[cfg(test)]
    pub(super) test_home: Option<PathBuf>,
}

impl Local {
    pub(super) async fn write(
        &self,
        progress: &Progress,
        stage: Stage,
        summary: Option<String>,
    ) -> Result<Saved, ()> {
        let local = self.clone();
        let (calls, tokens) = (progress.calls, progress.input);
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let home = local
                .test_home
                .unwrap_or_else(crate::codex_config::get_codex_config_dir);
            #[cfg(not(test))]
            let home = crate::codex_config::get_codex_config_dir();
            save(&home, local.id, stage, calls, tokens, summary.as_deref()).map_err(|e| {
                log::warn!("[Codex] Cannot save local handoff: {e}");
            })
        })
        .await
        .map_err(|e| log::warn!("[Codex] Handoff worker failed: {e}"))?
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unverified Codex project or unsafe handoff file",
    )
}

fn project(home: &Path, id: Uuid) -> io::Result<(PathBuf, BufReader<File>)> {
    let config = fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    let (cwd, rollout) = codex_state_db_paths(home, &config)
        .into_iter()
        .rev()
        .filter(|path| path.is_file() && codex_state_db_is_lockable(path))
        .find_map(|path| {
            let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
            db.busy_timeout(std::time::Duration::from_millis(500))
                .ok()?;
            db.query_row(
                "SELECT cwd, rollout_path FROM threads WHERE id=?1 AND archived=0",
                [id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .ok()
        })
        .ok_or_else(invalid)?;
    if !Path::new(&cwd).is_absolute() || !Path::new(&rollout).is_absolute() {
        return Err(invalid());
    }
    let root = fs::canonicalize(cwd)?;
    let path = fs::canonicalize(rollout)?;
    if !root.is_dir()
        || root.parent().is_none()
        || !path.is_file()
        || !path.starts_with(home.join("sessions").canonicalize()?)
        || root.starts_with(home.canonicalize()?)
        || !path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.ends_with(&format!("-{id}.jsonl")))
    {
        return Err(invalid());
    }
    let mut file = BufReader::new(File::open(path)?);
    let mut first = String::new();
    file.by_ref().take(2 * 1024 * 1024).read_line(&mut first)?;
    let meta: Value = serde_json::from_str(&first).map_err(|_| invalid())?;
    let details = &meta["payload"];
    let dir = Path::new(details["cwd"].as_str().ok_or_else(invalid)?);
    if meta["type"] != "session_meta"
        || details["id"] != id.to_string()
        || !dir.is_absolute()
        || dir.canonicalize()? != root
        || details["source"].is_object()
    {
        return Err(invalid());
    }
    Ok((root, file))
}

fn save(
    home: &Path,
    id: Uuid,
    stage: Stage,
    calls: u32,
    tokens: u32,
    summary: Option<&str>,
) -> io::Result<Saved> {
    let (root, rollout) = project(home, id)?;
    let target = root.join("HANDOFF.md");
    let (kind, text, saved) = match summary.filter(|s| valid_summary(s)) {
        Some(text) => ("summary", text.to_owned(), Saved::Summary),
        None => {
            let kind = if stage == Stage::Draft {
                "draft"
            } else {
                "local"
            };
            (kind, notes(rollout, &root)?, Saved::Local)
        }
    };
    let text = privacy_filter::global()
        .redact_text(&text, privacy_filter::Placeholders::for_language("zh"));
    let text = format!("# Codex 交接记录\n\n本供应商 HTTP 200 共 {calls} 次，最近输入 {tokens} tokens。仅限本地使用，请勿提交。\n\n{text}\n");
    let digest = Sha256::digest(text.as_bytes());
    let output = format!("<!-- cc-switch {id} {kind} {digest:x} -->\n{text}");

    // Serialize replacements across different sessions working in the same checkout.
    // Persist by rename, never by opening the destination for writing (links).
    static SAVE: Mutex<()> = Mutex::new(());
    let _guard = SAVE.lock().unwrap_or_else(|e| e.into_inner());
    let exists = match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.file_type().is_file() || meta.len() > 2 * 1024 * 1024 {
                return Err(invalid());
            }
            let previous = fs::read(&target)?;
            let mut owned = false;
            if let Some((header, content)) = std::str::from_utf8(&previous)
                .ok()
                .and_then(|s| s.split_once('\n'))
            {
                let hash = Sha256::digest(content.as_bytes());
                if header == format!("<!-- cc-switch {id} summary {hash:x} -->") {
                    return Ok(Saved::Summary);
                }
                owned = ["draft", "local"]
                    .iter()
                    .any(|k| header == format!("<!-- cc-switch {id} {k} {hash:x} -->"));
            }
            if !owned {
                // Preserve user edits and other sessions outside the project.
                let backups = home.join("handoff-backups");
                fs::create_dir_all(&backups)?;
                let mut backup = tempfile::Builder::new()
                    .prefix(&format!("{id}-"))
                    .suffix(".md")
                    .tempfile_in(&backups)?;
                backup.write_all(&previous)?;
                backup.as_file().sync_all()?;
                let (_, path) = backup.keep().map_err(|e| e.error)?;
                log::info!("[Codex] Previous handoff saved in {}", path.display());
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(&root)?;
    tmp.write_all(output.as_bytes())?;
    tmp.as_file().sync_all()?;
    if exists {
        tmp.persist(&target).map_err(|e| e.error)?;
    } else {
        tmp.persist_noclobber(&target).map_err(|e| e.error)?;
    }
    Ok(saved)
}

/// Extract only bounded, user-visible records. Never copy reasoning, complete
/// tool outputs, credential environment variables or the original request body.
fn notes(mut file: BufReader<File>, root: &Path) -> io::Result<String> {
    const TAIL: u64 = 16 * 1024 * 1024;
    let start = file.get_ref().metadata()?.len().saturating_sub(TAIL);
    if start > file.stream_position()? {
        file.seek(SeekFrom::Start(start))?;
        file.skip_until(b'\n')?;
    }
    let mut goals = Vec::new();
    let mut updates = Vec::new();
    let mut changes = Vec::new();
    let mut changed_paths = std::collections::HashSet::new();
    let mut workspace = Vec::new();
    let mut checks = Vec::new();
    for line in file.take(TAIL).lines() {
        let Ok(line) = line else { continue };
        if line.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if event["type"] != "event_msg" {
            continue;
        }
        let payload = &event["payload"];
        let item = if payload["type"] == "item_completed" {
            &payload["item"]
        } else {
            payload
        };
        match item["type"].as_str().unwrap_or_default() {
            "UserMessage" | "user_message" | "AgentMessage" | "agent_message" => {
                let text = item["message"]
                    .as_str()
                    .or_else(|| item["text"].as_str())
                    .or_else(|| item.pointer("/content/0/text").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim();
                if text.is_empty() || text.starts_with('<') || text.starts_with("# AGENTS.md") {
                    continue;
                }
                if matches!(item["type"].as_str(), Some("UserMessage" | "user_message")) {
                    goals.push(short(text, 700));
                } else {
                    updates.push(short(text, 500));
                }
            }
            "FileChange" | "patch_apply_end"
                if item["status"] == "completed" || item["success"] == true =>
            {
                if let Some(files) = item["changes"].as_object() {
                    for (path, change) in files {
                        let path = dunce::simplified(Path::new(path));
                        let path = path.strip_prefix(dunce::simplified(root)).unwrap_or(path);
                        let name = path.to_string_lossy().replace('\\', "/");
                        let action = change["type"].as_str().unwrap_or("change");
                        if changed_paths.insert(name.clone()) {
                            changes.push(short(&format!("{action} {name}"), 300));
                        }
                    }
                }
            }
            "CommandExecution" | "exec_command_end" => {
                commands::record(item, root, &mut checks, &mut workspace);
            }
            _ => {}
        }
    }
    let mut files = recent(&changes, 60, "未提取到已完成的文件操作，请检查工作区。");
    workspace.retain(|path| !changed_paths.contains(path));
    if !workspace.is_empty() {
        files.push_str(
            "\n\n最近一次 Git 工作区快照中的其他路径（可能含先前或他人的改动，需复核）\n",
        );
        files.push_str(&recent(&workspace, 60, ""));
    }
    let sections = [
        if goals.len() > 3 {
            format!("- {}\n{}", goals[0], recent(&goals, 2, ""))
        } else {
            recent(&goals, 3, "请从原会话核对任务目标及验收条件。")
        },
        format!("{files}\n\n最近的进度说明（待核对）\n{}", recent(&updates, 3, "未找到可用的进度说明。")),
        format!("{}\n\n仅列出可核实退出码的近期命令。未记录的检查不能视为已通过。", recent(&checks, 12, "未提取到验证记录。")),
        if root.join(".git").exists() {
            "1. 在项目根目录执行 `git status --short --branch --untracked-files=all`，再用 `git diff` 核对改动。\n2. 对照上述目标和最后的验证结果，优先处理未完成或失败的步骤。"
        } else {
            "1. 阅读本文件列出的改动文件，核对当前内容。\n2. 对照目标和验证结果继续尚未完成的工作。"
        }.to_owned(),
        "本文件由本机会话的部分记录生成，可能遗漏命令行改动和更早的结果。保留用户已有修改，遵守项目规则，核对后再执行命令。".to_owned(),
    ];
    Ok(HEADINGS
        .iter()
        .zip(sections)
        .map(|(heading, body)| format!("{heading}\n\n{body}"))
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn short(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let mut line: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        line.push('…');
    }
    line.replace(['\r', '\n'], " ")
}

fn recent(items: &[String], count: usize, empty: &str) -> String {
    if items.is_empty() {
        return empty.to_owned();
    }
    items[items.len().saturating_sub(count)..]
        .iter()
        .map(|s| format!("- {s}"))
        .collect::<Vec<_>>()
        .join("\n")
}
