use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
};

#[derive(Default)]
pub struct RuntimeConfig {
    pub runtime_kind: String,
    pub model: String,
    pub program: String,
    pub arguments: String,
    pub directory: String,
    pub wake_on_direct: bool,
    pub wake_on_mention: bool,
    pub wake_on_assignment: bool,
    pub wake_on_thread_reply: bool,
    pub wake_on_task_comment: bool,
    pub wake_on_reminder: bool,
    pub wake_on_artifact: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WakeState {
    Disabled,
    Ready,
    Paused,
}

pub struct RuntimeSummary {
    pub runtime_kind: String,
    pub model: String,
    pub program: String,
    pub directory: String,
    pub wakes: WakeState,
}

pub struct AgentWake {
    pub member: i64,
    pub id: i64,
    pub kind: String,
    pub target: String,
    pub message: Option<i64>,
    pub task: Option<i64>,
    pub comment: Option<i64>,
    pub reminder: Option<i64>,
    pub reminder_revision: Option<i64>,
    pub artifact: Option<i64>,
    pub artifact_comment: Option<i64>,
    pub artifact_review: Option<i64>,
}

pub fn worker_command(
    program: &str,
    arguments: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    directory: Option<&Path>,
    workspace: &Path,
    handle: &str,
    cli: &Path,
) -> io::Result<Command> {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .env("RAFT_WORKSPACE", std::path::absolute(workspace)?)
        .env("RAFT_AGENT", handle)
        .env("RAFT_CLI", std::path::absolute(cli)?)
        .env_remove("RAFT_WAKE_TARGET")
        .env_remove("RAFT_WAKE_EVENT_ID")
        .env_remove("RAFT_WAKE_KIND")
        .env_remove("RAFT_WAKE_MESSAGE_ID")
        .env_remove("RAFT_WAKE_TASK_ID")
        .env_remove("RAFT_WAKE_COMMENT_ID")
        .env_remove("RAFT_WAKE_REMINDER_ID")
        .env_remove("RAFT_WAKE_REMINDER_REVISION")
        .env_remove("RAFT_WAKE_ARTIFACT_ID")
        .env_remove("RAFT_WAKE_ARTIFACT_COMMENT_ID")
        .env_remove("RAFT_WAKE_ARTIFACT_REVIEW_ID");
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    Ok(command)
}

pub fn log_path(workspace: &Path, member: i64) -> PathBuf {
    workspace.with_added_extension(format!("agent-{member}.log"))
}

pub fn worker_log_tail(workspace: &Path, member: i64) -> io::Result<Option<String>> {
    const LIMIT: u64 = 16 * 1024;
    let mut file = match File::open(log_path(workspace, member)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let start = file.metadata()?.len().saturating_sub(LIMIT);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

pub struct ManagedWorker {
    child: Child,
    _lease: WorkerLease,
    pub wake: Option<AgentWake>,
}

pub struct WorkerLease {
    member: i64,
    log_path: PathBuf,
    _lock: File,
}

impl WorkerLease {
    pub fn reserve(workspace: &Path, member: i64) -> io::Result<Self> {
        let log_path = log_path(workspace, member);
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(log_path.with_added_extension("lock"))?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "This worker is already running in another session.",
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(Self {
            member,
            log_path,
            _lock: lock,
        })
    }

    pub fn start(
        self,
        config: &RuntimeConfig,
        workspace: &Path,
        handle: &str,
        cli: &Path,
        wake: Option<AgentWake>,
    ) -> io::Result<ManagedWorker> {
        let directory = (!config.directory.is_empty()).then(|| Path::new(&config.directory));
        let runtime_kind = if config.runtime_kind.trim().is_empty() {
            "custom"
        } else {
            config.runtime_kind.trim()
        };
        let args: Vec<String> = if runtime_kind == "custom" {
            config.arguments.lines().map(str::to_owned).collect()
        } else {
            let prompt = crate::oar::build_wake_prompt(handle, cli, workspace, wake.as_ref());
            crate::oar::build_arguments(runtime_kind, &config.model, &config.arguments, &prompt)
        };
        let mut command =
            worker_command(&config.program, &args, directory, workspace, handle, cli)?;
        command.env("OAR_RUNTIME", runtime_kind);
        if !config.model.trim().is_empty() {
            command.env("OAR_MODEL", config.model.trim());
        } else {
            command.env_remove("OAR_MODEL");
        }
        if let Some(event) = &wake {
            command
                .env("RAFT_WAKE_TARGET", &event.target)
                .env("RAFT_WAKE_KIND", &event.kind)
                .env("RAFT_WAKE_EVENT_ID", event.id.to_string());
            if let Some(message) = event.message {
                command.env("RAFT_WAKE_MESSAGE_ID", message.to_string());
            }
            if let Some(task) = event.task {
                command.env("RAFT_WAKE_TASK_ID", task.to_string());
            }
            if let Some(comment) = event.comment {
                command.env("RAFT_WAKE_COMMENT_ID", comment.to_string());
            }
            if let Some(artifact) = event.artifact {
                command.env("RAFT_WAKE_ARTIFACT_ID", artifact.to_string());
            }
            if let Some(comment) = event.artifact_comment {
                command.env("RAFT_WAKE_ARTIFACT_COMMENT_ID", comment.to_string());
            }
            if let Some(review) = event.artifact_review {
                command.env("RAFT_WAKE_ARTIFACT_REVIEW_ID", review.to_string());
            }
            if let (Some(reminder), Some(revision)) = (event.reminder, event.reminder_revision) {
                command
                    .env("RAFT_WAKE_REMINDER_ID", reminder.to_string())
                    .env("RAFT_WAKE_REMINDER_REVISION", revision.to_string());
            }
        }
        let log = File::create(&self.log_path)?;
        let errors = log.try_clone()?;
        command.stdin(Stdio::null()).stdout(log).stderr(errors);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn()?;
        let _ = crate::oar::append_turn_record(
            workspace,
            self.member,
            &crate::oar::TurnRecord {
                timestamp_utc: crate::reminders::now(),
                runtime: runtime_kind.to_owned(),
                model: config.model.trim().to_owned(),
                wake_id: wake.as_ref().map(|event| event.id),
                wake_kind: wake.as_ref().map(|event| event.kind.clone()),
                wake_target: wake.as_ref().map(|event| event.target.clone()),
                pid: child.id(),
                status: "started".into(),
            },
        );
        Ok(ManagedWorker {
            child,
            _lease: self,
            wake,
        })
    }
}

impl ManagedWorker {
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_none() {
            if let Err(error) = self.child.kill()
                && self.child.try_wait()?.is_none()
            {
                return Err(error);
            }
            self.child.wait()?;
        }
        Ok(())
    }
}

impl Drop for ManagedWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
