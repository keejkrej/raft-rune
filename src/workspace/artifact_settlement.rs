use rusqlite::{Connection, Result, Transaction, TransactionBehavior, params};

use super::{
    Workspace,
    artifact_activity::follow,
    artifacts::{check_artifact_write, invalid},
};
use crate::artifacts::Artifact;

pub(super) const SETTLEMENT_SCHEMA: &str = "
    ALTER TABLE artifacts ADD COLUMN settled_by INTEGER REFERENCES members(id);
    ALTER TABLE artifacts ADD COLUMN settled_revision INTEGER;
    CREATE TABLE artifact_settled_holds (
        artifact_id INTEGER NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        PRIMARY KEY(artifact_id, member_id)
    ) WITHOUT ROWID;";

pub(super) const NOTICE_REBUILD_SCHEMA: &str = "
    DROP TRIGGER remove_deleted_artifact_wake;
    ALTER TABLE artifact_notices RENAME TO previous_artifact_notices;
    CREATE TABLE artifact_notices (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        artifact_id INTEGER NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
        revision INTEGER NOT NULL,
        author_id INTEGER NOT NULL REFERENCES members(id),
        comment_id INTEGER REFERENCES artifact_comments(id) ON DELETE CASCADE,
        review_id INTEGER REFERENCES artifact_reviews(id) ON DELETE CASCADE,
        kind TEXT NOT NULL CHECK (kind IN ('comment', 'review', 'resolved', 'settled', 'unsettled')),
        reason TEXT NOT NULL CHECK (reason IN ('mentioned', 'followed', 'reply')),
        read INTEGER NOT NULL DEFAULT 0 CHECK (read IN (0, 1)),
        CHECK (
            (kind IN ('settled', 'unsettled') AND comment_id IS NULL AND review_id IS NULL)
            OR (kind = 'review' AND comment_id IS NULL AND review_id IS NOT NULL)
            OR (kind IN ('comment', 'resolved') AND comment_id IS NOT NULL AND review_id IS NULL)
        )
    );
    INSERT INTO artifact_notices(id, member_id, artifact_id, revision, author_id, comment_id, review_id, kind, reason, read)
    SELECT id, member_id, artifact_id, revision, author_id, comment_id, review_id, kind, reason, read FROM previous_artifact_notices;
    INSERT INTO sqlite_sequence(name, seq)
    SELECT 'artifact_notices', seq FROM sqlite_sequence WHERE name = 'previous_artifact_notices'
        AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'artifact_notices');
    UPDATE sqlite_sequence SET seq = max(seq, coalesce((
        SELECT seq FROM sqlite_sequence WHERE name = 'previous_artifact_notices'
    ), 0)) WHERE name = 'artifact_notices';
    DROP TABLE previous_artifact_notices;
    CREATE INDEX unread_artifact_notices_by_member ON artifact_notices(member_id, id DESC) WHERE NOT read;
    CREATE INDEX artifact_notices_by_artifact ON artifact_notices(artifact_id);
    CREATE TRIGGER remove_deleted_artifact_wake AFTER DELETE ON artifact_notices BEGIN
        DELETE FROM agent_wakes WHERE artifact_notice_id = OLD.id;
    END;";

impl Workspace {
    pub fn set_artifact_settlement(
        &self,
        member: i64,
        id: i64,
        expected: Option<i64>,
        settled: bool,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let artifact = self.artifact(member, id)?;
        check_artifact_write(self, member, &artifact)?;
        if let Some(expected) = expected
            && expected != artifact.latest
        {
            return Err(invalid(&format!(
                "Artifact changed to v{}. Review the latest revision before changing its status.",
                artifact.latest
            )));
        }
        let was_settled = artifact.is_settled();
        if (settled && was_settled) || (!settled && artifact.settlement.is_none()) {
            return Ok(false);
        }
        tx.execute(
            "UPDATE artifacts SET settled_by = ?2, settled_revision = ?3 WHERE id = ?1",
            params![
                id,
                settled.then_some(member),
                settled.then_some(artifact.latest)
            ],
        )?;
        tx.execute(
            "DELETE FROM artifact_settled_holds WHERE artifact_id = ?1",
            [id],
        )?;
        if settled {
            follow(&tx, member, id)?;
            record_settlement_seen(&tx, id, member)?;
        }
        if was_settled || settled {
            notify_settlement(&tx, member, &artifact, settled)?;
        }
        tx.commit()?;
        Ok(true)
    }
}

fn notify_settlement(
    db: &Connection,
    member: i64,
    artifact: &Artifact,
    settled: bool,
) -> Result<()> {
    db.execute(
        "INSERT INTO artifact_notices(member_id, artifact_id, revision, author_id, kind, reason)
         SELECT m.id, ?1, ?2, ?3, ?4, 'followed'
         FROM members m
         WHERE m.kind = 'agent' AND m.id <> ?3
             AND (?6 OR EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?5 AND member_id = m.id))
             AND (EXISTS (SELECT 1 FROM artifact_follows f WHERE f.artifact_id = ?1 AND f.member_id = m.id)
                 OR EXISTS (SELECT 1 FROM artifact_versions v WHERE v.artifact_id = ?1 AND v.number = 1 AND v.author_id = m.id))",
        params![artifact.id, artifact.latest, member, if settled { "settled" } else { "unsettled" }, artifact.channel, artifact.workspace_wide],
    )?;
    Ok(())
}

pub(super) fn hold_settled_publish(
    db: &Connection,
    artifact: &Artifact,
    member: i64,
) -> Result<bool> {
    if !artifact.is_settled() {
        return Ok(false);
    }
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM artifact_settled_holds WHERE artifact_id = ?1 AND member_id = ?2)",
        params![artifact.id, member], |row| row.get(0),
    )
}

pub(super) fn record_settlement_seen(db: &Connection, id: i64, member: i64) -> Result<()> {
    db.execute("INSERT INTO artifact_settled_holds(artifact_id, member_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![id, member])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::LOCAL_MEMBER_ID;
    use crate::{
        agent_runtime::RuntimeConfig,
        artifacts::{ArtifactFeedback, ArtifactFileData, ArtifactPublication, ArtifactTarget},
    };

    #[test]
    fn upgrading_keeps_pending_artifact_wakes_and_notices() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let agent = db.register_agent("checker", "Checker").unwrap();
        let channel = db.open_direct_conversation(agent).unwrap();
        db.save_agent_runtime(
            agent,
            &RuntimeConfig {
                wake_on_artifact: true,
                ..Default::default()
            },
        )
        .unwrap();
        let (artifact, _) = db
            .publish_artifact(
                agent,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Review"),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &[ArtifactFileData {
                        path: "review.md".into(),
                        bytes: b"Review".to_vec(),
                    }],
                    delete: &[],
                },
            )
            .unwrap();
        db.post_artifact_comment(
            LOCAL_MEMBER_ID,
            artifact,
            None,
            ArtifactFeedback {
                body: "Please confirm the notes",
                path: None,
                reply_to: None,
                lines: None,
                images: &[],
            },
        )
        .unwrap();
        let notice = db.unread_artifact_notices(agent).unwrap()[0].id;
        let pending = db.pending_agent_wakes(Some(agent)).unwrap().pop().unwrap();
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
             PRAGMA user_version = 53;",
        )
        .unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        assert_eq!(db.unread_artifact_notices(agent).unwrap()[0].id, notice);
        let restored = db.pending_agent_wakes(Some(agent)).unwrap().pop().unwrap();
        assert_eq!(restored.id, pending.id);
        assert_eq!(restored.artifact_comment, pending.artifact_comment);
        assert!(
            db.set_artifact_settlement(LOCAL_MEMBER_ID, artifact, None, true)
                .unwrap()
        );
        let notices = db.unread_artifact_notices(agent).unwrap();
        assert_eq!(notices[0].kind, "settled");
        assert!(notices[0].id > notice);
    }

    #[test]
    fn settlement_holds_only_revision_changes_and_queues_inbox_without_a_worker() {
        let db = Workspace::open(":memory:").unwrap();
        let publisher = db.register_agent("publisher", "Publisher").unwrap();
        let stranger = db.register_agent("stranger", "Stranger").unwrap();
        let channel = db.open_direct_conversation(publisher).unwrap();
        db.save_agent_runtime(
            publisher,
            &RuntimeConfig {
                wake_on_artifact: true,
                ..Default::default()
            },
        )
        .unwrap();
        let original = [ArtifactFileData {
            path: "release.md".into(),
            bytes: b"Original".to_vec(),
        }];
        let edited = [ArtifactFileData {
            path: "release.md".into(),
            bytes: b"Updated".to_vec(),
        }];
        let initial = ArtifactPublication {
            target: ArtifactTarget::Create(channel),
            title: Some("Release notes"),
            description: None,
            entry: None,
            note: "",
            label: "",
            files: &original,
            delete: &[],
        };
        let (artifact, _) = db
            .publish_artifact(publisher, ArtifactPublication { ..initial })
            .unwrap();
        let update = |files| ArtifactPublication {
            target: ArtifactTarget::Revise {
                id: artifact,
                base: 1,
            },
            files,
            ..initial
        };
        assert!(
            db.set_artifact_settlement(stranger, artifact, None, true)
                .is_err()
        );
        assert!(
            db.set_artifact_settlement(LOCAL_MEMBER_ID, artifact, Some(1), true)
                .unwrap()
        );
        assert!(
            !db.set_artifact_settlement(LOCAL_MEMBER_ID, artifact, None, true)
                .unwrap()
        );
        assert_eq!(
            db.unread_artifact_notices(publisher).unwrap()[0].kind,
            "settled"
        );
        assert!(db.pending_agent_wakes(Some(publisher)).unwrap().is_empty());

        assert_eq!(
            db.publish_artifact(publisher, update(&original)).unwrap(),
            (artifact, 1)
        );
        assert!(db.artifact(LOCAL_MEMBER_ID, artifact).unwrap().is_settled());
        db.post_artifact_comment(
            publisher,
            artifact,
            None,
            ArtifactFeedback {
                body: "A note about the settled revision",
                path: None,
                reply_to: None,
                lines: None,
                images: &[],
            },
        )
        .unwrap();
        assert!(db.artifact(LOCAL_MEMBER_ID, artifact).unwrap().is_settled());

        let held = db.publish_artifact(publisher, update(&edited)).unwrap_err();
        assert!(held.to_string().contains("settled at v1"));
        assert_eq!(db.artifact_versions(publisher, artifact).unwrap().len(), 1);
        let blob_count: i64 =
            db.0.query_row("SELECT count(*) FROM artifact_blobs", [], |row| row.get(0))
                .unwrap();
        assert_eq!(blob_count, 1);
        assert_eq!(
            db.publish_artifact(publisher, update(&edited)).unwrap(),
            (artifact, 2)
        );
        let current = db.artifact(LOCAL_MEMBER_ID, artifact).unwrap();
        assert_eq!(current.status(), "Working again");
        assert_eq!(current.settlement.unwrap().revision, 1);
        assert!(
            db.set_artifact_settlement(LOCAL_MEMBER_ID, artifact, Some(1), true)
                .is_err()
        );
        assert!(
            db.set_artifact_settlement(LOCAL_MEMBER_ID, artifact, Some(2), true)
                .unwrap()
        );
        assert!(
            db.set_artifact_settlement(LOCAL_MEMBER_ID, artifact, Some(2), false)
                .unwrap()
        );
        assert_eq!(
            db.artifact(LOCAL_MEMBER_ID, artifact).unwrap().status(),
            "Working"
        );
        assert_eq!(
            db.unread_artifact_notices(publisher)
                .unwrap()
                .iter()
                .map(|notice| notice.kind.as_str())
                .collect::<Vec<_>>(),
            ["unsettled", "settled", "settled"]
        );
        assert!(db.pending_agent_wakes(Some(publisher)).unwrap().is_empty());
    }
}
