//! Extract evidence from completed commands. Never execute a script or follow a
//! redirection. In particular, a successful log viewer says nothing about a test.
use super::short;
use regex::Regex;
use serde_json::Value;
use std::{path::Path, sync::LazyLock};

pub(super) fn record(
    item: &Value,
    root: &Path,
    checks: &mut Vec<String>,
    workspace: &mut Vec<String>,
) {
    let (Some(code), Some(args)) = (item["exit_code"].as_i64(), item["command"].as_array()) else {
        return;
    };
    let Some(program) = args.first().and_then(Value::as_str) else {
        return;
    };
    let shell = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let powershell = matches!(shell.trim_end_matches(".exe"), "pwsh" | "powershell");
    let posix = matches!(shell.as_str(), "sh" | "bash" | "zsh" | "dash");
    let direct;
    let steps = if powershell || posix {
        let [.., flag, script] = args.as_slice() else {
            return;
        };
        let Some(script) = script.as_str() else {
            return;
        };
        if !flag
            .as_str()
            .is_some_and(|f| matches!(f.to_ascii_lowercase().as_str(), "-command" | "-c" | "-lc"))
            || script.len() > 16 * 1024
            || script.contains(['`', '#'])
        {
            return;
        }
        // Decline multiline literals, nesting and ambiguous command boundaries.
        let parts: Vec<_> = script
            .split([';', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts
            .iter()
            .any(|s| s.matches('\'').count() % 2 != 0 || s.matches('"').count() % 2 != 0)
        {
            return;
        }
        parts
    } else {
        direct = args
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        vec![direct.as_str()]
    };
    let Some(&last) = steps.last() else { return };
    let output = item["aggregated_output"].as_str().unwrap_or_default();
    if code == 0 && last.starts_with("git status ") {
        // cwd describes the start of the shell. A location change makes the
        // provenance of even a well-formed status block uncertain.
        if steps.iter().any(|step| {
            matches!(
                step.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                "cd" | "chdir"
                    | "pushd"
                    | "popd"
                    | "set-location"
                    | "push-location"
                    | "pop-location"
            )
        }) {
            return;
        }
        if let Some(paths) = status_paths(item, root, last, output) {
            *workspace = paths;
        }
        return;
    }
    let Some(commands) = verified(&steps, powershell, code) else {
        return;
    };
    for command in commands {
        if let Some(cmd) = validation(command) {
            let status = if code == 0 { "通过" } else { "失败" };
            let mut line = format!("{status}（退出码 {code}） `{}`", short(cmd, 512));
            if code != 0 {
                if let Some(error) = output
                    .lines()
                    .find(|l| l.to_ascii_lowercase().contains("error") || l.contains("FAILED"))
                {
                    line.push_str(&format!("  {}", short(error, 300)));
                }
            }
            checks.push(line);
        }
    }
}

// Only the final command owns the shell's exit code. Also recognize the common
// PowerShell pattern "test; $rc=$LASTEXITCODE; Get-Content ...; exit $rc".
// A zero exit through a guarded chain proves every guarded step succeeded.
// On failure we cannot tell which exit ran, so report none of that chain.
fn verified<'a>(steps: &[&'a str], powershell: bool, code: i64) -> Option<Vec<&'a str>> {
    static GUARD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^if\s*\(\s*(\$\w+)\s*\)\s*\{\s*exit\s+(\$\w+)\s*\}$").unwrap()
    });
    let mut commands = Vec::new();
    let mut saved = None;
    let mut prev = None;
    for (i, &step) in steps.iter().enumerate() {
        let last = i + 1 == steps.len();
        let lower = step.to_ascii_lowercase();
        if powershell {
            if let Some((name, value)) = lower.split_once('=') {
                if value.trim() == "$lastexitcode"
                    && name.trim().strip_prefix('$').is_some_and(|s| {
                        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    })
                {
                    saved = Some((name.trim().to_owned(), prev?));
                    prev = None;
                    continue;
                }
            }
            if lower.starts_with("get-content ") && !step.contains(['|', '&', '(', ')', '{', '}']) {
                prev = None;
                continue;
            }
            let exit = if let Some(guard) = GUARD.captures(&lower) {
                if code != 0 || guard[1] != guard[2] {
                    return None;
                }
                Some(guard.get(1)?.as_str())
            } else if last {
                lower.strip_prefix("exit ").map(str::trim)
            } else {
                None
            };
            if let Some(name) = exit {
                let cmd = if name == "$lastexitcode" {
                    prev?
                } else {
                    let (var, command) = saved.take()?;
                    if var != name {
                        return None;
                    }
                    command
                };
                commands.push(cmd);
                prev = None;
                continue;
            }
        }
        if step.contains(['{', '}'])
            || lower
                .split_whitespace()
                .any(|s| matches!(s, "exit" | "return" | "throw"))
        {
            return None;
        }
        saved = None;
        prev = Some(step);
        if last {
            commands.push(step);
        }
    }
    Some(commands)
}

fn validation(step: &str) -> Option<&str> {
    static LOG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\s+(?:\*|[12])?>>?\s*(?:"[^"]+"|'[^']+'|[^\s|&;<>]+)(?:\s+2>&1)?$"#).unwrap()
    });
    let cmd = LOG
        .find(step)
        .map_or(step, |m| step[..m.start()].trim_end());
    let lower = cmd.to_ascii_lowercase();
    if cmd.contains(['\n', '\r', ';', '|', '&', '<', '>', '$', '`'])
        || ![
            "cargo test",
            "cargo check",
            "cargo build",
            "cargo clippy",
            "cargo fmt",
            "cargo nextest",
            "pnpm ",
            "npm ",
            "yarn ",
            "pytest",
            "go test",
            "git diff --check",
            "make ",
            "python -m pytest",
            "dotnet test",
            "bun test",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || (lower.starts_with("cargo fmt") && !lower.contains("--check"))
        || [
            "token", "password", "secret", "api_key", "api-key", "publish", "login", "--write",
        ]
        .iter()
        .any(|key| lower.contains(key))
    {
        return None;
    }
    Some(cmd)
}

// A branch header separates git's output from earlier commands in the same
// shell. Only use a final, complete short status at the verified project root.
fn status_paths(item: &Value, root: &Path, cmd: &str, output: &str) -> Option<Vec<String>> {
    let cwd = item["cwd"].as_str()?;
    let cwd = if cwd.starts_with("file:") {
        url::Url::parse(cwd).ok()?.to_file_path().ok()?
    } else {
        cwd.into()
    };
    if dunce::simplified(&cwd) != dunce::simplified(root)
        || !matches!(
            cmd,
            "git status --short --branch" | "git status --short --branch --untracked-files=all"
        )
    {
        return None;
    }
    let mut paths = Vec::new();
    for line in output.lines().rev().map(str::trim_end) {
        if line.starts_with("## ") {
            paths.reverse();
            return Some(paths);
        }
        let (status, path) = line.split_at_checked(3)?;
        if !status.ends_with(' ')
            || status == "   "
            || !status.chars().all(|c| " MADRCUT?".contains(c))
        {
            return None;
        }
        if paths.len() < 60
            && path.len() <= 300
            && !path.is_empty()
            && path
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-/".contains(c))
            && path.split('/').all(|s| s != "..")
            && !path.starts_with('/')
        {
            paths.push(path.to_owned());
        }
    }
    None
}
