use std::collections::HashMap;

use rusqlite::{OptionalExtension, Result, Transaction, TransactionBehavior, params};

use super::{
    MentionTarget, Workspace,
    artifacts::{check_artifact_destination, invalid, published},
};
use crate::artifacts::{ArtifactFileData, ArtifactPublication, ArtifactTarget, valid_path};

pub(super) const ATTACHMENT_SOURCE_SCHEMA: &str = "
    CREATE TABLE artifact_attachment_sources (
        attachment_id INTEGER PRIMARY KEY REFERENCES attachments(id) ON DELETE CASCADE,
        artifact_id INTEGER NOT NULL UNIQUE REFERENCES artifacts(id) ON DELETE CASCADE
    );
    PRAGMA user_version = 55;";

impl Workspace {
    pub fn save_attachment_as_artifact(&self, member: i64, attachment: i64) -> Result<(i64, bool)> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let (channel, name, size, saved) = tx.query_row(
            "SELECT coalesce(m.channel_id, t.channel_id), a.name, length(a.bytes), s.artifact_id
             FROM attachments a
             LEFT JOIN artifact_attachment_sources s ON s.attachment_id = a.id
             LEFT JOIN messages m ON m.id = a.message_id AND m.deleted_at IS NULL
             LEFT JOIN task_comments c ON c.id = a.task_comment_id
             LEFT JOIN tasks t ON t.id = c.task_id
             WHERE a.id = ?1 AND (m.id IS NOT NULL OR t.id IS NOT NULL)
               AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = coalesce(m.channel_id, t.channel_id) AND member_id = ?2)",
            params![attachment, member],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )?;
        if let Some(id) = saved {
            self.artifact(member, id)?;
            tx.commit()?;
            return Ok((id, false));
        }
        check_artifact_destination(self, member, channel)?;
        let path = attachment_path(&name);
        let (title, is_text) = attachment_title(&path);
        let limit = if is_text { 16 } else { 15 };
        if size > i64::from(limit) * 1024 * 1024 {
            return Err(invalid(&format!(
                "This attachment exceeds the {limit} MiB limit for saving it as an artifact."
            )));
        }
        let bytes = tx.query_row(
            "SELECT bytes FROM attachments WHERE id = ?1",
            [attachment],
            |row| row.get(0),
        )?;
        let files = [ArtifactFileData {
            path: path.clone(),
            bytes,
        }];
        let outcome = self.publish_artifact_in_transaction(
            tx,
            member,
            ArtifactPublication {
                target: ArtifactTarget::Create(channel),
                title: Some(title),
                description: None,
                entry: Some(&path),
                note: "",
                label: "",
                files: &files,
                delete: &[],
            },
            Some(attachment),
            false,
        )?;
        Ok((published(outcome)?.0, true))
    }

    pub fn attachment_artifacts(&self, member: i64) -> Result<HashMap<i64, i64>> {
        self.0
            .prepare(
                "SELECT s.attachment_id, s.artifact_id
             FROM artifact_attachment_sources s JOIN artifacts a ON a.id = s.artifact_id
             WHERE a.deleted_at IS NULL AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = a.channel_id AND member_id = ?1)",
            )?
            .query_map([member], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect()
    }

    pub fn artifact_attachment_source(
        &self,
        member: i64,
        id: i64,
    ) -> Result<Option<(i64, MentionTarget)>> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let source = tx
            .query_row(
                "SELECT coalesce(m.channel_id,t.channel_id), m.id, m.parent_id, t.id, c.id
             FROM artifact_attachment_sources s JOIN attachments a ON a.id = s.attachment_id
             LEFT JOIN messages m ON m.id = a.message_id AND m.deleted_at IS NULL
             LEFT JOIN task_comments c ON c.id = a.task_comment_id
             LEFT JOIN tasks t ON t.id = c.task_id
             WHERE s.artifact_id = ?1 AND (m.id IS NOT NULL OR t.id IS NOT NULL)
               AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = coalesce(m.channel_id, t.channel_id) AND member_id = ?2)",
                params![id, member],
                |row| {
                    let target = if let Some(id) = row.get(1)? {
                        MentionTarget::Message {
                            id,
                            parent: row.get(2)?,
                        }
                    } else {
                        MentionTarget::TaskComment {
                            task: row.get(3)?,
                            id: row.get(4)?,
                        }
                    };
                    Ok((row.get(0)?, target))
                },
            )
            .optional()?;
        tx.commit()?;
        Ok(source)
    }
}

fn attachment_path(name: &str) -> String {
    let normalized: String = name.trim()
        .chars()
        .map(|ch| {
            if ch.is_control() || "/\\:*?\"<>|%#\u{061c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}".contains(ch) { '_' } else { ch }
        })
        .take(240)
        .collect();
    let name = normalized.trim_end_matches([' ', '.']);
    if name.is_empty() {
        "file".into()
    } else if !valid_path(name) {
        format!("_{name}")
    } else {
        name.into()
    }
}

fn attachment_title(path: &str) -> (&str, bool) {
    let Some((stem, extension)) = path.rsplit_once('.') else {
        return (path, false);
    };
    let extension = extension.to_ascii_lowercase();
    let text = matches!(
        extension.as_str(),
        "html"
            | "htm"
            | "md"
            | "markdown"
            | "txt"
            | "csv"
            | "tsv"
            | "css"
            | "js"
            | "mjs"
            | "json"
            | "xml"
            | "yaml"
            | "yml"
            | "svg"
    );
    let known = text
        || matches!(
            extension.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "avif"
                | "ico"
                | "pdf"
                | "mp4"
                | "webm"
                | "mov"
                | "mp3"
                | "wav"
                | "woff"
                | "woff2"
                | "wasm"
                | "zip"
        );
    if !stem.trim().is_empty() && known {
        (stem.trim(), text)
    } else {
        (path, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::LOCAL_MEMBER_ID;
    use crate::workspace::PendingAttachment;

    #[test]
    fn saving_is_atomic_private_and_keeps_artifact_bytes_after_source_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let other = Workspace::open(&path).unwrap();
        let agent = db.register_agent("writer", "Writer").unwrap();
        let stranger = db.register_agent("stranger", "Stranger").unwrap();
        let channel = db.open_direct_conversation(agent).unwrap();
        let file = PendingAttachment {
            name: "Q3 notes.md".into(),
            bytes: b"Published notes".to_vec(),
        };
        let attachment = db
            .stage_attachment(channel, LOCAL_MEMBER_ID, &file)
            .unwrap();
        assert!(
            db.save_attachment_as_artifact(LOCAL_MEMBER_ID, attachment)
                .is_err()
        );
        let root = db
            .post_message(channel, None, "Release discussion")
            .unwrap();
        let message = db
            .post_message_with_uploads(channel, Some(root), "Notes", LOCAL_MEMBER_ID, &[attachment])
            .unwrap();
        assert!(
            db.save_attachment_as_artifact(stranger, attachment)
                .is_err()
        );
        let barrier = std::sync::Barrier::new(2);
        let save = |db: &Workspace| {
            barrier.wait();
            db.save_attachment_as_artifact(agent, attachment).unwrap()
        };
        let (a, b) = std::thread::scope(|scope| {
            let other = scope.spawn(move || save(&other));
            (save(&db), other.join().unwrap())
        });
        assert_eq!(a.0, b.0);
        assert_ne!(a.1, b.1);
        let id = a.0;
        let artifact = db.artifact(agent, id).unwrap();
        assert_eq!(artifact.channel, channel);
        assert_eq!(artifact.title, "Q3 notes");
        assert!(db.follows_artifact(agent, id).unwrap());
        assert!(db.attachment_artifacts(stranger).unwrap().is_empty());
        assert!(matches!(db.artifact_attachment_source(agent, id).unwrap(),
            Some((home, MentionTarget::Message { id, parent: Some(thread) })) if home == channel && id == message && thread == root));
        db.delete_message(channel, message).unwrap();
        assert!(db.artifact_attachment_source(agent, id).unwrap().is_none());
        assert_eq!(
            db.artifact_file(agent, id, 1, &file.name).unwrap(),
            file.bytes
        );
        assert!(db.save_attachment_as_artifact(agent, attachment).is_err());
    }

    #[test]
    fn saved_filenames_are_portable_and_known_extensions_supply_titles() {
        for (name, expected) in [
            ("../readme.md", ".._readme.md"),
            ("CON.txt", "_CON.txt"),
            (".git", "_.git"),
            ("...", "file"),
        ] {
            let path = attachment_path(name);
            assert_eq!(path, expected);
            assert!(valid_path(&path));
        }
        assert_eq!(attachment_title("Q3 report.PDF"), ("Q3 report", false));
        assert_eq!(
            attachment_title("archive.tar.gz"),
            ("archive.tar.gz", false)
        );
        assert_eq!(attachment_title("Notes.md"), ("Notes", true));
    }
}
