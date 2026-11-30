use rusqlite::{Connection, Result, Transaction, TransactionBehavior, params};

use super::{LOCAL_MEMBER_ID, Workspace, artifacts::invalid, require_channel_owner};

pub(super) const MEMBERSHIP_SCHEMA: &str = "
    CREATE TABLE private_channels (
        channel_id INTEGER PRIMARY KEY REFERENCES channels(id) ON DELETE CASCADE
    );
    CREATE TABLE channel_members (
        channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        PRIMARY KEY(channel_id, member_id)
    );
    CREATE VIEW channel_readers AS
        SELECT c.id AS channel_id, m.id AS member_id
          FROM channels c CROSS JOIN members m
          WHERE NOT EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
            AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)
        UNION ALL
        SELECT d.channel_id, m.id FROM direct_conversations d JOIN members m ON m.id IN (1, d.member_id)
        UNION ALL
        SELECT p.channel_id, m.member_id FROM private_channels p JOIN channel_members m USING(channel_id);";

pub(super) const CHANNEL_ROLES_SCHEMA: &str = "
    ALTER TABLE channel_members ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0 CHECK(is_admin IN (0, 1));
    INSERT INTO channel_members(channel_id, member_id)
        SELECT channel_id, member_id FROM channel_readers r
        WHERE NOT EXISTS(SELECT 1 FROM private_channels p WHERE p.channel_id = r.channel_id)
          AND NOT EXISTS(SELECT 1 FROM direct_conversations d WHERE d.channel_id = r.channel_id)
        ON CONFLICT DO NOTHING;
    CREATE VIEW channel_writers AS
        SELECT channel_id, member_id FROM channel_members WHERE member_id <> 1
        UNION ALL
        SELECT channel_id, member_id FROM channel_readers WHERE member_id = 1
        UNION ALL
        SELECT channel_id, member_id FROM direct_conversations;";

pub(super) const CHANNEL_DELETION_SCHEMA: &str = "
    CREATE TABLE deleted_channels (
        channel_id INTEGER PRIMARY KEY REFERENCES channels(id),
        deleted_at INTEGER NOT NULL DEFAULT (unixepoch())
    );
    DROP VIEW channel_writers;
    DROP VIEW channel_readers;
    CREATE VIEW channel_readers AS
        SELECT c.id AS channel_id, m.id AS member_id
          FROM channels c CROSS JOIN members m
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = c.id)
            AND NOT EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
            AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)
        UNION ALL
        SELECT d.channel_id, m.id FROM direct_conversations d JOIN members m ON m.id IN (1, d.member_id)
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = d.channel_id)
        UNION ALL
        SELECT p.channel_id, m.member_id FROM private_channels p JOIN channel_members m USING(channel_id)
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = p.channel_id);
    CREATE VIEW channel_writers AS
        SELECT channel_id, member_id FROM channel_members m WHERE member_id <> 1
          AND NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = m.channel_id)
        UNION ALL
        SELECT channel_id, member_id FROM channel_readers WHERE member_id = 1
        UNION ALL
        SELECT channel_id, member_id FROM direct_conversations d
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = d.channel_id);";

#[derive(Clone)]
pub struct ChannelMember {
    pub id: i64,
    pub name: String,
    pub handle: Option<String>,
    pub joined: bool,
    pub admin: bool,
}

pub(super) const ARCHIVED_AGENT_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS archived_agents (
        member_id INTEGER PRIMARY KEY REFERENCES members(id) ON DELETE CASCADE,
        archived_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    DROP VIEW channel_writers;
    CREATE VIEW channel_writers AS
        SELECT channel_id, member_id FROM channel_members m WHERE member_id <> 1
          AND NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = m.channel_id)
          AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = m.member_id)
        UNION ALL
        SELECT channel_id, member_id FROM channel_readers WHERE member_id = 1
        UNION ALL
        SELECT channel_id, member_id FROM direct_conversations d
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = d.channel_id)
          AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = d.member_id);";

impl Workspace {
    pub fn delete_channel(&self, actor: i64, channel: i64) -> Result<()> {
        require_channel_owner(actor)?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let default: i64 = tx.query_row("SELECT min(id) FROM channels", [], |row| row.get(0))?;
        if channel == default {
            return Err(invalid("The default channel cannot be deleted."));
        }
        require_channel_admin(&tx, actor, channel)?;
        tx.execute(
            "INSERT INTO deleted_channels(channel_id) VALUES (?1)",
            [channel],
        )?;
        tx.execute(
            "UPDATE channels SET name = char(31) || 'deleted:' || id,
                 archived_at = coalesce(archived_at, CURRENT_TIMESTAMP) WHERE id = ?1",
            [channel],
        )?;
        tx.execute(
            "INSERT INTO task_status_history(task_id, status, reason)
             SELECT id, 'closed', 'Channel deleted' FROM tasks
             WHERE channel_id = ?1 AND status NOT IN ('done', 'closed')",
            [channel],
        )?;
        tx.execute("UPDATE tasks SET status = 'closed' WHERE channel_id = ?1 AND status NOT IN ('done', 'closed')", [channel])?;
        for table in [
            "drafts",
            "pinned_channels",
            "channel_artifact_announcements",
            "channel_members",
            "activity_mutes",
            "read_positions",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE channel_id = ?1"),
                [channel],
            )?;
        }
        tx.execute(
            "UPDATE reminders SET channel_id = NULL, message_id = NULL WHERE channel_id = ?1",
            [channel],
        )?;
        tx.execute(
            "DELETE FROM artifact_review_drafts WHERE artifact_id IN (
            SELECT id FROM artifacts WHERE channel_id = ?1 AND NOT workspace_wide)",
            [channel],
        )?;
        prune_channel_activity(&tx, channel)?;
        tx.commit()
    }

    pub fn channel_members(&self, viewer: i64, channel: i64) -> Result<Vec<ChannelMember>> {
        self.0.prepare(
            "SELECT m.id, m.display_name, m.handle,
                    m.id = 1 OR d.member_id = m.id OR pd.channel_id IS NOT NULL OR joined.member_id IS NOT NULL,
                    coalesce(joined.is_admin, 0)
             FROM channel_readers reader JOIN members m ON m.id = reader.member_id
             LEFT JOIN direct_conversations d ON d.channel_id = reader.channel_id
             LEFT JOIN peer_direct_conversations pd ON pd.channel_id = reader.channel_id
             LEFT JOIN channel_members joined ON joined.channel_id = reader.channel_id AND joined.member_id = m.id
             WHERE reader.channel_id = ?1
               AND EXISTS (SELECT 1 FROM channel_readers v WHERE v.channel_id = ?1 AND v.member_id = ?2)
               AND (d.member_id = m.id OR pd.channel_id IS NOT NULL OR NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = m.id))
             ORDER BY m.display_name COLLATE NOCASE, m.id",
        )?.query_map(params![channel, viewer], |row| Ok(ChannelMember {
            id: row.get(0)?, name: row.get(1)?, handle: row.get(2)?, joined: row.get::<_, Option<bool>>(3)?.unwrap_or(false), admin: row.get(4)?,
        }))?.collect()
    }

    pub fn set_channel_member(
        &self,
        actor: i64,
        channel: i64,
        member: i64,
        joined: bool,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let editable: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM channels c WHERE c.id = ?1 AND c.archived_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)
               AND NOT EXISTS (SELECT 1 FROM peer_direct_conversations pd WHERE pd.channel_id = c.id)
               AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = ?2)
               AND (?2 = ?4 OR (?2 = ?5 AND NOT ?3) OR EXISTS (SELECT 1 FROM channel_members m
                       WHERE m.channel_id = c.id AND m.member_id = ?2 AND (?3 OR m.is_admin))))",
            params![channel, actor, joined, LOCAL_MEMBER_ID, member],
            |row| row.get(0),
        )?;
        if !editable {
            return Err(invalid(
                "Channel membership cannot be changed by this member.",
            ));
        }
        if joined {
            join_channel(&tx, channel, member, false)?;
        } else {
            if member == LOCAL_MEMBER_ID {
                return Err(invalid("The workspace owner stays in local channels."));
            }
            tx.execute(
                "DELETE FROM channel_members WHERE channel_id = ?1 AND member_id = ?2",
                params![channel, member],
            )?;
            prune_channel_activity(&tx, channel)?;
        }
        tx.commit()
    }

    pub fn join_public_channel(&self, channel: i64, member: i64) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let public: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM channels c WHERE c.id = ?1 AND c.archived_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
                AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id))",
            [channel],
            |row| row.get(0),
        )?;
        if !public {
            return Err(invalid("Choose an active public channel to join."));
        }
        join_channel(&tx, channel, member, false)?;
        tx.commit()
    }

    pub fn set_channel_role(
        &self,
        actor: i64,
        channel: i64,
        member: i64,
        admin: bool,
    ) -> Result<()> {
        if member == LOCAL_MEMBER_ID || member == actor {
            return Err(invalid(
                "Choose another member besides the workspace owner.",
            ));
        }
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        require_channel_admin(&tx, actor, channel)?;
        let changed = tx.execute(
            "UPDATE channel_members SET is_admin = ?3 WHERE channel_id = ?1 AND member_id = ?2
             AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = ?2)
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)",
            params![channel, member, admin],
        )?;
        if changed == 0 {
            return Err(invalid("Choose a member of an active channel."));
        }
        tx.commit()
    }

    pub fn member_can_write_channel(&self, member: i64, channel: i64) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?2)",
            params![channel, member],
            |row| row.get(0),
        )
    }

    pub fn set_channel_visibility(&self, actor: i64, channel: i64, private: bool) -> Result<()> {
        require_channel_owner(actor)?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        set_visibility(&tx, channel, private)?;
        tx.commit()
    }
}

pub(super) fn require_channel_admin(db: &Connection, actor: i64, channel: i64) -> Result<()> {
    let allowed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM channels c WHERE c.id = ?1
           AND NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = c.id)
           AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)
           AND NOT EXISTS (SELECT 1 FROM peer_direct_conversations pd WHERE pd.channel_id = c.id)
           AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = ?2)
           AND (?2 = ?3 OR EXISTS(SELECT 1 FROM channel_members m
                    WHERE m.channel_id = c.id AND m.member_id = ?2 AND m.is_admin)))",
        params![channel, actor, LOCAL_MEMBER_ID],
        |row| row.get(0),
    )?;
    if !allowed {
        return Err(invalid(
            "Only the workspace owner or a channel admin can do this.",
        ));
    }
    Ok(())
}

pub(super) fn join_channel(db: &Connection, channel: i64, member: i64, admin: bool) -> Result<()> {
    let archived: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM archived_agents WHERE member_id = ?1)",
        [member],
        |row| row.get(0),
    )?;
    if archived {
        return Err(invalid("Archived agents cannot join channels."));
    }
    db.execute(
        "INSERT INTO channel_members(channel_id, member_id, is_admin) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
        params![channel, member, admin],
    )?;
    Ok(())
}

pub(super) fn set_visibility(db: &Connection, channel: i64, private: bool) -> Result<()> {
    let editable: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM channels c WHERE c.id = ?1 AND c.archived_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id))",
        [channel],
        |row| row.get(0),
    )?;
    if !editable {
        return Err(invalid(
            "Choose an active channel to change its visibility.",
        ));
    }
    if private {
        join_channel(db, channel, LOCAL_MEMBER_ID, true)?;
        db.execute(
            "INSERT INTO private_channels(channel_id) VALUES (?1) ON CONFLICT DO NOTHING",
            [channel],
        )?;
        prune_channel_activity(db, channel)?;
    } else {
        db.execute(
            "DELETE FROM private_channels WHERE channel_id = ?1",
            [channel],
        )?;
    }
    Ok(())
}

fn prune_channel_activity(db: &Connection, channel: i64) -> Result<()> {
    db.execute(
        "DELETE FROM thread_follows WHERE channel_id = ?1 AND member_id NOT IN
            (SELECT member_id FROM channel_writers WHERE channel_id = ?1)",
        [channel],
    )?;
    db.execute(
        "DELETE FROM task_follows WHERE task_id IN (SELECT id FROM tasks WHERE channel_id = ?1)
            AND member_id NOT IN (SELECT member_id FROM channel_writers WHERE channel_id = ?1)",
        [channel],
    )?;
    for table in [
        "artifact_follows",
        "artifact_notices",
        "artifact_settled_holds",
    ] {
        db.execute(
            &format!(
                "DELETE FROM {table} WHERE artifact_id IN
             (SELECT id FROM artifacts WHERE channel_id = ?1 AND NOT workspace_wide)
             AND member_id NOT IN (SELECT member_id FROM channel_writers WHERE channel_id = ?1)"
            ),
            [channel],
        )?;
    }
    db.execute(
        "DELETE FROM agent_wakes WHERE channel_id = ?1 AND kind NOT IN ('reminder', 'artifact')
         AND member_id NOT IN (SELECT member_id FROM channel_writers WHERE channel_id = ?1)",
        [channel],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        reminders::ReminderAnchor,
        workspace::{DraftTarget, PendingAttachment},
    };

    #[test]
    fn deleted_channels_hide_history_and_keep_workspace_artifacts_and_forwarded_copies() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let channel = db.create_channel("Briefing").unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        db.set_channel_member(LOCAL_MEMBER_ID, channel, agent, true)
            .unwrap();
        db.set_channel_role(LOCAL_MEMBER_ID, channel, agent, true)
            .unwrap();
        let message = db
            .send_with_attachments(
                channel,
                None,
                "Shipment briefing",
                &[
                    PendingAttachment {
                        name: "archive.md".into(),
                        bytes: b"Workspace copy".to_vec(),
                    },
                    PendingAttachment {
                        name: "internal.md".into(),
                        bytes: b"Channel copy".to_vec(),
                    },
                ],
                false,
            )
            .unwrap();
        let files = db
            .message_at(channel, None, message)
            .unwrap()
            .unwrap()
            .attachments;
        let (shared, _) = db
            .save_attachment_as_artifact(LOCAL_MEMBER_ID, files[0].id)
            .unwrap();
        let (scoped, _) = db
            .save_attachment_as_artifact(LOCAL_MEMBER_ID, files[1].id)
            .unwrap();
        db.set_channel_announcement(LOCAL_MEMBER_ID, channel, Some(scoped))
            .unwrap();
        db.set_artifact_workspace_visibility(LOCAL_MEMBER_ID, shared, None, true)
            .unwrap();
        let forward = db
            .forward_message(channel, message, general, "Copied before deletion")
            .unwrap();
        db.post_message(channel, Some(message), "Briefing reply")
            .unwrap();
        let task = db.create_task(channel, "Finish the briefing").unwrap();
        db.save_draft(channel, Some(message), "Unsent briefing reply")
            .unwrap();
        db.save_draft_for(channel, DraftTarget::Task(task), "Unsent task comment")
            .unwrap();
        db.set_message_saved(message, true).unwrap();
        let reminder = db
            .schedule_reminder(
                LOCAL_MEMBER_ID,
                "Send notes",
                3600,
                None,
                Some(ReminderAnchor { channel, message }),
            )
            .unwrap();

        assert!(db.delete_channel(agent, channel).is_err());
        assert!(db.delete_channel(LOCAL_MEMBER_ID, general).is_err());
        db.delete_channel(LOCAL_MEMBER_ID, channel).unwrap();
        assert!(db.channels().unwrap().iter().all(|c| c.id != channel));
        assert!(!db.member_can_read_channel(agent, channel).unwrap());
        assert!(db.messages(channel, None).unwrap().is_empty());
        assert!(
            db.search_messages(Some(channel), "briefing")
                .unwrap()
                .is_empty()
        );
        assert!(db.task_comments(channel, task).unwrap().is_empty());
        assert_eq!(
            db.0.query_row("SELECT status FROM tasks WHERE id = ?1", [task], |r| r
                .get::<_, String>(
                0
            ))
            .unwrap(),
            "closed"
        );
        assert!(db.drafts().unwrap().is_empty());
        assert!(db.save_draft(channel, None, "Stale window").is_err());
        assert!(db.saved_messages().unwrap().is_empty());
        assert!(
            db.reminder(LOCAL_MEMBER_ID, reminder)
                .unwrap()
                .anchor
                .is_none()
        );
        assert!(db.attachment_bytes(files[0].id).is_err());
        assert!(db.artifact(LOCAL_MEMBER_ID, scoped).is_err());
        assert!(db.artifact(LOCAL_MEMBER_ID, shared).unwrap().workspace_wide);
        assert!(
            db.set_artifact_workspace_visibility(LOCAL_MEMBER_ID, shared, None, false)
                .is_err()
        );
        let preserved = db.message_at(general, None, forward).unwrap().unwrap();
        assert!(preserved.body.contains("Shipment briefing"));
        assert!(preserved.forwarded_from.is_none());
        assert_eq!(
            db.attachment_bytes(preserved.attachments[0].id).unwrap(),
            b"Workspace copy"
        );
        let replacement = db.create_channel("Briefing").unwrap();
        assert_ne!(replacement, channel);
        assert!(db.set_channel_archived(channel, false).is_err());
    }

    #[test]
    fn membership_upgrade_preserves_public_posting_and_private_grants() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let public = db.create_channel("Release").unwrap();
        let private = db
            .create_channel_with_visibility(LOCAL_MEMBER_ID, "Restricted", "", true)
            .unwrap();
        let reader = db.register_agent("reader", "Reader").unwrap();
        let outsider = db.register_agent("outsider", "Outsider").unwrap();
        db.set_channel_member(LOCAL_MEMBER_ID, private, reader, true)
            .unwrap();
        let direct = db.open_direct_conversation(reader).unwrap();
        db.0.execute_batch("DROP VIEW channel_writers; DROP VIEW channel_readers; DROP TABLE channel_members; DROP TABLE private_channels; DROP TABLE deleted_channels; DROP TABLE message_forward_snapshots;").unwrap();
        db.0.execute_batch(MEMBERSHIP_SCHEMA).unwrap();
        db.0.execute("INSERT INTO private_channels VALUES (?1)", [private])
            .unwrap();
        db.0.execute(
            "INSERT INTO channel_members VALUES (?1, ?2), (?1, ?3)",
            params![private, LOCAL_MEMBER_ID, reader],
        )
        .unwrap();
        db.0.execute_batch(super::super::artifact_discussions::REMOVE_COMMENT_MUTATIONS)
            .unwrap();
        db.0.execute_batch(super::super::artifact_review_drafts::REMOVE_REVIEW_DRAFT_SCHEMA)
            .unwrap();
        db.0.pragma_update(None, "user_version", 60).unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        assert!(
            db.post_message_as(
                public,
                None,
                "Before join-to-post, posting was allowed",
                outsider
            )
            .is_ok()
        );
        assert!(
            db.post_message_as(private, None, "Granted access", reader)
                .is_ok()
        );
        assert!(!db.member_can_read_channel(outsider, private).unwrap());
        assert!(!db.member_can_write_channel(outsider, direct).unwrap());
        assert!(db.member_can_write_channel(reader, direct).unwrap());
        let new_agent = db.register_agent("new-agent", "New agent").unwrap();
        assert!(db.member_can_read_channel(new_agent, public).unwrap());
        assert!(!db.member_can_write_channel(new_agent, public).unwrap());
    }
}
