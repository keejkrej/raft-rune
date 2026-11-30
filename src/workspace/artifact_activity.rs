use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Result, Transaction, params};

use super::Workspace;
use crate::{
    artifacts::{Artifact, ArtifactNotice},
    mentions,
};

pub(super) fn migrate(db: &Transaction<'_>) -> Result<()> {
    // The existing triggers and indexes use the same names and columns after the queue is rebuilt.
    let definitions = db
        .prepare(
            "SELECT type, name, sql FROM sqlite_schema
         WHERE (type = 'index' AND tbl_name = 'agent_wakes' AND sql IS NOT NULL)
            OR (type = 'trigger' AND instr(sql, 'agent_wakes') > 0)
         ORDER BY rowid",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>>>()?;
    for (kind, name, _) in &definitions {
        if kind == "trigger" {
            db.execute_batch(&format!("DROP TRIGGER \"{}\"", name.replace('"', "\"\"")))?;
        }
    }
    db.execute_batch(
        "ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_artifact INTEGER NOT NULL DEFAULT 0;
         CREATE TABLE artifact_follows (
             member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
             artifact_id INTEGER NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
             PRIMARY KEY (member_id, artifact_id)
         ) WITHOUT ROWID;
         CREATE INDEX artifact_follows_by_artifact ON artifact_follows(artifact_id);
         INSERT INTO artifact_follows(member_id, artifact_id)
             SELECT author_id, artifact_id FROM artifact_versions WHERE number = 1;
         CREATE TABLE artifact_notices (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
             artifact_id INTEGER NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
             revision INTEGER NOT NULL,
             author_id INTEGER NOT NULL REFERENCES members(id),
             comment_id INTEGER REFERENCES artifact_comments(id) ON DELETE CASCADE,
             review_id INTEGER REFERENCES artifact_reviews(id) ON DELETE CASCADE,
             kind TEXT NOT NULL CHECK (kind IN ('comment', 'review', 'resolved')),
             reason TEXT NOT NULL CHECK (reason IN ('mentioned', 'followed', 'reply')),
             read INTEGER NOT NULL DEFAULT 0 CHECK (read IN (0, 1)),
             CHECK ((comment_id IS NULL) <> (review_id IS NULL))
         );
         CREATE INDEX unread_artifact_notices_by_member ON artifact_notices(member_id, id DESC) WHERE NOT read;
         CREATE INDEX artifact_notices_by_artifact ON artifact_notices(artifact_id);
         ALTER TABLE agent_wakes RENAME TO previous_agent_wakes;
         CREATE TABLE agent_wakes (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             member_id INTEGER NOT NULL REFERENCES agent_runtime_configs(member_id) ON DELETE CASCADE,
             channel_id INTEGER REFERENCES channels(id) ON DELETE CASCADE,
             kind TEXT NOT NULL,
             message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
             task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
             comment_id INTEGER REFERENCES task_comments(id) ON DELETE CASCADE,
             reminder_id INTEGER REFERENCES reminders(id) ON DELETE CASCADE,
             reminder_revision INTEGER,
             artifact_notice_id INTEGER,
             CHECK ((channel_id IS NOT NULL AND reminder_id IS NULL AND reminder_revision IS NULL AND (
                       (kind IN ('direct', 'mention', 'thread') AND message_id IS NOT NULL AND task_id IS NULL AND comment_id IS NULL AND artifact_notice_id IS NULL)
                       OR (kind = 'assignment' AND message_id IS NULL AND task_id IS NOT NULL AND comment_id IS NULL AND artifact_notice_id IS NULL)
                       OR (kind = 'task_comment' AND message_id IS NULL AND task_id IS NOT NULL AND comment_id IS NOT NULL AND artifact_notice_id IS NULL)
                       OR (kind = 'artifact' AND message_id IS NULL AND task_id IS NULL AND comment_id IS NULL AND artifact_notice_id IS NOT NULL)))
                 OR (kind = 'reminder' AND channel_id IS NULL AND message_id IS NULL AND task_id IS NULL AND comment_id IS NULL
                     AND reminder_id IS NOT NULL AND reminder_revision IS NOT NULL AND artifact_notice_id IS NULL))
         );
         INSERT INTO agent_wakes(id, member_id, channel_id, kind, message_id, task_id, comment_id, reminder_id, reminder_revision)
         SELECT id, member_id, channel_id, kind, message_id, task_id, comment_id, reminder_id, reminder_revision FROM previous_agent_wakes;
         INSERT INTO sqlite_sequence(name, seq)
         SELECT 'agent_wakes', seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
             AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'agent_wakes');
         UPDATE sqlite_sequence SET seq = max(seq, coalesce((
             SELECT seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
         ), 0)) WHERE name = 'agent_wakes';
         DROP TABLE previous_agent_wakes;
         CREATE UNIQUE INDEX agent_artifact_notice ON agent_wakes(artifact_notice_id) WHERE artifact_notice_id IS NOT NULL;
         CREATE TRIGGER remove_deleted_artifact_wake AFTER DELETE ON artifact_notices BEGIN
             DELETE FROM agent_wakes WHERE artifact_notice_id = OLD.id;
         END;
         PRAGMA user_version = 52;",
    )?;
    for (_, name, sql) in definitions {
        if name != "agent_artifact_notice" && name != "remove_deleted_artifact_wake" {
            db.execute_batch(&sql)?;
        }
    }
    Ok(())
}

impl Workspace {
    pub fn follows_artifact(&self, member: i64, id: i64) -> Result<bool> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let follows = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM artifact_follows WHERE member_id = ?1 AND artifact_id = ?2)",
            params![member, id], |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(follows)
    }

    pub fn set_artifact_follow(&self, member: i64, id: i64, follows: bool) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, rusqlite::TransactionBehavior::Immediate)?;
        self.artifact(member, id)?;
        if follows {
            follow(&tx, member, id)?;
        } else {
            tx.execute(
                "DELETE FROM artifact_follows WHERE member_id = ?1 AND artifact_id = ?2",
                params![member, id],
            )?;
            tx.execute(
                "DELETE FROM agent_wakes WHERE artifact_notice_id IN (
                    SELECT id FROM artifact_notices WHERE member_id = ?1 AND artifact_id = ?2 AND reason = 'followed'
                )",
                params![member, id],
            )?;
        }
        tx.commit()
    }

    pub fn unread_artifact_notices(&self, member: i64) -> Result<Vec<ArtifactNotice>> {
        self.0.prepare(
            "SELECT n.id, n.artifact_id, n.revision, a.title, m.display_name, n.kind, n.reason, n.comment_id, n.review_id
             FROM artifact_notices n JOIN artifacts a ON a.id = n.artifact_id
             JOIN members m ON m.id = n.author_id
             WHERE n.member_id = ?1 AND NOT n.read AND a.deleted_at IS NULL
                AND (a.workspace_wide OR EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = a.channel_id AND member_id = ?1)) ORDER BY n.id DESC",
        )?.query_map([member], |row| {
            Ok(ArtifactNotice {
                id: row.get(0)?, artifact: row.get(1)?, revision: row.get(2)?,
                title: row.get(3)?, author: row.get(4)?, kind: row.get(5)?,
                reason: row.get(6)?, comment: row.get(7)?, review: row.get(8)?,
            })
        })?.collect()
    }

    pub fn mark_artifact_notice_read(&self, member: i64, notice: i64) -> Result<bool> {
        Ok(self.0.execute(
            "UPDATE artifact_notices SET read = 1 WHERE member_id = ?1 AND id = ?2 AND NOT read",
            params![member, notice],
        )? > 0)
    }
}

pub(super) fn follow(db: &Connection, member: i64, artifact: i64) -> Result<()> {
    db.execute(
        "INSERT INTO artifact_follows(member_id, artifact_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![member, artifact],
    )?;
    Ok(())
}

pub(super) struct FeedbackNotice<'a> {
    pub author: i64,
    pub artifact: &'a Artifact,
    pub revision: i64,
    pub comment: Option<i64>,
    pub review: Option<i64>,
    pub bodies: Vec<&'a str>,
    pub replies_to: Vec<i64>,
    pub resolved: bool,
    pub previous_body: Option<&'a str>,
}

pub(super) fn notify(db: &Connection, notice: FeedbackNotice<'_>) -> Result<()> {
    let FeedbackNotice {
        author,
        artifact,
        revision,
        comment,
        review,
        bodies,
        replies_to,
        resolved,
        previous_body,
    } = notice;
    let kind = if resolved {
        "resolved"
    } else if review.is_some() {
        "review"
    } else {
        "comment"
    };
    let mut recipients = HashMap::new();
    for parent in replies_to {
        let mut replies = db.prepare_cached(
            "SELECT author_id FROM artifact_comments WHERE deleted_at IS NULL AND id IN (
                 SELECT id FROM artifact_comments WHERE id = ?1
                 UNION SELECT thread_id FROM artifact_comments WHERE id = ?1
             )",
        )?;
        for member in replies.query_map([parent], |row| row.get::<_, i64>(0))? {
            recipients.insert(member?, "reply");
        }
    }
    if previous_body.is_none() && (!resolved || !bodies.is_empty()) {
        let mut follows =
            db.prepare_cached("SELECT member_id FROM artifact_follows WHERE artifact_id = ?1")?;
        for member in follows.query_map([artifact.id], |row| row.get::<_, i64>(0))? {
            recipients.insert(member?, "followed");
        }
    }
    let mut handles: HashSet<_> = bodies
        .iter()
        .flat_map(|body| mentions::handles(body))
        .collect();
    if let Some(previous) = previous_body {
        for handle in mentions::handles(previous) {
            handles.remove(&handle);
        }
    }
    let mut lookup = db.prepare_cached("SELECT id FROM members WHERE handle = ?1")?;
    for handle in handles {
        for member in lookup.query_map([handle], |row| row.get::<_, i64>(0))? {
            recipients.insert(member?, "mentioned");
        }
    }
    recipients.remove(&author);
    for (member, reason) in recipients {
        let mut insert = db.prepare_cached(
            "INSERT INTO artifact_notices(member_id, artifact_id, revision, author_id, comment_id, review_id, kind, reason)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
             WHERE ?10 OR EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?9 AND member_id = ?1) RETURNING id",
        )?;
        let id = insert
            .query_row(
                params![
                    member,
                    artifact.id,
                    revision,
                    author,
                    comment,
                    review,
                    kind,
                    reason,
                    artifact.channel,
                    artifact.workspace_wide
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        if let Some(id) = id
            && reason != "reply"
        {
            db.execute(
                "INSERT INTO agent_wakes(member_id, channel_id, kind, artifact_notice_id)
                 SELECT member_id, ?2, 'artifact', ?3 FROM agent_runtime_configs WHERE member_id = ?1 AND wake_on_artifact",
                params![member, artifact.channel, id],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::LOCAL_MEMBER_ID;
    use crate::{
        agent_runtime::RuntimeConfig,
        artifacts::{
            ArtifactFeedback, ArtifactFileData, ArtifactPublication, ArtifactReview, ArtifactTarget,
        },
    };

    #[test]
    fn review_deduplicates_mentions_and_followers_and_keeps_inbox_after_delivery() {
        let db = Workspace::open(":memory:").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        let quiet = db.register_agent("quiet", "Quiet").unwrap();
        let outsider = db.register_agent("outside", "Outside").unwrap();
        let enabled = RuntimeConfig {
            wake_on_artifact: true,
            ..Default::default()
        };
        db.save_agent_runtime(reviewer, &enabled).unwrap();
        db.save_agent_runtime(outsider, &enabled).unwrap();
        db.save_agent_runtime(quiet, &RuntimeConfig::default())
            .unwrap();
        let channel = db.channels().unwrap()[0].id;
        let files = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"Draft".to_vec(),
        }];
        let publish = |channel| ArtifactPublication {
            target: ArtifactTarget::Create(channel),
            title: Some("Report"),
            description: None,
            entry: None,
            note: "",
            label: "",
            files: &files,
            delete: &[],
        };
        let (artifact, _) = db
            .publish_artifact(LOCAL_MEMBER_ID, publish(channel))
            .unwrap();
        db.set_artifact_follow(reviewer, artifact, true).unwrap();
        db.set_artifact_follow(quiet, artifact, true).unwrap();
        let comments = [
            ArtifactFeedback {
                body: "@reviewer Check the report.",
                path: Some("report.md"),
                reply_to: None,
                lines: None,
                images: &[],
            },
            ArtifactFeedback {
                body: "@reviewer Check the totals.",
                path: None,
                reply_to: None,
                lines: None,
                images: &[],
            },
        ];
        let review = || ArtifactReview {
            revision: None,
            summary: Some("Review requested from @reviewer"),
            comments: &comments,
            request_key: Some("publish-review"),
        };
        let saved = db
            .post_artifact_review(LOCAL_MEMBER_ID, artifact, review())
            .unwrap();
        assert_eq!(
            db.post_artifact_review(LOCAL_MEMBER_ID, artifact, review())
                .unwrap(),
            saved
        );
        let wakes = db.pending_agent_wakes(None).unwrap();
        assert_eq!(wakes.len(), 1);
        let wake = &wakes[0];
        assert_eq!(wake.kind, "artifact");
        assert_eq!(wake.target, format!("artifact:{artifact}"));
        assert_eq!(
            (wake.artifact, wake.artifact_comment, wake.artifact_review),
            (Some(artifact), None, Some(saved))
        );
        let mention = db.unread_artifact_notices(reviewer).unwrap();
        assert_eq!(mention.len(), 1);
        assert_eq!(mention[0].reason, "mentioned");
        assert_eq!(
            db.unread_artifact_notices(quiet).unwrap()[0].reason,
            "followed"
        );
        assert!(!db.mark_artifact_notice_read(quiet, mention[0].id).unwrap());
        db.complete_agent_wake(wake).unwrap();
        assert!(db.pending_agent_wakes(None).unwrap().is_empty());
        assert_eq!(db.unread_artifact_notices(reviewer).unwrap().len(), 1);
        assert!(
            db.mark_artifact_notice_read(reviewer, mention[0].id)
                .unwrap()
        );
        assert!(db.unread_artifact_notices(reviewer).unwrap().is_empty());

        let dm = db.open_direct_conversation(reviewer).unwrap();
        let (private, _) = db.publish_artifact(LOCAL_MEMBER_ID, publish(dm)).unwrap();
        assert!(db.set_artifact_follow(outsider, private, true).is_err());
        db.set_artifact_follow(reviewer, private, true).unwrap();
        let comment = |body| ArtifactFeedback {
            body,
            path: None,
            reply_to: None,
            lines: None,
            images: &[],
        };
        db.post_artifact_comment(
            LOCAL_MEMBER_ID,
            private,
            None,
            comment("Private feedback for @outside"),
        )
        .unwrap();
        assert!(db.unread_artifact_notices(outsider).unwrap().is_empty());
        assert!(
            db.pending_agent_wakes(Some(reviewer)).unwrap()[0]
                .artifact_comment
                .is_some()
        );
        db.set_artifact_follow(reviewer, private, false).unwrap();
        assert!(db.pending_agent_wakes(Some(reviewer)).unwrap().is_empty());
        db.post_artifact_comment(
            LOCAL_MEMBER_ID,
            private,
            None,
            comment("@reviewer Please look again."),
        )
        .unwrap();
        assert_eq!(db.pending_agent_wakes(Some(reviewer)).unwrap().len(), 1);
        db.save_agent_runtime(reviewer, &RuntimeConfig::default())
            .unwrap();
        assert!(db.pending_agent_wakes(Some(reviewer)).unwrap().is_empty());
        assert_eq!(db.unread_artifact_notices(reviewer).unwrap().len(), 2);
    }
}
