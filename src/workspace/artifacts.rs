use std::collections::HashSet;

use rusqlite::{OptionalExtension, Result, Transaction, TransactionBehavior, params};

#[cfg(test)]
use super::LOCAL_MEMBER_ID;
use super::Workspace;
use crate::artifacts::{
    Artifact, ArtifactFile, ArtifactFileData, ArtifactPublication, ArtifactPublishOutcome,
    ArtifactSettlement, ArtifactTarget, ArtifactVersion, MAX_FILE_BYTES, MAX_FILES,
    MAX_UPLOAD_BYTES, PublishedArtifact, valid_path,
};

pub(super) const ARTIFACT_SCHEMA: &str = "
    CREATE TABLE artifact_workspace (
        id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16))))
    ) WITHOUT ROWID;
    INSERT INTO artifact_workspace(id) VALUES (lower(hex(randomblob(16))));
    CREATE TABLE artifacts (
        id INTEGER PRIMARY KEY,
        channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
        title TEXT NOT NULL,
        description TEXT NOT NULL,
        latest INTEGER NOT NULL DEFAULT 1
    );
    CREATE INDEX artifacts_by_channel ON artifacts(channel_id);
    CREATE TABLE artifact_versions (
        artifact_id INTEGER NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
        number INTEGER NOT NULL,
        author_id INTEGER NOT NULL REFERENCES members(id),
        entry TEXT NOT NULL,
        note TEXT NOT NULL,
        label TEXT NOT NULL,
        created_at INTEGER NOT NULL DEFAULT (unixepoch()),
        PRIMARY KEY (artifact_id, number)
    ) WITHOUT ROWID;
    CREATE TABLE artifact_blobs (
        id INTEGER PRIMARY KEY,
        artifact_id INTEGER NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
        content BLOB NOT NULL
    );
    CREATE INDEX artifact_blobs_by_artifact ON artifact_blobs(artifact_id);
    CREATE TABLE artifact_files (
        artifact_id INTEGER NOT NULL,
        version INTEGER NOT NULL,
        path TEXT NOT NULL,
        blob_id INTEGER NOT NULL REFERENCES artifact_blobs(id),
        FOREIGN KEY (artifact_id, version) REFERENCES artifact_versions(artifact_id, number) ON DELETE CASCADE,
        PRIMARY KEY (artifact_id, version, path)
    ) WITHOUT ROWID;
    PRAGMA user_version = 49;";

const ARTIFACT_SELECT: &str = "SELECT a.id, a.channel_id, a.title, a.description, a.latest, a.settled_revision, settler.display_name, a.workspace_wide
    FROM artifacts a
    LEFT JOIN members settler ON settler.id = a.settled_by
    WHERE a.deleted_at IS NULL AND (a.workspace_wide OR EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = a.channel_id AND member_id = ?1))";

pub(super) fn read_artifact(row: &rusqlite::Row<'_>) -> Result<Artifact> {
    let settlement = match row.get(5)? {
        Some(revision) => Some(ArtifactSettlement {
            revision,
            author: row.get(6)?,
        }),
        None => None,
    };
    Ok(Artifact {
        id: row.get(0)?,
        channel: row.get(1)?,
        title: row.get(2)?,
        description: row.get(3)?,
        latest: row.get(4)?,
        settlement,
        workspace_wide: row.get(7)?,
    })
}

impl Workspace {
    pub fn artifact_workspace_id(&self) -> Result<String> {
        self.0
            .query_row("SELECT id FROM artifact_workspace", [], |row| row.get(0))
    }

    pub fn artifacts(&self, member: i64, channel: Option<i64>) -> Result<Vec<Artifact>> {
        self.0
            .prepare(&format!("{ARTIFACT_SELECT} AND (?2 IS NULL OR (a.channel_id = ?2 AND NOT a.workspace_wide)) ORDER BY a.title COLLATE NOCASE, a.id"))?
            .query_map(params![member, channel], read_artifact)?
            .collect()
    }

    pub fn artifact(&self, member: i64, id: i64) -> Result<Artifact> {
        self.0.query_row(
            &format!("{ARTIFACT_SELECT} AND a.id = ?2"),
            params![member, id],
            read_artifact,
        )
    }

    pub fn artifact_versions(&self, member: i64, id: i64) -> Result<Vec<ArtifactVersion>> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let versions = tx
            .prepare(
                "SELECT v.number, v.entry, v.note, v.label, v.created_at, m.display_name
             FROM artifact_versions v JOIN members m ON m.id = v.author_id
             WHERE v.artifact_id = ?1 ORDER BY v.number DESC",
            )?
            .query_map([id], |row| {
                Ok(ArtifactVersion {
                    number: row.get(0)?,
                    entry: row.get(1)?,
                    note: row.get(2)?,
                    label: row.get(3)?,
                    created_at: row.get(4)?,
                    author: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(versions)
    }

    pub fn artifact_files(&self, member: i64, id: i64, version: i64) -> Result<Vec<ArtifactFile>> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let files = tx.prepare(
            "SELECT f.path, length(b.content) FROM artifact_files f JOIN artifact_blobs b ON b.id = f.blob_id
             WHERE f.artifact_id = ?1 AND f.version = ?2 ORDER BY f.path",
        )?.query_map(params![id, version], |row| {
            Ok(ArtifactFile { path: row.get(0)?, size: row.get(1)? })
        })?.collect::<Result<Vec<_>>>()?;
        if files.is_empty() {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()?;
        Ok(files)
    }

    pub fn artifact_file(&self, member: i64, id: i64, version: i64, path: &str) -> Result<Vec<u8>> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let data = tx.query_row(
            "SELECT b.content FROM artifact_files f JOIN artifact_blobs b ON b.id = f.blob_id
             WHERE f.artifact_id = ?1 AND f.version = ?2 AND f.path = ?3",
            params![id, version, path],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(data)
    }

    pub fn publish_artifact(
        &self,
        member: i64,
        publication: ArtifactPublication<'_>,
    ) -> Result<(i64, i64)> {
        self.publish_artifact_with_merge(member, publication)
            .and_then(published)
    }

    pub fn publish_artifact_with_merge(
        &self,
        member: i64,
        publication: ArtifactPublication<'_>,
    ) -> Result<ArtifactPublishOutcome> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.publish_artifact_in_transaction(tx, member, publication, None, false)
    }

    pub fn publish_announced_artifact(
        &self,
        member: i64,
        publication: ArtifactPublication<'_>,
    ) -> Result<(i64, i64)> {
        if !matches!(publication.target, ArtifactTarget::Create(_)) {
            return Err(invalid(
                "Publish a new channel artifact to set an announcement.",
            ));
        }
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.publish_artifact_in_transaction(tx, member, publication, None, true)
            .and_then(published)
    }

    pub(super) fn publish_artifact_in_transaction(
        &self,
        tx: Transaction<'_>,
        member: i64,
        mut publication: ArtifactPublication<'_>,
        attachment: Option<i64>,
        announce: bool,
    ) -> Result<ArtifactPublishOutcome> {
        publication.title = validate_metadata(publication.title, 300, "Artifact title")?;
        publication.description =
            validate_metadata(publication.description, 1000, "Artifact description")?;
        let note =
            validate_metadata(Some(publication.note), 500, "Version note")?.unwrap_or_default();
        let label =
            validate_metadata(Some(publication.label), 60, "Version label")?.unwrap_or_default();
        if publication.title == Some("") {
            return Err(invalid("Enter an artifact title."));
        }
        validate_changes(&publication)?;

        let mut files: Vec<_> = publication.files.iter().collect();
        let mut delete: Vec<_> = publication.delete.iter().collect();
        let mut merged = false;
        let (id, number, current_entry, description_changed, hold) = match publication.target {
            ArtifactTarget::Create(channel) => {
                check_artifact_destination(self, member, channel)?;
                let title = publication
                    .title
                    .ok_or_else(|| invalid("Enter a title for the new artifact."))?;
                let id = tx.query_row(
                    "INSERT INTO artifacts(channel_id, title, description) VALUES (?1, ?2, ?3) RETURNING id",
                    params![channel, title, publication.description.unwrap_or_default()],
                    |row| row.get(0),
                )?;
                (id, 1, None, false, false)
            }
            ArtifactTarget::Revise { id, base } => {
                let artifact = self.artifact(member, id)?;
                check_artifact_write(self, member, &artifact)?;
                super::channel_announcements::guard_announcement_publish(&tx, member, id)?;
                let number = artifact
                    .latest
                    .checked_add(1)
                    .ok_or_else(|| invalid("Artifact revision limit exceeded."))?;
                let current_entry = tx.query_row(
                    "SELECT entry FROM artifact_versions WHERE artifact_id = ?1 AND number = ?2",
                    params![id, artifact.latest],
                    |row| row.get::<_, String>(0),
                )?;
                merged = artifact.latest != base;
                if merged {
                    (files, delete) =
                        merge_with_current(&tx, &artifact, base, &current_entry, &mut publication)?;
                }
                let description_changed = publication
                    .description
                    .is_some_and(|description| description != artifact.description);
                let hold =
                    super::artifact_settlement::hold_settled_publish(&tx, &artifact, member)?;
                (id, number, Some(current_entry), description_changed, hold)
            }
        };
        if hold {
            tx.execute_batch("SAVEPOINT artifact_publication")?;
        }
        tx.execute(
            "INSERT INTO artifact_versions(artifact_id, number, author_id, entry, note, label)
             VALUES (?1, ?2, ?3, '', ?4, ?5)",
            params![id, number, member, note, label],
        )?;
        if number > 1 {
            tx.execute(
                "INSERT INTO artifact_files(artifact_id, version, path, blob_id)
                 SELECT artifact_id, ?2, path, blob_id FROM artifact_files WHERE artifact_id = ?1 AND version = ?3",
                params![id, number, number - 1],
            )?;
        }
        let mut touched = Vec::new();
        for path in delete {
            if tx.execute(
                "DELETE FROM artifact_files WHERE artifact_id = ?1 AND version = ?2 AND path = ?3",
                params![id, number, path],
            )? == 0
            {
                return Err(invalid(&format!("No artifact file named {path:?}.")));
            }
            touched.push(path.as_str());
        }
        for file in files {
            let unchanged: bool = tx.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM artifact_files f JOIN artifact_blobs b ON b.id = f.blob_id
                     WHERE f.artifact_id = ?1 AND f.version = ?2 AND f.path = ?3 AND b.content = ?4
                 )",
                params![id, number, file.path, file.bytes],
                |row| row.get(0),
            )?;
            if unchanged {
                continue;
            }
            touched.push(file.path.as_str());
            let blob = tx.query_row(
                "INSERT INTO artifact_blobs(artifact_id, content) VALUES (?1, ?2) RETURNING id",
                params![id, file.bytes],
                |row| row.get::<_, i64>(0),
            )?;
            tx.execute(
                "INSERT INTO artifact_files(artifact_id, version, path, blob_id)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(artifact_id, version, path) DO UPDATE SET blob_id = excluded.blob_id",
                params![id, number, file.path, blob],
            )?;
        }

        let paths = tx.prepare("SELECT path FROM artifact_files WHERE artifact_id = ?1 AND version = ?2 ORDER BY path")?
            .query_map(params![id, number], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>>>()?;
        validate_path_set(&paths)?;
        let entry = choose_entry(&paths, publication.entry.or(current_entry.as_deref()))?;
        let unchanged = touched.is_empty()
            && !description_changed
            && current_entry.as_deref() == Some(entry)
            && note.is_empty()
            && label.is_empty();
        if number > 1 && !unchanged {
            let feedback =
                super::artifact_feedback_reads::unread_feedback(&tx, member, id, Some(&touched))?;
            if !feedback.comments.is_empty() {
                tx.rollback()?;
                return Ok(ArtifactPublishOutcome::FeedbackHeld(feedback));
            }
        }
        if hold {
            if !unchanged {
                tx.execute_batch("ROLLBACK TO artifact_publication; RELEASE artifact_publication")?;
                super::artifact_settlement::record_settlement_seen(&tx, id, member)?;
                tx.commit()?;
                return Err(invalid(&format!(
                    "Artifact is settled at v{}. Publish again to take it back to Working.",
                    number - 1
                )));
            }
            tx.execute_batch("RELEASE artifact_publication")?;
        }
        let number = if unchanged {
            tx.execute(
                "DELETE FROM artifact_versions WHERE artifact_id = ?1 AND number = ?2",
                params![id, number],
            )?;
            number - 1
        } else {
            tx.execute(
                "UPDATE artifact_versions SET entry = ?3 WHERE artifact_id = ?1 AND number = ?2",
                params![id, number, entry],
            )?;
            number
        };
        tx.execute(
            "UPDATE artifacts SET latest = ?2, title = coalesce(?3, title), description = coalesce(?4, description) WHERE id = ?1",
            params![id, number, publication.title, publication.description],
        )?;
        tx.execute(
            "INSERT INTO artifact_revision_metadata(artifact_id, version, title, description)
             SELECT id, latest, title, description FROM artifacts WHERE id = ?1
             ON CONFLICT(artifact_id, version) DO UPDATE SET title = excluded.title, description = excluded.description",
            [id],
        )?;
        if let ArtifactTarget::Create(channel) = publication.target {
            super::artifact_activity::follow(&tx, member, id)?;
            if announce {
                super::channel_announcements::set_announcement(&tx, member, channel, Some(id))?;
            }
        } else if !unchanged {
            super::channel_announcements::notify_announcement_revision(&tx, member, id, number)?;
        }
        if let Some(attachment) = attachment {
            tx.execute(
                "INSERT INTO artifact_attachment_sources(attachment_id, artifact_id) VALUES (?1, ?2)",
                params![attachment, id],
            )?;
        }
        tx.commit()?;
        Ok(ArtifactPublishOutcome::Published(PublishedArtifact {
            id,
            version: number,
            merged,
        }))
    }
}

pub(super) fn published(outcome: ArtifactPublishOutcome) -> Result<(i64, i64)> {
    match outcome {
        ArtifactPublishOutcome::Published(result) => Ok((result.id, result.version)),
        ArtifactPublishOutcome::FeedbackHeld(feedback) => Err(invalid(feedback.summary())),
    }
}

type MergeFiles<'a> = (Vec<&'a ArtifactFileData>, Vec<&'a String>);

fn merge_with_current<'a>(
    tx: &Transaction<'_>,
    artifact: &Artifact,
    base: i64,
    current_entry: &str,
    publication: &mut ArtifactPublication<'a>,
) -> Result<MergeFiles<'a>> {
    let (base_entry, base_title, base_description) = tx.query_row(
        "SELECT v.entry, m.title, m.description
         FROM artifact_versions v
         LEFT JOIN artifact_revision_metadata m ON m.artifact_id = v.artifact_id AND m.version = v.number
         WHERE v.artifact_id = ?1 AND v.number = ?2",
        params![artifact.id, base],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?)),
    ).optional()?.ok_or_else(|| invalid(&format!("Artifact revision v{base} was not found.")))?;
    let mut conflicts = Vec::new();
    let mut changes = tx.prepare(
        "SELECT before.content IS ?5, current.content IS ?5, before.content IS current.content, before.id IS NOT NULL
         FROM (SELECT 1)
         LEFT JOIN artifact_files b ON b.artifact_id = ?1 AND b.version = ?2 AND b.path = ?4
         LEFT JOIN artifact_blobs before ON before.id = b.blob_id
         LEFT JOIN artifact_files c ON c.artifact_id = ?1 AND c.version = ?3 AND c.path = ?4
         LEFT JOIN artifact_blobs current ON current.id = c.blob_id",
    )?;
    let mut compare = |path: &str, wanted: Option<&[u8]>| -> Result<bool> {
        let (was_wanted, is_wanted, is_unchanged, was_present): (bool, bool, bool, bool) = changes
            .query_row(
                params![artifact.id, base, artifact.latest, path, wanted],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        if wanted.is_none() && !was_present {
            return Err(invalid(&format!(
                "No artifact file named {path:?} in v{base}."
            )));
        }
        if was_wanted || is_wanted {
            return Ok(false);
        }
        if !is_unchanged {
            conflicts.push(format!("{path:?}"));
        }
        Ok(is_unchanged)
    };
    let mut files = Vec::new();
    let mut delete = Vec::new();
    for file in publication.files {
        if compare(&file.path, Some(&file.bytes))? {
            files.push(file);
        }
    }
    for path in publication.delete {
        if compare(path, None)? {
            delete.push(path);
        }
    }
    for (field, wanted, before, current) in [
        (
            "entry",
            &mut publication.entry,
            Some(base_entry.as_str()),
            current_entry,
        ),
        (
            "title",
            &mut publication.title,
            base_title.as_deref(),
            artifact.title.as_str(),
        ),
        (
            "description",
            &mut publication.description,
            base_description.as_deref(),
            artifact.description.as_str(),
        ),
    ] {
        if wanted.is_some() {
            if *wanted == before || *wanted == Some(current) {
                *wanted = None;
            } else if before != Some(current) {
                conflicts.push(field.into());
            }
        }
    }
    if publication.entry.is_none()
        && current_entry != base_entry
        && delete.iter().any(|path| path.as_str() == current_entry)
    {
        conflicts.push("entry".into());
    }
    conflicts.sort_unstable();
    conflicts.dedup();
    if !conflicts.is_empty() {
        return Err(invalid(&format!(
            "BASE_MOVED. Changes overlap with v{} at {}. Pull the current revision into another folder before retrying.",
            artifact.latest,
            conflicts.join(", "),
        )));
    }
    Ok((files, delete))
}

pub(super) fn invalid(message: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(message.into())
}

fn validate_metadata<'a>(
    value: Option<&'a str>,
    limit: usize,
    field: &str,
) -> Result<Option<&'a str>> {
    let value = value.map(str::trim);
    if value.is_some_and(|text| text.chars().count() > limit || text.chars().any(char::is_control))
    {
        return Err(invalid(&format!(
            "{field} must fit on one line of at most {limit} characters."
        )));
    }
    Ok(value)
}

fn validate_changes(publication: &ArtifactPublication<'_>) -> Result<()> {
    let mut paths = HashSet::new();
    let mut bytes = 0;
    if publication.files.len() > MAX_FILES {
        return Err(invalid("An artifact version can contain up to 500 files."));
    }
    for file in publication.files {
        if !valid_path(&file.path) || !paths.insert(file.path.as_str()) {
            return Err(invalid(&format!(
                "Invalid or duplicate artifact path {:?}.",
                file.path
            )));
        }
        bytes += file.bytes.len();
        if file.bytes.len() > MAX_FILE_BYTES || bytes > MAX_UPLOAD_BYTES {
            return Err(invalid(
                "An artifact publish can contain up to 64 MiB across files, and 16 MiB per file.",
            ));
        }
    }
    let mut deleted = HashSet::new();
    for path in publication.delete {
        if !valid_path(path) || !deleted.insert(path) {
            return Err(invalid(&format!(
                "Invalid or duplicate deleted path {path:?}."
            )));
        }
    }
    Ok(())
}

fn validate_path_set(paths: &[String]) -> Result<()> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(invalid("An artifact version must contain 1 to 500 files."));
    }
    let mut spellings = std::collections::HashMap::new();
    let mut files = HashSet::new();
    let mut folders = HashSet::new();
    for path in paths {
        for (prefix, file) in path
            .match_indices('/')
            .map(|(i, _)| (&path[..i], false))
            .chain([(path.as_str(), true)])
        {
            let folded = prefix.to_lowercase();
            if spellings
                .insert(folded.clone(), prefix)
                .is_some_and(|seen| seen != prefix)
                || (file && folders.contains(&folded))
                || (!file && files.contains(&folded))
            {
                return Err(invalid(&format!(
                    "Artifact path conflicts with another file or directory: {path:?}."
                )));
            }
            if file {
                files.insert(folded);
            } else {
                folders.insert(folded);
            }
        }
    }
    Ok(())
}

fn choose_entry<'a>(paths: &'a [String], explicit: Option<&str>) -> Result<&'a str> {
    if let Some(entry) = explicit {
        return paths.iter().find(|path| path.as_str() == entry).map(String::as_str)
            .ok_or_else(|| invalid("The entry file must exist in the published version. Pass a new entry if removing the old one."));
    }
    if let Some(entry) = paths.iter().find(|path| path.as_str() == "index.html") {
        return Ok(entry);
    }
    if let [only] = paths {
        return Ok(only);
    }
    for extensions in [&[".html", ".htm"][..], &[".md", ".markdown"]] {
        let mut files = paths.iter().filter(|path| {
            let path = path.to_ascii_lowercase();
            extensions.iter().any(|ext| path.ends_with(ext))
        });
        if let Some(entry) = files.next()
            && files.next().is_none()
        {
            return Ok(entry);
        }
    }
    Err(invalid("Choose an entry file for this artifact."))
}

pub(super) fn check_artifact_write(db: &Workspace, member: i64, artifact: &Artifact) -> Result<()> {
    if artifact.workspace_wide {
        Ok(())
    } else {
        check_artifact_destination(db, member, artifact.channel)
    }
}

pub(super) fn check_artifact_destination(db: &Workspace, member: i64, channel: i64) -> Result<()> {
    if !db.member_can_read_channel(member, channel)? {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    if !db.member_can_write_channel(member, channel)? {
        return Err(invalid("Join this channel before publishing an artifact."));
    }
    let archived: bool = db.0.query_row(
        "SELECT archived_at IS NOT NULL FROM channels WHERE id = ?1",
        [channel],
        |row| row.get(0),
    )?;
    if archived {
        return Err(invalid(
            "Unarchive this conversation before publishing an artifact.",
        ));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::ArtifactFileData;

    #[test]
    fn publishing_revisions_is_atomic_and_respects_direct_conversation_access() {
        let db = Workspace::open(":memory:").unwrap();
        let member = db.register_agent("reviewer", "Reviewer").unwrap();
        let outsider = db.register_agent("other", "Other").unwrap();
        let channel = db.open_direct_conversation(member).unwrap();
        let file = |path: &str, text: &[u8]| ArtifactFileData {
            path: path.into(),
            bytes: text.to_vec(),
        };
        let initial = [file("report.md", b"Draft"), file("data.csv", b"1,2")];
        let publication = ArtifactPublication {
            target: ArtifactTarget::Create(channel),
            title: Some("Release report"),
            description: None,
            entry: None,
            note: "",
            label: "",
            files: &initial,
            delete: &[],
        };
        let (id, v1) = db.publish_artifact(member, publication).unwrap();
        assert_eq!(v1, 1);
        assert!(db.artifacts(outsider, None).unwrap().is_empty());
        assert!(db.artifact_file(outsider, id, 1, "data.csv").is_err());
        let changes = [file("report.md", b"Approved")];
        let update = || ArtifactPublication {
            target: ArtifactTarget::Revise { id, base: 1 },
            title: None,
            description: None,
            entry: None,
            note: "Approved release",
            label: "Final",
            files: &changes,
            delete: &[],
        };
        assert!(db.publish_artifact(outsider, update()).is_err());
        assert_eq!(
            db.publish_artifact(LOCAL_MEMBER_ID, update()).unwrap(),
            (id, 2)
        );
        let overlaps = [file("report.md", b"Needs revision")];
        let error = db
            .publish_artifact(
                member,
                ArtifactPublication {
                    files: &overlaps,
                    ..update()
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("BASE_MOVED"));
        assert_eq!(
            db.artifact_file(member, id, 1, "report.md").unwrap(),
            b"Draft"
        );
        assert_eq!(
            db.artifact_file(member, id, 2, "report.md").unwrap(),
            b"Approved"
        );
        assert_eq!(db.artifact_file(member, id, 2, "data.csv").unwrap(), b"1,2");

        let conflicting = [file("data.csv/extra", b"Conflict")];
        assert!(
            db.publish_artifact(
                member,
                ArtifactPublication {
                    target: ArtifactTarget::Revise { id, base: 2 },
                    files: &conflicting,
                    ..update()
                }
            )
            .is_err()
        );
        assert_eq!(db.artifact(member, id).unwrap().latest, 2);
        assert_eq!(db.artifact_versions(member, id).unwrap().len(), 2);
    }
}
