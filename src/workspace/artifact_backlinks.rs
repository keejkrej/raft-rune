use rusqlite::{Connection, Result, functions::FunctionFlags, params, types::ValueRef};

use super::{
    Workspace,
    artifacts::{invalid, read_artifact},
    message_excerpt,
};
use crate::artifacts::{ArtifactBacklinkMessage, ArtifactBacklinks, ArtifactReference};

pub(super) const BACKLINK_SCHEMA: &str = "
    CREATE TABLE message_artifact_links (
        message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
        target_id INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        PRIMARY KEY (message_id, target_id, revision)
    ) WITHOUT ROWID;
    CREATE INDEX message_artifact_links_by_target ON message_artifact_links(target_id, revision, message_id);
    CREATE TRIGGER record_message_artifact_links AFTER INSERT ON messages
        WHEN NEW.deleted_at IS NULL AND (instr(NEW.body, 'artifact:') > 0 OR instr(NEW.body, 'raft-local:artifact/') > 0)
    BEGIN
        INSERT INTO message_artifact_links(message_id, target_id, revision)
        SELECT NEW.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
             FROM json_each(raft_artifact_links(NEW.body));
    END;
    CREATE TRIGGER refresh_message_artifact_links AFTER UPDATE OF body, deleted_at ON messages
        WHEN NEW.body IS NOT OLD.body OR NEW.deleted_at IS NOT OLD.deleted_at
    BEGIN
        DELETE FROM message_artifact_links WHERE message_id = NEW.id;
        INSERT INTO message_artifact_links(message_id, target_id, revision)
        SELECT NEW.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
             FROM json_each(raft_artifact_links(NEW.body)) WHERE NEW.deleted_at IS NULL;
    END;
    INSERT INTO message_artifact_links(message_id, target_id, revision)
        SELECT m.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM messages m, json_each(raft_artifact_links(m.body))
        WHERE m.deleted_at IS NULL AND (instr(m.body, 'artifact:') > 0 OR instr(m.body, 'raft-local:artifact/') > 0);
    CREATE TABLE artifact_blob_links (
        blob_id INTEGER NOT NULL REFERENCES artifact_blobs(id) ON DELETE CASCADE,
        target_id INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        PRIMARY KEY (blob_id, target_id, revision)
    ) WITHOUT ROWID;
    CREATE INDEX artifact_blob_links_by_target ON artifact_blob_links(target_id, revision, blob_id);
    CREATE INDEX artifact_files_by_blob ON artifact_files(blob_id, artifact_id, version);
    CREATE TRIGGER record_artifact_blob_links AFTER INSERT ON artifact_blobs BEGIN
        INSERT INTO artifact_blob_links(blob_id, target_id, revision)
        SELECT NEW.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
             FROM json_each(raft_artifact_links(substr(NEW.content, 1, 2097152)));
    END;
    INSERT INTO artifact_blob_links(blob_id, target_id, revision)
        SELECT b.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM artifact_blobs b, json_each(raft_artifact_links(substr(b.content, 1, 2097152)));
    PRAGMA user_version = 53;";

pub(super) const WORKSPACE_LINK_SCHEMA: &str = "
    DROP TRIGGER record_message_artifact_links;
    DROP TRIGGER refresh_message_artifact_links;
    DROP TRIGGER record_artifact_blob_links;
    CREATE TRIGGER record_message_artifact_links AFTER INSERT ON messages
        WHEN NEW.deleted_at IS NULL AND (
            instr(NEW.body, 'artifact:') > 0 OR instr(NEW.body, 'raft-local:artifact/') > 0
            OR instr(NEW.body, 'raft-local:workspace/') > 0)
    BEGIN
        INSERT INTO message_artifact_links(message_id, target_id, revision)
        SELECT NEW.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM json_each(raft_artifact_links(NEW.body, (SELECT id FROM artifact_workspace)));
    END;
    CREATE TRIGGER refresh_message_artifact_links AFTER UPDATE OF body, deleted_at ON messages
        WHEN NEW.body IS NOT OLD.body OR NEW.deleted_at IS NOT OLD.deleted_at
    BEGIN
        DELETE FROM message_artifact_links WHERE message_id = NEW.id;
        INSERT INTO message_artifact_links(message_id, target_id, revision)
        SELECT NEW.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM json_each(raft_artifact_links(NEW.body, (SELECT id FROM artifact_workspace)))
        WHERE NEW.deleted_at IS NULL;
    END;
    CREATE TRIGGER record_artifact_blob_links AFTER INSERT ON artifact_blobs BEGIN
        INSERT INTO artifact_blob_links(blob_id, target_id, revision)
        SELECT NEW.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM json_each(raft_artifact_links(substr(NEW.content, 1, 2097152), (SELECT id FROM artifact_workspace)));
    END;
    INSERT OR IGNORE INTO message_artifact_links(message_id, target_id, revision)
        SELECT m.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM messages m, json_each(raft_artifact_links(m.body, (SELECT id FROM artifact_workspace)))
        WHERE m.deleted_at IS NULL AND instr(m.body, 'raft-local:workspace/') > 0;
    INSERT OR IGNORE INTO artifact_blob_links(blob_id, target_id, revision)
        SELECT b.id, json_extract(value, '$[0]'), json_extract(value, '$[1]')
        FROM artifact_blobs b, json_each(raft_artifact_links(substr(b.content, 1, 2097152), (SELECT id FROM artifact_workspace)))
        WHERE instr(substr(b.content, 1, 2097152), CAST('raft-local:workspace/' AS BLOB)) > 0;";

pub(super) fn register_functions(db: &Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    for arity in [1, 2] {
        db.create_scalar_function("raft_artifact_links", arity, flags, |args| {
            let input = match args.get_raw(0) {
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes,
                _ => return Ok("[]".to_owned()),
            };
            let source = match std::str::from_utf8(input) {
                Ok(source) => source,
                Err(error) if error.error_len().is_none() => {
                    std::str::from_utf8(&input[..error.valid_up_to()]).unwrap_or_default()
                }
                Err(_) => return Ok("[]".to_owned()),
            };
            let workspace: Option<String> = if args.len() == 2 { args.get(1)? } else { None };
            let mut links = crate::references::artifact_references(source, workspace.as_deref())
                .into_iter()
                .collect::<Vec<_>>();
            links.sort_unstable();
            serde_json::to_string(&links)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))
        })?;
    }
    Ok(())
}

impl Workspace {
    pub fn artifact_backlinks(
        &self,
        member: i64,
        reference: ArtifactReference,
        limit: usize,
    ) -> Result<ArtifactBacklinks> {
        if !(1..=1000).contains(&limit) {
            return Err(invalid("Use an artifact backlinks limit from 1 to 1000."));
        }
        let tx = self.0.unchecked_transaction()?;
        let target = self.artifact(member, reference.id)?;
        if reference
            .revision
            .is_some_and(|revision| !(1..=target.latest).contains(&revision))
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let limit_plus_one = (limit + 1) as i64;
        let mut documents = tx
            .prepare(
                "SELECT DISTINCT a.id, a.channel_id, a.title, a.description, a.latest, a.settled_revision, settler.display_name, a.workspace_wide
             FROM artifact_blob_links l JOIN artifact_files f ON f.blob_id = l.blob_id
             JOIN artifacts a ON a.id = f.artifact_id AND a.latest = f.version
             JOIN artifact_versions v ON v.artifact_id = a.id AND v.number = a.latest
             LEFT JOIN members settler ON settler.id = a.settled_by
             WHERE l.target_id = ?1 AND (?2 IS NULL OR l.revision = ?2) AND a.id <> ?1
                 AND (lower(f.path) LIKE '%.md' OR lower(f.path) LIKE '%.markdown')
                 AND a.deleted_at IS NULL AND (a.workspace_wide OR EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = a.channel_id AND member_id = ?3))
             ORDER BY v.created_at DESC, a.id DESC LIMIT ?4",
            )?
            .query_map(
                params![
                    reference.id,
                    reference.revision,
                    member,
                    limit_plus_one
                ],
                read_artifact,
            )?
            .collect::<Result<Vec<_>>>()?;
        let mut messages = tx.prepare(
            "SELECT DISTINCT m.id, m.channel_id, m.parent_id, author.display_name, m.body, m.created_at
             FROM message_artifact_links l JOIN messages m ON m.id = l.message_id
             JOIN members author ON author.id = m.author_id
             WHERE l.target_id = ?1 AND (?2 IS NULL OR l.revision = ?2) AND m.deleted_at IS NULL
                AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = m.channel_id AND member_id = ?3)
             ORDER BY m.created_at DESC, m.id DESC LIMIT ?4",
        )?.query_map(params![reference.id, reference.revision, member, limit_plus_one], |row| {
            Ok(ArtifactBacklinkMessage {
                id: row.get(0)?, channel: row.get(1)?, parent: row.get(2)?, author: row.get(3)?,
                excerpt: message_excerpt(&row.get::<_, String>(4)?, 120),
            })
        })?.collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        let more_documents = documents.len() > limit;
        let more_messages = messages.len() > limit;
        documents.truncate(limit);
        messages.truncate(limit);
        Ok(ArtifactBacklinks {
            documents,
            messages,
            more_documents,
            more_messages,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{ArtifactFileData, ArtifactPublication, ArtifactTarget};
    use crate::references::workspace_artifact_link;
    use crate::workspace::LOCAL_MEMBER_ID;

    #[test]
    fn backlink_index_backfills_and_tracks_live_sources_with_reader_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        let outsider = db.register_agent("outsider", "Outsider").unwrap();
        let general = db.channels().unwrap()[0].id;
        let direct = db.open_direct_conversation(reviewer).unwrap();
        let publish = |target, body: &str| {
            db.publish_artifact(
                LOCAL_MEMBER_ID,
                ArtifactPublication {
                    target,
                    title: Some("Report"),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &[ArtifactFileData {
                        path: "report.md".into(),
                        bytes: body.as_bytes().to_vec(),
                    }],
                    delete: &[],
                },
            )
            .unwrap()
            .0
        };
        let target = publish(ArtifactTarget::Create(general), "Target");
        let reference = ArtifactReference {
            id: target,
            revision: None,
        };
        let pinned = ArtifactReference {
            revision: Some(1),
            ..reference
        };
        let scoped = workspace_artifact_link(&db.artifact_workspace_id().unwrap(), pinned);
        let parent = db.post_message(general, None, "Discussion").unwrap();
        let body = format!("See [the source]({scoped}) and {reference}.");
        let reply = db.post_message(general, Some(parent), &body).unwrap();
        let private = db
            .post_message(direct, None, &reference.to_string())
            .unwrap();
        db.post_message(
            general,
            None,
            &format!("`{pinned}` and https://example.org/{reference}"),
        )
        .unwrap();
        let document = publish(ArtifactTarget::Create(general), &format!("See <{scoped}>"));
        let secret = publish(ArtifactTarget::Create(direct), &format!("See {reference}"));
        super::super::tests::restore_legacy_reaction_schema(&db);
        db.0.execute_batch(super::super::artifact_discussions::REMOVE_COMMENT_MUTATIONS)
            .unwrap();
        db.0.execute_batch(
            "ALTER TABLE artifacts DROP COLUMN workspace_wide;
             ALTER TABLE artifacts DROP COLUMN deleted_at;
             DROP TABLE artifact_comment_lines;
             DROP TABLE artifact_attachment_sources;
             DROP TABLE channel_artifact_announcements;
             DROP TABLE artifact_settled_holds;
             ALTER TABLE artifacts DROP COLUMN settled_revision;
             ALTER TABLE artifacts DROP COLUMN settled_by;
             DROP TRIGGER record_message_artifact_links;
             DROP TRIGGER refresh_message_artifact_links;
             DROP TRIGGER record_artifact_blob_links;
             DROP TABLE message_artifact_links;
             DROP TABLE artifact_blob_links;
             DROP INDEX artifact_files_by_blob;
             PRAGMA user_version = 52;",
        )
        .unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let public = db.artifact_backlinks(outsider, reference, 50).unwrap();
        assert_eq!(
            public
                .documents
                .iter()
                .map(|doc| doc.id)
                .collect::<Vec<_>>(),
            [document]
        );
        assert_eq!(public.messages.len(), 1);
        assert_eq!(
            (public.messages[0].id, public.messages[0].parent),
            (reply, Some(parent))
        );
        assert!(public.messages[0].excerpt.contains("the source"));
        let visible = db.artifact_backlinks(reviewer, reference, 1).unwrap();
        assert!(visible.more_documents && visible.more_messages);
        assert_eq!(visible.documents[0].id, secret);
        assert_eq!(visible.messages[0].id, private);
        let old = db.artifact_backlinks(reviewer, pinned, 50).unwrap();
        assert_eq!(old.documents[0].id, document);
        assert_eq!(old.messages[0].id, reply);

        db.edit_message(general, reply, &body, "Changed discussion")
            .unwrap();
        db.delete_message(direct, private).unwrap();
        let files = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"Removed the link".to_vec(),
        }];
        db.publish_artifact(
            LOCAL_MEMBER_ID,
            ArtifactPublication {
                target: ArtifactTarget::Revise {
                    id: document,
                    base: 1,
                },
                title: None,
                description: None,
                entry: None,
                note: "",
                label: "",
                files: &files,
                delete: &[],
            },
        )
        .unwrap();
        let left = db.artifact_backlinks(reviewer, reference, 50).unwrap();
        assert!(left.messages.is_empty());
        assert_eq!(
            left.documents.iter().map(|doc| doc.id).collect::<Vec<_>>(),
            [secret]
        );
    }
}
