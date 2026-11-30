#![forbid(unsafe_code)]

pub mod agent_runtime;
pub mod artifacts;
pub mod knowledge;
pub mod mentions;
pub mod oar;
pub mod pdf_text;
pub mod quote_reply;
pub mod references;
pub mod reminders;
pub mod server_interop;
pub mod workspace;
pub mod workspace_directory;

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use workspace::Workspace;

pub fn workspace_path() -> PathBuf {
    if let Some(path) = std::env::var_os("RAFT_WORKSPACE") {
        return path.into();
    }
    local_workspaces()
        .active()
        .unwrap_or_else(default_workspace_path)
}

pub fn local_workspaces() -> workspace_directory::LocalWorkspaces {
    workspace_directory::LocalWorkspaces::new(
        default_workspace_path().with_file_name("workspaces.sqlite3"),
    )
}

pub fn default_workspace_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_DATA_HOME"))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::home_dir().map(|path| {
                if cfg!(target_os = "macos") {
                    path.join("Library/Application Support")
                } else {
                    path.join(".local/share")
                }
            })
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("raft-rune").join("workspace.sqlite3")
}

pub fn open_workspace(path: &Path) -> Result<Workspace, Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    Ok(Workspace::open(path)?)
}

pub fn save_attachment_to(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.persist_noclobber(path).map_err(|error| error.error)?;
    Ok(())
}
