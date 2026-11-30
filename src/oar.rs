//! Open Agent Runtime (OAR) adapter registry, installation discovery,
//! headless wake-prompt builder, and JSONL turn record stream.
//!
//! Reference: https://github.com/botiverse/oar

use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::agent_runtime::AgentWake;

/// Metadata for an OAR-supported coding-agent harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OarRuntimeSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub executables: &'static [&'static str],
    pub headless_args: &'static [&'static str],
    pub model_flag: Option<&'static str>,
}

/// Complete catalog of OAR-compatible coding-agent harnesses plus `custom`.
pub const RUNTIMES: &[OarRuntimeSpec] = &[
    OarRuntimeSpec {
        id: "custom",
        display_name: "Custom executable",
        executables: &[],
        headless_args: &[],
        model_flag: None,
    },
    OarRuntimeSpec {
        id: "claude",
        display_name: "Claude Code",
        executables: &["claude"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "codex",
        display_name: "Codex",
        executables: &["codex"],
        headless_args: &["exec", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "opencode",
        display_name: "OpenCode",
        executables: &["opencode"],
        headless_args: &["run", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "cursor",
        display_name: "Cursor Agent",
        executables: &["cursor-agent", "agent"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "antigravity",
        display_name: "Antigravity",
        executables: &["agy", "antigravity"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "pi",
        display_name: "Pi",
        executables: &["pi"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "codebuddy",
        display_name: "CodeBuddy Code",
        executables: &["codebuddy"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "kimi",
        display_name: "Kimi CLI",
        executables: &["kimi"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "qwen",
        display_name: "Qwen Code",
        executables: &["qwen"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "factory",
        display_name: "Factory Droid",
        executables: &["droid", "factory"],
        headless_args: &["exec", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "devin",
        display_name: "Devin",
        executables: &["devin"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "dsh",
        display_name: "DeepSeek Harness",
        executables: &["dsh"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
    OarRuntimeSpec {
        id: "grok",
        display_name: "Grok CLI",
        executables: &["grok"],
        headless_args: &["-p", "{prompt}"],
        model_flag: Some("--model"),
    },
];

pub fn lookup(id: &str) -> Option<&'static OarRuntimeSpec> {
    let clean = id.trim().to_ascii_lowercase();
    RUNTIMES.iter().find(|spec| spec.id == clean)
}

pub fn display_name(id: &str) -> &'static str {
    lookup(id).map_or("Custom executable", |spec| spec.display_name)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OarInstallation {
    pub id: String,
    pub display_name: String,
    pub installed: bool,
    pub executable: Option<String>,
}

/// Discover installed OAR coding-agent harnesses on this machine by probing `PATH`.
pub fn discover_installations() -> Vec<OarInstallation> {
    let path_var = std::env::var_os("PATH");
    let dirs: Vec<PathBuf> = path_var
        .as_deref()
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();
    discover_in_dirs(&dirs)
}

pub fn discover_in_dirs(dirs: &[PathBuf]) -> Vec<OarInstallation> {
    RUNTIMES
        .iter()
        .filter(|spec| spec.id != "custom")
        .map(|spec| {
            let found = spec
                .executables
                .iter()
                .find_map(|name| find_executable_in_dirs(name, dirs));
            OarInstallation {
                id: spec.id.to_owned(),
                display_name: spec.display_name.to_owned(),
                installed: found.is_some(),
                executable: found.map(|p| p.display().to_string()),
            }
        })
        .collect()
}

fn find_executable_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let extensions: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    for dir in dirs {
        for ext in extensions {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Build an actionable, deterministic wake prompt for an OAR coding-agent harness.
pub fn build_wake_prompt(
    handle: &str,
    cli: &Path,
    workspace: &Path,
    wake: Option<&AgentWake>,
) -> String {
    let cli_str = cli.display();
    let ws_str = workspace.display();
    let Some(event) = wake else {
        return format!(
            "You are Raft agent @{handle} on workspace {ws_str}. Check your inbox using `{cli_str} inbox check` and respond to any unread items."
        );
    };
    let read_hint = match event.kind.as_str() {
        "direct" | "mention" | "thread" => match event.message {
            Some(id) => format!(
                "`{cli_str} message read --target \"{}\" --id {id}`",
                event.target
            ),
            None => format!("`{cli_str} message read --target \"{}\"`", event.target),
        },
        "assignment" => format!("`{cli_str} task read \"{}\"`", event.target),
        "task_comment" => match event.comment {
            Some(id) => format!("`{cli_str} task read \"{}\" --id {id}`", event.target),
            None => format!("`{cli_str} task read \"{}\"`", event.target),
        },
        "reminder" => match (event.reminder, event.reminder_revision) {
            (Some(id), Some(rev)) => format!(
                "`{cli_str} reminder show --id {id}` and acknowledge with `{cli_str} reminder ack --id {id} --revision {rev}`"
            ),
            _ => format!("`{cli_str} reminder show --id \"{}\"`", event.target),
        },
        "artifact" => match (event.artifact_review, event.artifact_comment) {
            (Some(review), _) => format!(
                "`{cli_str} artifact comments \"{}\" --review {review}`",
                event.target
            ),
            (None, Some(comment)) => format!(
                "`{cli_str} artifact comments \"{}\" --comment {comment}`",
                event.target
            ),
            _ => format!("`{cli_str} artifact read \"{}\"`", event.target),
        },
        _ => format!("`{cli_str} inbox check`"),
    };
    format!(
        "You are Raft agent @{handle}. Wake event #{} ({}) on target {}. Inspect with {read_hint} and take the appropriate action.",
        event.id, event.kind, event.target
    )
}

/// Expand the runtime preset arguments, inserting `--model <model>` when configured
/// and substituting `{prompt}` with the wake prompt.
pub fn build_arguments(
    runtime_kind: &str,
    model: &str,
    extra_arguments: &str,
    prompt: &str,
) -> Vec<String> {
    let extra: Vec<String> = extra_arguments
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let Some(spec) = lookup(runtime_kind) else {
        return extra;
    };
    if spec.id == "custom" {
        return extra;
    }
    let mut args = Vec::new();
    if let Some(flag) = spec.model_flag
        && !model.trim().is_empty()
    {
        args.push(flag.to_owned());
        args.push(model.trim().to_owned());
    }
    args.extend(extra);
    for token in spec.headless_args {
        if *token == "{prompt}" {
            args.push(prompt.to_owned());
        } else {
            args.push((*token).to_owned());
        }
    }
    args
}

/// Structured OAR turn record persisted per agent as JSONL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub timestamp_utc: i64,
    pub runtime: String,
    pub model: String,
    pub wake_id: Option<i64>,
    pub wake_kind: Option<String>,
    pub wake_target: Option<String>,
    pub pid: u32,
    pub status: String,
}

pub fn record_stream_path(workspace: &Path, member: i64) -> PathBuf {
    workspace.with_added_extension(format!("agent-{member}.oar.jsonl"))
}

pub fn append_turn_record(workspace: &Path, member: i64, record: &TurnRecord) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(record_stream_path(workspace, member))?;
    let line = serde_json::to_string(record).map_err(io::Error::other)?;
    writeln!(file, "{line}")
}

pub fn read_turn_records(
    workspace: &Path,
    member: i64,
    limit: usize,
) -> io::Result<Vec<TurnRecord>> {
    let file = match File::open(record_stream_path(workspace, member)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut records = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if let Ok(record) = serde_json::from_str::<TurnRecord>(&line) {
            records.push(record);
        }
    }
    if records.len() > limit {
        records.drain(..records.len() - limit);
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oar_discovers_installed_binaries_and_builds_headless_invocations() {
        let dir = tempfile::tempdir().unwrap();
        let fake_claude = dir.path().join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        std::fs::write(&fake_claude, b"").unwrap();
        let found = discover_in_dirs(&[dir.path().to_path_buf()]);
        let claude = found.iter().find(|r| r.id == "claude").unwrap();
        assert!(claude.installed);
        assert!(claude.executable.as_deref().unwrap().contains("claude"));
        let codex = found.iter().find(|r| r.id == "codex").unwrap();
        assert!(!codex.installed);

        let wake = AgentWake {
            member: 2,
            id: 42,
            kind: "mention".into(),
            target: "#general".into(),
            message: Some(99),
            task: None,
            comment: None,
            reminder: None,
            reminder_revision: None,
            artifact: None,
            artifact_comment: None,
            artifact_review: None,
        };
        let prompt = build_wake_prompt(
            "reviewer",
            Path::new("raft"),
            Path::new("workspace.sqlite3"),
            Some(&wake),
        );
        assert!(prompt.contains("Wake event #42 (mention)"));
        assert!(prompt.contains("--id 99"));

        let args = build_arguments("codex", "gpt-5.4", "--full-auto", &prompt);
        assert_eq!(args[0], "--model");
        assert_eq!(args[1], "gpt-5.4");
        assert_eq!(args[2], "--full-auto");
        assert_eq!(args[3], "exec");
        assert_eq!(args[4], prompt);

        // Record stream round-trip
        let ws = dir.path().join("workspace.sqlite3");
        let rec = TurnRecord {
            timestamp_utc: 1_700_000_000,
            runtime: "codex".into(),
            model: "gpt-5.4".into(),
            wake_id: Some(42),
            wake_kind: Some("mention".into()),
            wake_target: Some("#general".into()),
            pid: 1234,
            status: "started".into(),
        };
        append_turn_record(&ws, 2, &rec).unwrap();
        let records = read_turn_records(&ws, 2, 10).unwrap();
        assert_eq!(records, vec![rec]);
    }
}
