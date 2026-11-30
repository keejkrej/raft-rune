use rusqlite::{Connection, OptionalExtension, Result, Transaction, TransactionBehavior, params};

use super::{
    Workspace,
    artifact_discussions::{validate_body, validate_feedback, validate_target},
    artifacts::{check_artifact_write, invalid},
};
use crate::artifacts::{
    ArtifactFeedback, ArtifactRange, ArtifactRangeKind, ArtifactReview, ArtifactReviewDraft,
    ArtifactReviewDraftComment, CommentImageUpload, MAX_REVIEW_COMMENTS, MAX_REVIEW_IMAGE_BYTES,
    MAX_REVIEW_IMAGES,
};

pub(super) const REVIEW_DRAFT_SCHEMA: &str = "
    CREATE TABLE artifact_review_drafts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        artifact_id INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        generation INTEGER NOT NULL DEFAULT 0,
        summary TEXT NOT NULL DEFAULT '',
        UNIQUE (member_id, artifact_id, revision),
        FOREIGN KEY (artifact_id, revision) REFERENCES artifact_versions(artifact_id, number) ON DELETE CASCADE
    );
    CREATE TABLE artifact_review_draft_comments (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        draft_id INTEGER NOT NULL REFERENCES artifact_review_drafts(id) ON DELETE CASCADE,
        body TEXT NOT NULL, path TEXT, reply_to INTEGER REFERENCES artifact_comments(id),
        first_line INTEGER, last_line INTEGER
    );
    CREATE INDEX artifact_review_draft_comments_by_draft ON artifact_review_draft_comments(draft_id, id);
    CREATE TABLE artifact_review_draft_images (
        comment_id INTEGER NOT NULL REFERENCES artifact_review_draft_comments(id) ON DELETE CASCADE,
        position INTEGER NOT NULL, name TEXT NOT NULL, bytes BLOB NOT NULL,
        PRIMARY KEY (comment_id, position)
    );";

#[cfg(test)]
pub(super) const REMOVE_REVIEW_DRAFT_SCHEMA: &str = "DROP TABLE artifact_review_draft_images;
    DROP TABLE artifact_review_draft_comments; DROP TABLE artifact_review_drafts;";

impl Workspace {
    pub fn artifact_review_draft(
        &self,
        member: i64,
        artifact: i64,
        revision: i64,
    ) -> Result<Option<ArtifactReviewDraft>> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, artifact)?;
        let current = read_draft(&tx, member, artifact, revision)?;
        tx.commit()?;
        Ok(current)
    }

    pub fn save_artifact_review_comment(
        &self,
        member: i64,
        id: i64,
        revision: i64,
        editing: Option<i64>,
        feedback: ArtifactFeedback<'_>,
    ) -> Result<()> {
        let body = validate_feedback(&feedback)?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let artifact = self.artifact(member, id)?;
        check_artifact_write(self, member, &artifact)?;
        validate_target(&tx, id, revision, feedback.path)?;
        if let Some(parent) = feedback.reply_to {
            let live: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM artifact_comments WHERE id = ?1 AND artifact_id = ?2 AND deleted_at IS NULL)",
                params![parent, id], |row| row.get(0),
            )?;
            if !live {
                return Err(invalid("The comment being replied to is unavailable."));
            }
        }
        let draft: i64 = tx.query_row(
            "INSERT INTO artifact_review_drafts(member_id, artifact_id, revision) VALUES (?1, ?2, ?3)
             ON CONFLICT(member_id, artifact_id, revision) DO UPDATE SET generation = generation + 1 RETURNING id",
            params![member, id, revision], |row| row.get(0),
        )?;
        let first = feedback.lines.map(|range| range.start);
        let last = feedback.lines.map(|range| range.end);
        let csv_rows = feedback
            .lines
            .is_some_and(|range| range.kind == ArtifactRangeKind::Rows);
        let pdf_page = feedback.lines.map_or(0, |range| range.kind.pdf_page());
        let comment = if let Some(comment) = editing {
            let changed = tx.execute(
                "UPDATE artifact_review_draft_comments SET body = ?3, path = ?4, reply_to = ?5, first_line = ?6, last_line = ?7, csv_rows = ?8, pdf_page = ?9
                 WHERE id = ?1 AND draft_id = ?2",
                params![comment, draft, body, feedback.path, feedback.reply_to, first, last, csv_rows, pdf_page],
            )?;
            if changed == 0 {
                return Err(stale());
            }
            tx.execute(
                "DELETE FROM artifact_review_draft_images WHERE comment_id = ?1",
                [comment],
            )?;
            comment
        } else {
            let count: usize = tx.query_row(
                "SELECT count(*) FROM artifact_review_draft_comments WHERE draft_id = ?1",
                [draft],
                |row| row.get(0),
            )?;
            if count >= MAX_REVIEW_COMMENTS {
                return Err(invalid("A review can hold up to 50 comments."));
            }
            tx.query_row(
                "INSERT INTO artifact_review_draft_comments(draft_id, body, path, reply_to, first_line, last_line, csv_rows, pdf_page)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
                params![draft, body, feedback.path, feedback.reply_to, first, last, csv_rows, pdf_page], |row| row.get(0),
            )?
        };
        let (image_count, image_bytes): (usize, usize) = tx.query_row(
            "SELECT count(*), coalesce(sum(length(i.bytes)), 0) FROM artifact_review_draft_images i
             JOIN artifact_review_draft_comments c ON c.id = i.comment_id WHERE c.draft_id = ?1",
            [draft],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if image_count + feedback.images.len() > MAX_REVIEW_IMAGES
            || image_bytes
                + feedback
                    .images
                    .iter()
                    .map(|image| image.bytes().len())
                    .sum::<usize>()
                > MAX_REVIEW_IMAGE_BYTES
        {
            return Err(invalid(
                "A review can attach up to 30 images totaling 64 MiB.",
            ));
        }
        for (position, image) in feedback.images.iter().enumerate() {
            tx.execute(
                "INSERT INTO artifact_review_draft_images VALUES (?1, ?2, ?3, ?4)",
                params![comment, position, image.name(), image.bytes()],
            )?;
        }
        tx.commit()
    }

    pub fn set_artifact_review_draft_summary(
        &self,
        member: i64,
        id: i64,
        token: (i64, i64),
        summary: &str,
    ) -> Result<i64> {
        validate_body(summary, true)?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        check_artifact_write(self, member, &self.artifact(member, id)?)?;
        let generation = tx.query_row(
            "UPDATE artifact_review_drafts SET generation = generation + (summary <> ?5), summary = ?5
             WHERE id = ?1 AND generation = ?2 AND member_id = ?3 AND artifact_id = ?4 RETURNING generation",
            params![token.0, token.1, member, id, summary], |row| row.get(0),
        ).optional()?.ok_or_else(stale)?;
        tx.commit()?;
        Ok(generation)
    }

    pub fn discard_artifact_review_draft(
        &self,
        member: i64,
        artifact: i64,
        token: (i64, i64),
        comment: Option<i64>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.artifact(member, artifact)?;
        if let Some(comment) = comment {
            let changed = tx.execute(
                "UPDATE artifact_review_drafts SET generation = generation + 1
                 WHERE id = ?1 AND generation = ?2 AND member_id = ?3 AND artifact_id = ?4",
                params![token.0, token.1, member, artifact],
            )?;
            if changed == 0
                || tx.execute(
                    "DELETE FROM artifact_review_draft_comments WHERE id = ?1 AND draft_id = ?2",
                    params![comment, token.0],
                )? == 0
            {
                return Err(stale());
            }
            tx.execute(
                "DELETE FROM artifact_review_drafts WHERE id = ?1 AND summary = '' AND NOT EXISTS (
                SELECT 1 FROM artifact_review_draft_comments WHERE draft_id = ?1)",
                [token.0],
            )?;
        } else {
            erase_draft(&tx, member, artifact, token)?;
        }
        tx.commit()
    }

    pub fn submit_artifact_review_draft(
        &self,
        member: i64,
        id: i64,
        revision: i64,
        token: (i64, i64),
    ) -> Result<i64> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        self.artifact(member, id)?;
        let draft = read_draft(&tx, member, id, revision)?
            .filter(|draft| draft.token() == token)
            .ok_or_else(stale)?;
        let comments = draft
            .comments
            .iter()
            .map(ArtifactReviewDraftComment::feedback)
            .collect::<Vec<_>>();
        let (review, _) = self.post_artifact_review_in(
            &tx,
            member,
            id,
            ArtifactReview {
                revision: Some(revision),
                summary: Some(&draft.summary),
                comments: &comments,
                request_key: None,
            },
        )?;
        erase_draft(&tx, member, id, token)?;
        tx.commit()?;
        Ok(review)
    }
}

fn erase_draft(db: &Connection, member: i64, artifact: i64, token: (i64, i64)) -> Result<()> {
    if db.execute("DELETE FROM artifact_review_drafts WHERE id = ?1 AND generation = ?2 AND member_id = ?3 AND artifact_id = ?4",
        params![token.0, token.1, member, artifact])? == 0 {
        return Err(stale());
    }
    Ok(())
}

fn stale() -> rusqlite::Error {
    invalid("The review draft changed. Reopen this revision to load the latest draft.")
}

fn read_draft(
    db: &Connection,
    member: i64,
    artifact: i64,
    revision: i64,
) -> Result<Option<ArtifactReviewDraft>> {
    let Some((id, generation, summary)) = db.query_row(
        "SELECT id, generation, summary FROM artifact_review_drafts WHERE member_id = ?1 AND artifact_id = ?2 AND revision = ?3",
        params![member, artifact, revision], |row| Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?)),
    ).optional()? else { return Ok(None) };
    let mut comments = db.prepare(
        "SELECT id, body, path, reply_to, first_line, last_line, csv_rows, pdf_page FROM artifact_review_draft_comments WHERE draft_id = ?1 ORDER BY id",
    )?.query_map([id], |row| {
        let kind = ArtifactRangeKind::from_storage(row.get(6)?, row.get(7)?);
        Ok(ArtifactReviewDraftComment {
            id: row.get(0)?, body: row.get(1)?, path: row.get(2)?, reply_to: row.get(3)?,
            lines: row.get::<_, Option<u32>>(4)?.zip(row.get::<_, Option<u32>>(5)?).map(|(start, end)| ArtifactRange { start, end, kind }),
            images: Vec::new(),
        })
    })?.collect::<Result<Vec<_>>>()?;
    let mut images = db.prepare("SELECT name, bytes FROM artifact_review_draft_images WHERE comment_id = ?1 ORDER BY position")?;
    for comment in &mut comments {
        let mut rows = images.query([comment.id])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            comment.images.push(
                CommentImageUpload::from_bytes(&name, row.get(1)?)
                    .map_err(|error| invalid(&error.to_string()))?,
            );
        }
    }
    Ok(Some(ArtifactReviewDraft {
        id,
        generation,
        summary,
        comments,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::LOCAL_MEMBER_ID as OWNER;
    use super::*;
    use crate::artifacts::{ArtifactFileData, ArtifactPublication, ArtifactTarget};

    #[test]
    fn review_drafts_survive_reopen_and_submit_as_one_review_or_leave_every_draft() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let reader = db.register_agent("reader", "Reader").unwrap();
        let files = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"First line\nSecond line".to_vec(),
        }];
        let (artifact, _) = db
            .publish_artifact(
                OWNER,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Report"),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &files,
                    delete: &[],
                },
            )
            .unwrap();
        let plain = |body, reply_to| ArtifactFeedback {
            body,
            path: None,
            reply_to,
            lines: None,
            images: &[],
        };
        let root = db
            .post_artifact_comment(OWNER, artifact, Some(1), plain("Initial comment", None))
            .unwrap();
        let line = ArtifactRange::parse("2").unwrap();
        db.save_artifact_review_comment(
            OWNER,
            artifact,
            1,
            None,
            ArtifactFeedback {
                body: "**Check** @reader",
                path: Some("report.md"),
                reply_to: None,
                lines: Some(line),
                images: &[],
            },
        )
        .unwrap();
        db.save_artifact_review_comment(OWNER, artifact, 1, None, plain("A reply", Some(root)))
            .unwrap();
        let initial = db
            .artifact_review_draft(OWNER, artifact, 1)
            .unwrap()
            .unwrap();
        db.set_artifact_review_draft_summary(OWNER, artifact, initial.token(), "**Review**")
            .unwrap();
        assert!(
            db.discard_artifact_review_draft(OWNER, artifact, initial.token(), None)
                .is_err()
        );
        assert!(
            db.artifact_review_draft(reader, artifact, 1)
                .unwrap()
                .is_none()
        );
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let pending = db
            .artifact_review_draft(OWNER, artifact, 1)
            .unwrap()
            .unwrap();
        assert_eq!(pending.summary, "**Review**");
        assert_eq!(pending.comments[0].lines, Some(line));
        assert_eq!(pending.comments[1].reply_to, Some(root));
        db.delete_artifact_comment(OWNER, artifact, root).unwrap();
        assert!(
            db.submit_artifact_review_draft(OWNER, artifact, 1, pending.token())
                .is_err()
        );
        let discussion = db.artifact_discussion(OWNER, artifact).unwrap();
        assert!(discussion.reviews.is_empty() && discussion.comments.is_empty());
        assert!(db.unread_artifact_notices(reader).unwrap().is_empty());
        assert_eq!(
            db.artifact_review_draft(OWNER, artifact, 1)
                .unwrap()
                .unwrap()
                .comments
                .len(),
            2
        );
        db.discard_artifact_review_draft(
            OWNER,
            artifact,
            pending.token(),
            Some(pending.comments[1].id),
        )
        .unwrap();
        db.save_artifact_review_comment(OWNER, artifact, 1, None, plain("Also @reader", None))
            .unwrap();
        let pending = db
            .artifact_review_draft(OWNER, artifact, 1)
            .unwrap()
            .unwrap();
        let review = db
            .submit_artifact_review_draft(OWNER, artifact, 1, pending.token())
            .unwrap();
        assert!(
            db.artifact_review_draft(OWNER, artifact, 1)
                .unwrap()
                .is_none()
        );
        assert!(
            db.submit_artifact_review_draft(OWNER, artifact, 1, pending.token())
                .is_err()
        );
        let discussion = db.artifact_discussion(OWNER, artifact).unwrap();
        assert_eq!(discussion.reviews[0].body, "**Review**");
        assert_eq!(discussion.comments.len(), 2);
        assert!(
            discussion
                .comments
                .iter()
                .all(|comment| comment.review == Some(review))
        );
        assert_eq!(
            discussion.comments[0].lines.as_ref().unwrap().quote,
            "Second line"
        );
        let notices = db.unread_artifact_notices(reader).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].review, Some(review));
    }
}
