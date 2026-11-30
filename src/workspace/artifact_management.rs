use rusqlite::{Result, Transaction, TransactionBehavior, params};

use super::{LOCAL_MEMBER_ID, Workspace, artifacts::invalid};

pub(super) const MANAGEMENT_SCHEMA: &str = "
    ALTER TABLE artifacts ADD COLUMN workspace_wide INTEGER NOT NULL DEFAULT 0 CHECK(workspace_wide IN (0,1));
    ALTER TABLE artifacts ADD COLUMN deleted_at INTEGER;
    PRAGMA user_version = 57;";

impl Workspace {
    pub fn set_artifact_workspace_visibility(
        &self,
        member: i64,
        id: i64,
        expected: Option<i64>,
        workspace_wide: bool,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.require_artifact_manager(member, id, expected)?;
        if !workspace_wide && member != LOCAL_MEMBER_ID {
            return Err(invalid(
                "Only the workspace owner can return an artifact to its original conversation.",
            ));
        }
        if !workspace_wide && tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM artifacts a JOIN deleted_channels d ON d.channel_id = a.channel_id WHERE a.id = ?1)",
            [id], |row| row.get::<_, bool>(0),
        )? {
            return Err(invalid("The original channel was deleted."));
        }
        let changed = tx.execute(
            "UPDATE artifacts SET workspace_wide = ?2 WHERE id = ?1 AND workspace_wide <> ?2",
            params![id, workspace_wide],
        )? > 0;
        if changed && workspace_wide {
            super::channel_announcements::clear_announcement(&tx, id)?;
        }
        if changed && !workspace_wide {
            // The original conversation still decides who can be notified after narrowing.
            for table in [
                "artifact_notices",
                "artifact_follows",
                "artifact_settled_holds",
            ] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE artifact_id = ?1 AND EXISTS (
                        SELECT 1 FROM artifacts a WHERE a.id = ?1 AND NOT EXISTS (
                            SELECT 1 FROM channel_readers r WHERE r.channel_id = a.channel_id AND r.member_id = {table}.member_id
                        )
                    )"),
                    [id],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn delete_artifact(&self, member: i64, id: i64, expected: Option<i64>) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.require_artifact_manager(member, id, expected)?;
        super::channel_announcements::clear_announcement(&tx, id)?;
        tx.execute(
            "UPDATE artifacts SET deleted_at = unixepoch() WHERE id = ?1",
            [id],
        )?;
        tx.execute("DELETE FROM artifact_notices WHERE artifact_id = ?1", [id])?;
        tx.execute("DELETE FROM artifact_follows WHERE artifact_id = ?1", [id])?;
        tx.execute(
            "DELETE FROM artifact_review_drafts WHERE artifact_id = ?1",
            [id],
        )?;
        tx.execute(
            "DELETE FROM artifact_settled_holds WHERE artifact_id = ?1",
            [id],
        )?;
        tx.execute(
            "DELETE FROM artifact_attachment_sources WHERE artifact_id = ?1",
            [id],
        )?;
        tx.commit()
    }

    fn require_artifact_manager(&self, member: i64, id: i64, expected: Option<i64>) -> Result<()> {
        let artifact = self.artifact(member, id)?;
        if !artifact.workspace_wide && !self.member_can_write_channel(member, artifact.channel)? {
            return Err(invalid("Join this channel before managing its artifacts."));
        }
        let author: i64 = self.0.query_row(
            "SELECT author_id FROM artifact_versions WHERE artifact_id = ?1 AND number = 1",
            [id],
            |row| row.get(0),
        )?;
        if member != LOCAL_MEMBER_ID && member != author {
            return Err(invalid(
                "Only the artifact author or the workspace owner can manage it.",
            ));
        }
        if let Some(expected) = expected
            && expected != artifact.latest
        {
            return Err(invalid(&format!(
                "Artifact changed to v{}. Review that revision before continuing.",
                artifact.latest
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_runtime::RuntimeConfig,
        artifacts::{ArtifactFeedback, ArtifactFileData, ArtifactPublication, ArtifactTarget},
        workspace::PendingAttachment,
    };

    #[test]
    fn sharing_and_returning_preserve_private_sources_and_clear_ineligible_wakes() {
        let db = Workspace::open(":memory:").unwrap();
        let author = db.register_agent("author", "Author").unwrap();
        let outsider = db.register_agent("outside", "Outside").unwrap();
        db.save_agent_runtime(
            outsider,
            &RuntimeConfig {
                wake_on_artifact: true,
                ..Default::default()
            },
        )
        .unwrap();
        let channel = db.open_direct_conversation(author).unwrap();
        let attachment = db
            .stage_attachment(
                channel,
                author,
                &PendingAttachment {
                    name: "notes.md".into(),
                    bytes: b"Notes".to_vec(),
                },
            )
            .unwrap();
        db.post_message_with_uploads(channel, None, "Source message", author, &[attachment])
            .unwrap();
        let (artifact, _) = db.save_attachment_as_artifact(author, attachment).unwrap();
        assert!(db.artifact_file(outsider, artifact, 1, "notes.md").is_err());
        assert!(
            db.set_artifact_workspace_visibility(author, artifact, Some(1), true)
                .unwrap()
        );
        assert!(db.artifact(outsider, artifact).unwrap().workspace_wide);
        assert_eq!(
            db.artifact_file(outsider, artifact, 1, "notes.md").unwrap(),
            b"Notes"
        );
        assert!(
            db.artifact_attachment_source(outsider, artifact)
                .unwrap()
                .is_none()
        );
        assert!(db.attachment_artifacts(outsider).unwrap().is_empty());
        assert!(db.delete_artifact(outsider, artifact, Some(1)).is_err());
        assert!(
            db.set_artifact_workspace_visibility(author, artifact, None, false)
                .is_err()
        );

        db.set_artifact_follow(outsider, artifact, true).unwrap();
        let feedback = |body| ArtifactFeedback {
            body,
            path: None,
            reply_to: None,
            lines: None,
            images: &[],
        };
        db.post_artifact_comment(author, artifact, None, feedback("@outside Check the notes"))
            .unwrap();
        assert_eq!(
            db.pending_agent_wakes(Some(outsider)).unwrap()[0].artifact,
            Some(artifact)
        );
        assert_eq!(db.unread_artifact_notices(outsider).unwrap().len(), 1);

        db.set_artifact_workspace_visibility(LOCAL_MEMBER_ID, artifact, Some(1), false)
            .unwrap();
        assert!(db.artifact_discussion(outsider, artifact).is_err());
        assert!(db.unread_artifact_notices(outsider).unwrap().is_empty());
        assert!(db.pending_agent_wakes(Some(outsider)).unwrap().is_empty());
        assert_eq!(
            db.artifact_discussion(author, artifact)
                .unwrap()
                .comments
                .len(),
            1
        );
        assert!(
            db.artifact_attachment_source(author, artifact)
                .unwrap()
                .is_some()
        );
        let files = [ArtifactFileData {
            path: "notes.md".into(),
            bytes: b"Edited".to_vec(),
        }];
        db.publish_artifact(
            author,
            ArtifactPublication {
                target: ArtifactTarget::Revise {
                    id: artifact,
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
        assert!(db.delete_artifact(author, artifact, Some(1)).is_err());
        db.delete_artifact(author, artifact, Some(2)).unwrap();
        assert!(db.artifact_versions(author, artifact).is_err());
        assert!(db.attachment_artifacts(author).unwrap().is_empty());
        let (replacement, created) = db.save_attachment_as_artifact(author, attachment).unwrap();
        assert!(created);
        assert_ne!(replacement, artifact);
        assert_eq!(
            db.artifact_file(author, replacement, 1, "notes.md")
                .unwrap(),
            b"Notes"
        );
    }
}
