use rusqlite::{Connection, OptionalExtension, Result, Transaction, TransactionBehavior, params};

use super::{Workspace, artifacts::invalid, channel_membership::require_channel_admin};

pub(super) const ANNOUNCEMENT_SCHEMA: &str = "
    CREATE TABLE channel_artifact_announcements (
        channel_id INTEGER PRIMARY KEY REFERENCES channels(id) ON DELETE CASCADE,
        artifact_id INTEGER NOT NULL UNIQUE REFERENCES artifacts(id) ON DELETE CASCADE
    );";

impl Workspace {
    pub fn set_channel_announcement(
        &self,
        member: i64,
        channel: i64,
        artifact: Option<i64>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        set_announcement(&tx, member, channel, artifact)?;
        tx.commit()
    }
}

pub(super) fn set_announcement(
    db: &Connection,
    member: i64,
    channel: i64,
    artifact: Option<i64>,
) -> Result<()> {
    require_channel_admin(db, member, channel)?;
    let valid: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM channels c WHERE c.id = ?1 AND c.archived_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id))",
        [channel],
        |row| row.get(0),
    )?;
    if !valid {
        return Err(invalid("Choose an active channel for the announcement."));
    }
    if let Some(artifact) = artifact {
        let changed = db.execute(
            "INSERT INTO channel_artifact_announcements(channel_id, artifact_id)
             SELECT ?1, id FROM artifacts WHERE id = ?2 AND channel_id = ?1 AND deleted_at IS NULL AND NOT workspace_wide
             ON CONFLICT(channel_id) DO UPDATE SET artifact_id = excluded.artifact_id",
            params![channel, artifact],
        )?;
        if changed == 0 {
            return Err(invalid(
                "The announcement must be an artifact in this channel.",
            ));
        }
    } else {
        db.execute(
            "DELETE FROM channel_artifact_announcements WHERE channel_id = ?1",
            [channel],
        )?;
    }
    Ok(())
}

pub(super) fn guard_announcement_publish(
    db: &Connection,
    member: i64,
    artifact: i64,
) -> Result<()> {
    if let Some(channel) = db
        .query_row(
            "SELECT channel_id FROM channel_artifact_announcements WHERE artifact_id = ?1",
            [artifact],
            |row| row.get(0),
        )
        .optional()?
    {
        require_channel_admin(db, member, channel)?;
    }
    Ok(())
}

pub(super) fn notify_announcement_revision(
    db: &Connection,
    author: i64,
    artifact: i64,
    revision: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO artifact_notices(member_id, artifact_id, revision, author_id, kind, reason)
         SELECT m.id, ?1, ?2, ?3, 'announcement', 'followed' FROM members m
         WHERE m.kind = 'agent' AND m.id <> ?3 AND EXISTS (
            SELECT 1 FROM channel_artifact_announcements a JOIN channels c ON c.id = a.channel_id
            WHERE a.artifact_id = ?1 AND c.archived_at IS NULL
              AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = m.id)
         )",
        params![artifact, revision, author],
    )?;
    Ok(())
}

pub(super) fn clear_announcement(db: &Connection, artifact: i64) -> Result<()> {
    db.execute(
        "DELETE FROM channel_artifact_announcements WHERE artifact_id = ?1",
        [artifact],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{ArtifactFileData, ArtifactPublication, ArtifactTarget};
    use crate::workspace::LOCAL_MEMBER_ID;

    #[test]
    fn announcements_track_the_latest_revision_and_clear_when_artifacts_leave() {
        let db = Workspace::open(":memory:").unwrap();
        let owner = LOCAL_MEMBER_ID;
        let agent = db.register_agent("reader", "Reader").unwrap();
        let general = db.channels().unwrap()[0].id;
        let other = db.create_channel("Other").unwrap();
        let direct = db.open_direct_conversation(agent).unwrap();
        let first = [ArtifactFileData {
            path: "guide.md".into(),
            bytes: b"Guide".to_vec(),
        }];
        let second = [ArtifactFileData {
            path: "guide.md".into(),
            bytes: b"Updated".to_vec(),
        }];
        let publication = |target, files| ArtifactPublication {
            target,
            title: Some("Guide"),
            description: None,
            entry: None,
            note: "",
            label: "",
            files,
            delete: &[],
        };
        assert!(
            db.publish_announced_artifact(
                agent,
                publication(ArtifactTarget::Create(general), &first)
            )
            .is_err()
        );
        assert!(
            db.publish_announced_artifact(
                owner,
                publication(ArtifactTarget::Create(direct), &first)
            )
            .is_err()
        );
        assert!(db.artifacts(owner, None).unwrap().is_empty());
        let (id, _) = db
            .publish_announced_artifact(owner, publication(ArtifactTarget::Create(general), &first))
            .unwrap();
        assert!(db.set_channel_announcement(owner, other, Some(id)).is_err());
        assert!(db.set_channel_announcement(agent, general, None).is_err());
        let announcement = || {
            db.channels()
                .unwrap()
                .into_iter()
                .find(|channel| channel.id == general)
                .unwrap()
                .announcement
        };
        assert_eq!(announcement().unwrap().artifact, id);
        let revise = ArtifactTarget::Revise { id, base: 1 };
        assert!(
            db.publish_artifact(agent, publication(revise, &second))
                .is_err()
        );
        db.publish_artifact(owner, publication(revise, &second))
            .unwrap();
        assert_eq!(announcement().unwrap().revision, 2);
        let messages = db.unread_artifact_notices(agent).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].kind, "announcement");
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());
        db.set_artifact_workspace_visibility(owner, id, Some(2), true)
            .unwrap();
        assert!(announcement().is_none());
        assert!(
            db.set_channel_announcement(owner, general, Some(id))
                .is_err()
        );
        db.set_artifact_workspace_visibility(owner, id, Some(2), false)
            .unwrap();
        db.set_channel_announcement(owner, general, Some(id))
            .unwrap();
        db.delete_artifact(owner, id, Some(2)).unwrap();
        assert!(announcement().is_none());
        assert!(db.unread_artifact_notices(agent).unwrap().is_empty());
    }
}
