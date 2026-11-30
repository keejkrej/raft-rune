use rusqlite::{Result, Transaction, TransactionBehavior, params};

use super::{Workspace, artifact_discussions::read_lines};
use crate::artifacts::{
    ArtifactCommentImage, ArtifactDiscussionHold, ArtifactFeedbackHold, ArtifactVersion,
    UnreadArtifactComment,
};

pub(super) const FEEDBACK_READ_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS artifact_feedback_reads (
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        comment_id INTEGER NOT NULL REFERENCES artifact_comments(id) ON DELETE CASCADE,
        PRIMARY KEY (member_id, comment_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS artifact_feedback_reads_by_comment ON artifact_feedback_reads(comment_id);";

const PAGE: usize = 5;

pub(super) const VERSION_READ_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS artifact_version_reads (
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        artifact_id INTEGER NOT NULL,
        version INTEGER NOT NULL,
        PRIMARY KEY (member_id, artifact_id, version),
        FOREIGN KEY (artifact_id, version) REFERENCES artifact_versions(artifact_id, number) ON DELETE CASCADE
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS artifact_version_reads_by_version ON artifact_version_reads(artifact_id, version);";

pub(super) fn discussion_hold(
    tx: &Transaction<'_>,
    member: i64,
    artifact: i64,
    paths: Option<&[&str]>,
) -> Result<Option<ArtifactDiscussionHold>> {
    let feedback = unread_feedback(tx, member, artifact, paths)?;
    let paths = paths.map(|paths| serde_json::json!(paths).to_string());
    let mut versions = tx.prepare(
        "SELECT v.number, v.entry, v.note, v.label, v.created_at, author.display_name
         FROM artifact_versions v JOIN members author ON author.id = v.author_id
         WHERE v.artifact_id = ?1 AND v.author_id != ?2
           AND NOT EXISTS (
             SELECT 1 FROM artifact_version_reads seen
             WHERE seen.member_id = ?2 AND seen.artifact_id = v.artifact_id AND seen.version = v.number
           )
           AND (?3 IS NULL OR EXISTS (
             SELECT 1 FROM json_each(?3) p
             LEFT JOIN artifact_files prior ON prior.artifact_id = v.artifact_id AND prior.version = v.number - 1 AND prior.path = p.value
             LEFT JOIN artifact_files current ON current.artifact_id = v.artifact_id AND current.version = v.number AND current.path = p.value
             LEFT JOIN artifact_blobs older ON older.id = prior.blob_id
             LEFT JOIN artifact_blobs newer ON newer.id = current.blob_id
             WHERE older.content IS NOT newer.content
           ))
         ORDER BY v.number LIMIT ?4",
    )?.query_map(params![artifact, member, paths, PAGE + 1], |row| {
        Ok(ArtifactVersion {
            number: row.get(0)?, entry: row.get(1)?, note: row.get(2)?,
            label: row.get(3)?, created_at: row.get(4)?, author: row.get(5)?,
        })
    })?.collect::<Result<Vec<_>>>()?;
    let more_versions = versions.len() > PAGE;
    versions.truncate(PAGE);
    if feedback.comments.is_empty() && versions.is_empty() {
        return Ok(None);
    }
    Ok(Some(ArtifactDiscussionHold {
        feedback,
        versions,
        more_versions,
    }))
}

pub(super) fn unread_feedback(
    tx: &Transaction<'_>,
    member: i64,
    artifact: i64,
    touched: Option<&[&str]>,
) -> Result<ArtifactFeedbackHold> {
    let paths = touched.map(|paths| serde_json::json!(paths).to_string());
    let mut comments = tx
        .prepare(
            "SELECT c.id, c.revision, author.display_name, c.path, c.body,
                    l.first_line, l.last_line, l.quote, l.csv_rows, l.pdf_page
             FROM artifact_comments c JOIN members author ON author.id = c.author_id
             LEFT JOIN artifact_comment_lines l ON l.comment_id = c.id
             WHERE c.artifact_id = ?1 AND c.author_id != ?2 AND c.deleted_at IS NULL
                 AND (?3 IS NULL OR c.path IS NULL OR c.path IN (SELECT value FROM json_each(?3)))
                 AND NOT EXISTS (
                     SELECT 1 FROM artifact_feedback_reads r WHERE r.member_id = ?2 AND r.comment_id = c.id
                 )
             ORDER BY c.id LIMIT ?4",
        )?
        .query_map(params![artifact, member, paths, PAGE + 1], |row| {
            Ok(UnreadArtifactComment {
                id: row.get(0)?,
                revision: row.get(1)?,
                author: row.get(2)?,
                path: row.get(3)?,
                body: row.get(4)?,
                lines: read_lines(row, 5)?,
                images: Vec::new(),
            })
        })?
        .collect::<Result<Vec<_>>>()?;
    let more = comments.len() > PAGE;
    comments.truncate(PAGE);
    let mut image_query = tx.prepare(
        "SELECT id, name, length(content) FROM artifact_comment_images
         WHERE comment_id = ?1 ORDER BY position",
    )?;
    for comment in &mut comments {
        comment.images = image_query
            .query_map([comment.id], |row| {
                Ok(ArtifactCommentImage {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    size: row.get(2)?,
                })
            })?
            .collect::<Result<_>>()?;
    }
    Ok(ArtifactFeedbackHold {
        artifact,
        comments,
        more,
    })
}

impl Workspace {
    pub fn mark_artifact_versions_read(
        &self,
        member: i64,
        artifact: i64,
        numbers: &[i64],
    ) -> Result<()> {
        if numbers.is_empty() {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.artifact(member, artifact)?;
        {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO artifact_version_reads(member_id, artifact_id, version)
                 SELECT ?1, artifact_id, number FROM artifact_versions
                 WHERE artifact_id = ?2 AND number = ?3 AND author_id != ?1",
            )?;
            for &number in numbers {
                insert.execute(params![member, artifact, number])?;
            }
        }
        tx.commit()
    }

    pub fn unread_artifact_changes(
        &self,
        member: i64,
        artifact: i64,
        revision: i64,
    ) -> Result<Option<ArtifactDiscussionHold>> {
        let tx = self.0.unchecked_transaction()?;
        if self.artifact(member, artifact)?.latest != revision {
            return Ok(None);
        }
        let changes = discussion_hold(&tx, member, artifact, None)?;
        tx.commit()?;
        Ok(changes)
    }

    pub fn mark_artifact_feedback_read(
        &self,
        member: i64,
        artifact: i64,
        comments: &[i64],
    ) -> Result<()> {
        if comments.is_empty() {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.artifact(member, artifact)?;
        {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO artifact_feedback_reads(member_id, comment_id)
                 SELECT ?1, id FROM artifact_comments
                 WHERE artifact_id = ?2 AND id = ?3 AND author_id != ?1 AND deleted_at IS NULL",
            )?;
            for &id in comments {
                insert.execute(params![member, artifact, id])?;
            }
        }
        tx.commit()
    }
}
