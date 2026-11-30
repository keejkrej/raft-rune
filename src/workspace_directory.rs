use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};

use crate::{
    references::WorkspaceTarget,
    workspace::{LOCAL_MEMBER_ID, Workspace},
};

const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

#[derive(Clone)]
pub struct LocalWorkspaces {
    index: PathBuf,
}

impl LocalWorkspaces {
    pub fn new(index: PathBuf) -> Self {
        Self { index }
    }

    pub fn recent(&self) -> Result<Vec<PathBuf>, Box<dyn Error>> {
        if !self.index.try_exists()? {
            return Ok(Vec::new());
        }
        let db = Connection::open_with_flags(&self.index, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_secs(2))?;
        let paths = db
            .prepare("SELECT path FROM local_workspaces ORDER BY recent DESC LIMIT 12")?
            .query_map([], |row| Ok(PathBuf::from(row.get::<_, String>(0)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(paths)
    }

    pub fn active(&self) -> Option<PathBuf> {
        self.recent()
            .ok()?
            .into_iter()
            .find(|path| path.is_file() && Workspace::is_workspace_file(path).unwrap_or(false))
    }

    /// Check recent databases without migrating them or changing the active workspace.
    pub fn recent_with_link(
        &self,
        workspace: &str,
        target: WorkspaceTarget,
    ) -> Result<Option<PathBuf>, Box<dyn Error>> {
        Ok(self.recent()?.into_iter().find(|path| {
            let check = || -> rusqlite::Result<bool> {
                let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                db.busy_timeout(Duration::from_millis(50))?;
                let identity: String =
                    db.query_row("SELECT id FROM artifact_workspace", [], |row| row.get(0))?;
                Ok(workspace.eq_ignore_ascii_case(&identity)
                    && target.is_available(&db, LOCAL_MEMBER_ID)?)
            };
            check().unwrap_or(false)
        }))
    }

    pub fn remember_switch(
        &self,
        previous: Option<&Path>,
        path: &Path,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(parent) = self
            .index
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let path = path
            .to_str()
            .ok_or("Workspace paths must be valid Unicode.")?;
        let mut db = Connection::open(&self.index)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS local_workspaces (
                 recent INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE
             );",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(prior) = previous.and_then(|prior| path_identity(prior).ok())
            && let Some(prior) = prior.to_str()
        {
            tx.execute(
                "INSERT OR IGNORE INTO local_workspaces(path) VALUES (?1)",
                [prior],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO local_workspaces(path) VALUES (?1)",
            [path],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn open(&self, path: &Path, create: bool) -> Result<(PathBuf, Workspace), Box<dyn Error>> {
        let target = path_identity(path)?;
        if path_identity(&self.index)
            .ok()
            .is_some_and(|index| same_path(&target, &index))
        {
            return Err("Choose a filename separate from the local workspace index.".into());
        }
        if create {
            let parent = target.parent().ok_or("Choose a named workspace file.")?;
            let temporary = tempfile::NamedTempFile::new_in(parent)?;
            drop(Workspace::open(temporary.path())?);
            temporary.persist_noclobber(&target).map_err(|failure| {
                let error = failure.error;
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(io::ErrorKind::AlreadyExists, "A file already exists there. Choose another filename or open it as a workspace.")
                } else {
                    error
                }
            })?;
        } else if !target.is_file() || !Workspace::is_workspace_file(&target)? {
            return Err("Choose an existing Raft workspace database.".into());
        }
        let db = Workspace::open(&target)?;
        Ok((target, db))
    }
}

/// Copies a saved workspace, including committed WAL data, into a new standalone database.
pub fn export_workspace(source: &Path, destination: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let destination = path_identity(destination)?;
    check_new_workspace_destination(&destination)?;
    let directory = destination.parent().ok_or("Choose a named export file.")?;
    let source_path = source.canonicalize()?;
    if SQLITE_SIDECARS
        .iter()
        .any(|suffix| same_path(&sqlite_path(&source_path, suffix), &destination))
    {
        return Err("Choose a filename separate from the active workspace's SQLite files.".into());
    }
    let source = Connection::open_with_flags(source_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let timeout = Duration::from_secs(2);
    source.busy_timeout(timeout)?;
    let snapshot = source.unchecked_transaction()?;
    if !Workspace::is_workspace_connection(&snapshot)? {
        return Err("Choose an existing Raft workspace database.".into());
    }
    // Pin a read transaction so concurrent WAL commits cannot change the snapshot.
    snapshot.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
        row.get::<_, i64>(0)
    })?;
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    let mut copy = Connection::open(temporary.path())?;
    copy.busy_timeout(timeout)?;
    {
        let backup = Backup::new(&snapshot, &mut copy)?;
        let started = Instant::now();
        loop {
            match backup.step(-1)? {
                StepResult::Done => break,
                StepResult::More => continue,
                StepResult::Busy | StepResult::Locked if started.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => return Err("The workspace is busy. Try exporting it again.".into()),
            }
        }
    }
    snapshot.commit()?;
    let journal: String = copy.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    if !journal.eq_ignore_ascii_case("delete") {
        return Err("Could not finalize a standalone SQLite export.".into());
    }
    copy.close().map_err(|(_, error)| error)?;
    temporary.as_file().sync_all()?;
    check_new_workspace_destination(&destination)?;
    temporary
        .persist_noclobber(&destination)
        .map_err(|error| error.error)?;
    Ok(destination)
}

pub(crate) fn check_new_workspace_destination(path: &Path) -> io::Result<()> {
    for suffix in std::iter::once("").chain(SQLITE_SIDECARS) {
        match fs::symlink_metadata(sqlite_path(path, suffix)) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "A file already exists at this workspace destination. Choose another filename.",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn sqlite_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

pub(crate) fn path_identity(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::other("Choose a named workspace file."))?;
            Ok(parent.canonicalize()?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn same_path(first: &Path, second: &Path) -> bool {
    first == second || (cfg!(windows) && first.as_os_str().eq_ignore_ascii_case(second.as_os_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::PendingAttachment;

    #[test]
    fn export_captures_committed_wal_content_in_a_standalone_file() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&source).unwrap();
        let writer = Connection::open(&source).unwrap();
        let mode: String = writer
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        let owner = db.local_member().unwrap().id;
        let channel = db
            .create_channel_with_visibility(owner, "Private", "Committed", true)
            .unwrap();
        let message = db
            .send_with_attachments(
                channel,
                None,
                "Saved in the WAL",
                &[PendingAttachment {
                    name: "note.txt".into(),
                    bytes: b"Contents".to_vec(),
                }],
                false,
            )
            .unwrap();
        db.save_draft(channel, None, "Saved draft").unwrap();

        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "UPDATE channels SET description = 'Uncommitted' WHERE id = ?1",
                [channel],
            )
            .unwrap();
        assert!(source.with_file_name("workspace.sqlite3-wal").is_file());
        let target = directory.path().join("copy.sqlite3");
        export_workspace(&source, &target).unwrap();
        writer.execute_batch("COMMIT").unwrap();

        assert!(!target.with_file_name("copy.sqlite3-wal").exists());
        let elsewhere = tempfile::tempdir().unwrap();
        let moved = elsewhere.path().join("moved.sqlite3");
        fs::copy(&target, &moved).unwrap();
        let registry = LocalWorkspaces::new(elsewhere.path().join("registry.sqlite3"));
        let (_, reopened) = registry.open(&moved, false).unwrap();
        let channels = reopened.channels().unwrap();
        let private = channels.iter().find(|place| place.id == channel).unwrap();
        assert!(private.private);
        assert_eq!(private.description, "Committed");
        let post = reopened
            .message_at(channel, None, message)
            .unwrap()
            .unwrap();
        assert_eq!(post.body, "Saved in the WAL");
        assert_eq!(
            reopened.attachment_bytes(post.attachments[0].id).unwrap(),
            b"Contents"
        );
        assert_eq!(reopened.drafts().unwrap()[0].body, "Saved draft");
    }

    #[test]
    fn export_preserves_existing_files_and_rejects_unrelated_databases() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("workspace.sqlite3");
        let _db = Workspace::open(&source).unwrap();
        let existing = directory.path().join("existing.sqlite3");
        fs::write(&existing, b"keep this file").unwrap();
        assert!(export_workspace(&source, &source).is_err());
        assert!(export_workspace(&source, &sqlite_path(&source, "-wal")).is_err());
        assert!(export_workspace(&source, &existing).is_err());
        assert_eq!(fs::read(&existing).unwrap(), b"keep this file");

        let target = directory.path().join("copy.sqlite3");
        let sidecar = directory.path().join("copy.sqlite3-wal");
        fs::write(&sidecar, b"old WAL").unwrap();
        assert!(export_workspace(&source, &target).is_err());
        assert_eq!(fs::read(&sidecar).unwrap(), b"old WAL");
        assert!(!target.exists());

        let foreign = directory.path().join("foreign.sqlite3");
        Connection::open(&foreign)
            .unwrap()
            .execute_batch("CREATE TABLE unrelated (value TEXT);")
            .unwrap();
        let unused = directory.path().join("unused.sqlite3");
        assert!(export_workspace(&foreign, &unused).is_err());
        assert!(!unused.exists());
    }
}
