use std::collections::HashMap;

use rusqlite::{OptionalExtension, Result, Transaction, TransactionBehavior, params};

use super::artifact_activity::{FeedbackNotice, follow, notify};
use super::{
    LOCAL_MEMBER_ID, Workspace,
    artifacts::{check_artifact_write, invalid},
};
use crate::artifacts::{
    Artifact, ArtifactAnchor, ArtifactComment, ArtifactCommentImage, ArtifactDiscussion,
    ArtifactDiscussionOutcome, ArtifactFeedback, ArtifactRange, ArtifactRangeKind, ArtifactReview,
    ArtifactReviewSummary, MAX_COMMENT_CHARS, MAX_COMMENT_IMAGES, MAX_REVIEW_COMMENTS,
    MAX_REVIEW_IMAGE_BYTES, MAX_REVIEW_IMAGES, artifact_csv, artifact_text, is_csv_path,
};

pub(super) const DISCUSSION_SCHEMA: &str = "
    CREATE TABLE artifact_reviews (
        id INTEGER PRIMARY KEY,
        artifact_id INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        author_id INTEGER NOT NULL REFERENCES members(id),
        summary TEXT NOT NULL,
        request_key TEXT,
        request_payload TEXT,
        UNIQUE (artifact_id, author_id, request_key),
        FOREIGN KEY (artifact_id, revision) REFERENCES artifact_versions(artifact_id, number) ON DELETE CASCADE
    );
    CREATE INDEX artifact_reviews_by_artifact ON artifact_reviews(artifact_id, id);
    CREATE TABLE artifact_comments (
        id INTEGER PRIMARY KEY,
        artifact_id INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        author_id INTEGER NOT NULL REFERENCES members(id),
        body TEXT NOT NULL,
        path TEXT,
        reply_to INTEGER REFERENCES artifact_comments(id) ON DELETE CASCADE,
        thread_id INTEGER REFERENCES artifact_comments(id) ON DELETE CASCADE,
        review_id INTEGER REFERENCES artifact_reviews(id) ON DELETE CASCADE,
        resolved_by INTEGER REFERENCES members(id),
        FOREIGN KEY (artifact_id, revision) REFERENCES artifact_versions(artifact_id, number) ON DELETE CASCADE,
        FOREIGN KEY (artifact_id, revision, path) REFERENCES artifact_files(artifact_id, version, path) ON DELETE CASCADE,
        CHECK ((reply_to IS NULL) = (thread_id IS NULL)),
        CHECK (thread_id IS NULL OR resolved_by IS NULL)
    );
    CREATE INDEX artifact_comments_by_artifact ON artifact_comments(artifact_id, id);
    CREATE INDEX artifact_comments_by_thread ON artifact_comments(thread_id);
    CREATE INDEX artifact_comments_by_reply ON artifact_comments(reply_to);
    CREATE INDEX artifact_comments_by_review ON artifact_comments(review_id);
    PRAGMA user_version = 50;";

pub(super) const COMMENT_IMAGE_SCHEMA: &str = "
    CREATE TABLE artifact_comment_images (
        id INTEGER PRIMARY KEY,
        comment_id INTEGER NOT NULL REFERENCES artifact_comments(id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        content BLOB NOT NULL,
        UNIQUE (comment_id, position)
    );
    PRAGMA user_version = 51;";

pub(super) const COMMENT_LINE_SCHEMA: &str = "
    CREATE TABLE artifact_comment_lines (
        comment_id INTEGER PRIMARY KEY REFERENCES artifact_comments(id) ON DELETE CASCADE,
        first_line INTEGER NOT NULL CHECK(first_line > 0),
        last_line INTEGER NOT NULL CHECK(last_line >= first_line),
        quote TEXT NOT NULL
    );
    PRAGMA user_version = 56;";

pub(super) const COMMENT_MUTATION_SCHEMA: &str = "
    ALTER TABLE artifact_comments ADD COLUMN edited_at INTEGER;
    ALTER TABLE artifact_comments ADD COLUMN deleted_at INTEGER;";

#[cfg(test)]
pub(super) const REMOVE_COMMENT_MUTATIONS: &str =
    "ALTER TABLE artifact_comments DROP COLUMN edited_at;
    ALTER TABLE artifact_comments DROP COLUMN deleted_at;
    ALTER TABLE artifact_comment_lines DROP COLUMN pdf_page;
    ALTER TABLE artifact_comment_lines DROP COLUMN csv_rows;";

impl Workspace {
    pub fn artifact_discussion(&self, member: i64, id: i64) -> Result<ArtifactDiscussion> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let mut images = HashMap::<i64, Vec<ArtifactCommentImage>>::new();
        {
            let mut query = tx.prepare(
                "SELECT i.comment_id, i.id, i.name, length(i.content)
                 FROM artifact_comment_images i JOIN artifact_comments c ON c.id = i.comment_id
                 WHERE c.artifact_id = ?1 ORDER BY i.comment_id, i.position",
            )?;
            let mut rows = query.query([id])?;
            while let Some(row) = rows.next()? {
                images
                    .entry(row.get(0)?)
                    .or_default()
                    .push(ArtifactCommentImage {
                        id: row.get(1)?,
                        name: row.get(2)?,
                        size: row.get(3)?,
                    });
            }
        }
        let comments = tx
            .prepare(
                "WITH RECURSIVE visible(id) AS (
                    SELECT id FROM artifact_comments WHERE artifact_id = ?1 AND deleted_at IS NULL
                    UNION
                    SELECT c.reply_to FROM artifact_comments c JOIN visible v ON v.id = c.id
                    WHERE c.reply_to IS NOT NULL
                 )
                 SELECT c.id, coalesce(c.thread_id, c.id), c.reply_to, c.review_id, c.revision,
                 author.display_name, c.body, c.path, resolver.display_name, l.first_line, l.last_line, l.quote, l.csv_rows, l.pdf_page,
                 c.author_id, c.edited_at IS NOT NULL, c.deleted_at IS NOT NULL,
                 c.author_id != ?2 AND c.deleted_at IS NULL AND NOT EXISTS (
                     SELECT 1 FROM artifact_feedback_reads r WHERE r.member_id = ?2 AND r.comment_id = c.id
                 )
             FROM artifact_comments c JOIN members author ON author.id = c.author_id
             LEFT JOIN members resolver ON resolver.id = c.resolved_by
             LEFT JOIN artifact_comment_lines l ON l.comment_id = c.id
             JOIN visible v ON v.id = c.id WHERE c.artifact_id = ?1 ORDER BY c.id",
            )?
            .query_map(params![id, member], |row| {
                Ok(ArtifactComment {
                    id: row.get(0)?,
                    thread: row.get(1)?,
                    reply_to: row.get(2)?,
                    review: row.get(3)?,
                    revision: row.get(4)?,
                    author: row.get(5)?,
                    author_id: row.get(14)?, edited: row.get(15)?, deleted: row.get(16)?,
                    unread: row.get(17)?,
                    body: row.get(6)?,
                    path: row.get(7)?,
                    resolved_by: row.get(8)?,
                    lines: read_lines(row, 9)?,
                    images: images.remove(&row.get::<_, i64>(0)?).unwrap_or_default(),
                })
            })?
            .collect::<Result<_>>()?;
        let reviews = tx
            .prepare(
                "SELECT r.id, r.revision, m.display_name, r.summary FROM artifact_reviews r
             JOIN members m ON m.id = r.author_id WHERE r.artifact_id = ?1 ORDER BY r.id",
            )?
            .query_map([id], |row| {
                Ok(ArtifactReviewSummary {
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    author: row.get(2)?,
                    body: row.get(3)?,
                })
            })?
            .collect::<Result<_>>()?;
        tx.commit()?;
        Ok(ArtifactDiscussion { comments, reviews })
    }

    pub fn edit_artifact_comment(
        &self,
        member: i64,
        id: i64,
        comment: i64,
        original: &str,
        body: &str,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let artifact = self.artifact(member, id)?;
        check_artifact_write(self, member, &artifact)?;
        let (current, revision, has_images): (String, i64, bool) = tx.query_row(
            "SELECT c.body, c.revision, EXISTS(SELECT 1 FROM artifact_comment_images WHERE comment_id = c.id)
             FROM artifact_comments c WHERE c.id = ?1 AND c.artifact_id = ?2
               AND c.author_id = ?3 AND c.deleted_at IS NULL AND ?3 = ?4",
            params![comment, id, member, LOCAL_MEMBER_ID], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if current != original {
            return Ok(false);
        }
        let body = validate_body(body, has_images)?;
        if current != body {
            tx.execute(
                "UPDATE artifact_comments SET body = ?2, edited_at = unixepoch() WHERE id = ?1",
                params![comment, body],
            )?;
            notify(
                &tx,
                FeedbackNotice {
                    author: member,
                    artifact: &artifact,
                    revision,
                    comment: Some(comment),
                    review: None,
                    bodies: vec![body],
                    replies_to: vec![],
                    resolved: false,
                    previous_body: Some(&current),
                },
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn delete_artifact_comment(&self, member: i64, id: i64, comment: i64) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let artifact = self.artifact(member, id)?;
        check_artifact_write(self, member, &artifact)?;
        let changed = tx.execute(
            "UPDATE artifact_comments SET body = '', deleted_at = unixepoch()
             WHERE id = ?1 AND artifact_id = ?2 AND author_id = ?3 AND deleted_at IS NULL AND ?3 = ?4",
            params![comment, id, member, LOCAL_MEMBER_ID],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "DELETE FROM artifact_comment_images WHERE comment_id = ?1",
            [comment],
        )?;
        tx.execute(
            "DELETE FROM artifact_notices WHERE comment_id = ?1",
            [comment],
        )?;
        tx.commit()
    }

    pub fn artifact_comment_image(&self, member: i64, id: i64, image: i64) -> Result<Vec<u8>> {
        let tx = self.0.unchecked_transaction()?;
        self.artifact(member, id)?;
        let data = tx.query_row(
            "SELECT i.content FROM artifact_comment_images i JOIN artifact_comments c ON c.id = i.comment_id
             WHERE c.artifact_id = ?1 AND i.id = ?2",
            params![id, image],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(data)
    }

    pub fn post_artifact_comment(
        &self,
        member: i64,
        id: i64,
        revision: Option<i64>,
        feedback: ArtifactFeedback<'_>,
    ) -> Result<i64> {
        written(self.write_artifact_comment(member, id, revision, feedback, false)?)
    }

    pub fn post_artifact_comment_checked(
        &self,
        member: i64,
        id: i64,
        revision: Option<i64>,
        feedback: ArtifactFeedback<'_>,
    ) -> Result<ArtifactDiscussionOutcome<i64>> {
        self.write_artifact_comment(member, id, revision, feedback, member != LOCAL_MEMBER_ID)
    }

    fn write_artifact_comment(
        &self,
        member: i64,
        id: i64,
        revision: Option<i64>,
        feedback: ArtifactFeedback<'_>,
        check_unread: bool,
    ) -> Result<ArtifactDiscussionOutcome<i64>> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let artifact = self.artifact(member, id)?;
        check_artifact_write(self, member, &artifact)?;
        let (comment, revision) =
            insert_comment(&tx, member, &artifact, revision, &feedback, None)?;
        follow(&tx, member, id)?;
        notify(
            &tx,
            FeedbackNotice {
                author: member,
                artifact: &artifact,
                revision,
                comment: Some(comment),
                review: None,
                bodies: vec![feedback.body],
                replies_to: feedback.reply_to.into_iter().collect(),
                resolved: false,
                previous_body: None,
            },
        )?;
        let scope = check_unread
            .then(|| {
                tx.query_row(
                    "SELECT path FROM artifact_comments WHERE id = ?1",
                    [comment],
                    |row| row.get::<_, Option<String>>(0),
                )
                .map(|path| vec![path])
            })
            .transpose()?;
        complete_discussion_write(tx, member, id, comment, scope)
    }

    pub fn post_artifact_review(
        &self,
        member: i64,
        id: i64,
        review: ArtifactReview<'_>,
    ) -> Result<i64> {
        written(self.write_artifact_review(member, id, review, false)?)
    }

    pub fn post_artifact_review_checked(
        &self,
        member: i64,
        id: i64,
        review: ArtifactReview<'_>,
    ) -> Result<ArtifactDiscussionOutcome<i64>> {
        self.write_artifact_review(member, id, review, member != LOCAL_MEMBER_ID)
    }

    fn write_artifact_review(
        &self,
        member: i64,
        id: i64,
        review: ArtifactReview<'_>,
        check_unread: bool,
    ) -> Result<ArtifactDiscussionOutcome<i64>> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let (review, replayed) = self.post_artifact_review_in(&tx, member, id, review)?;
        let scope = if check_unread && !replayed {
            Some(
                tx.prepare("SELECT DISTINCT path FROM artifact_comments WHERE review_id = ?1")?
                    .query_map([review], |row| row.get::<_, Option<String>>(0))?
                    .collect::<Result<Vec<_>>>()?,
            )
        } else {
            None
        };
        complete_discussion_write(tx, member, id, review, scope)
    }

    pub(super) fn post_artifact_review_in(
        &self,
        tx: &Transaction<'_>,
        member: i64,
        id: i64,
        review: ArtifactReview<'_>,
    ) -> Result<(i64, bool)> {
        if !(1..=MAX_REVIEW_COMMENTS).contains(&review.comments.len()) {
            return Err(invalid("A review must contain 1 to 50 comments."));
        }
        let summary = review
            .summary
            .map_or(Ok(""), |text| validate_body(text, true))?;
        if review.request_key.is_some_and(|key| {
            key.is_empty()
                || key.len() > 128
                || key.chars().any(|c| c.is_control() || c.is_whitespace())
        }) {
            return Err(invalid(
                "Use an idempotency key of 1 to 128 bytes without whitespace.",
            ));
        }
        let mut image_count = 0;
        let mut image_bytes = 0;
        for comment in review.comments {
            validate_feedback(comment)?;
            image_count += comment.images.len();
            image_bytes += comment
                .images
                .iter()
                .map(|image| image.bytes().len())
                .sum::<usize>();
            if image_count > MAX_REVIEW_IMAGES || image_bytes > MAX_REVIEW_IMAGE_BYTES {
                return Err(invalid(
                    "A review can attach up to 30 images totaling 64 MiB.",
                ));
            }
            if comment
                .path
                .is_some_and(|path| !crate::artifacts::valid_path(path))
            {
                return Err(invalid("Invalid artifact comment path."));
            }
        }
        let payload = review
            .request_key
            .map(|_| serde_json::to_string(&review))
            .transpose()
            .map_err(|error| invalid(&error.to_string()))?;
        let artifact = self.artifact(member, id)?;
        if let Some(key) = review.request_key {
            let existing = tx
                .query_row(
                    "SELECT id, request_payload FROM artifact_reviews
                 WHERE artifact_id = ?1 AND author_id = ?2 AND request_key = ?3",
                    params![id, member, key],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            if let Some((id, saved)) = existing {
                if saved != payload {
                    return Err(invalid(
                        "This idempotency key was already used for a different review.",
                    ));
                }
                return Ok((id, true));
            }
        }
        check_artifact_write(self, member, &artifact)?;
        let revision = review.revision.unwrap_or(artifact.latest);
        validate_target(tx, id, revision, None)?;
        let review_id = tx.query_row(
            "INSERT INTO artifact_reviews(artifact_id, revision, author_id, summary, request_key, request_payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
            params![id, revision, member, summary, review.request_key, payload],
            |row| row.get::<_, i64>(0),
        )?;
        for (index, feedback) in review.comments.iter().enumerate() {
            insert_comment(
                tx,
                member,
                &artifact,
                Some(revision),
                feedback,
                Some(review_id),
            )
            .map_err(|error| match error {
                rusqlite::Error::InvalidParameterName(message) => {
                    invalid(&format!("Comment {}: {message}", index + 1))
                }
                error => error,
            })?;
        }
        follow(tx, member, id)?;
        notify(
            tx,
            FeedbackNotice {
                author: member,
                artifact: &artifact,
                revision,
                comment: None,
                review: Some(review_id),
                bodies: review
                    .summary
                    .into_iter()
                    .chain(review.comments.iter().map(|feedback| feedback.body))
                    .collect(),
                replies_to: review
                    .comments
                    .iter()
                    .filter_map(|feedback| feedback.reply_to)
                    .collect(),
                resolved: false,
                previous_body: None,
            },
        )?;
        Ok((review_id, false))
    }

    pub fn set_artifact_thread_resolved(
        &self,
        member: i64,
        id: i64,
        thread: i64,
        resolved: bool,
        note: Option<&str>,
    ) -> Result<()> {
        written(self.write_artifact_resolution(member, id, thread, resolved, note, false)?)
    }

    pub fn set_artifact_thread_resolved_checked(
        &self,
        member: i64,
        id: i64,
        thread: i64,
        resolved: bool,
        note: Option<&str>,
    ) -> Result<ArtifactDiscussionOutcome<()>> {
        self.write_artifact_resolution(
            member,
            id,
            thread,
            resolved,
            note,
            member != LOCAL_MEMBER_ID,
        )
    }

    fn write_artifact_resolution(
        &self,
        member: i64,
        id: i64,
        thread: i64,
        resolved: bool,
        note: Option<&str>,
        check_unread: bool,
    ) -> Result<ArtifactDiscussionOutcome<()>> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let artifact = self.artifact(member, id)?;
        check_artifact_write(self, member, &artifact)?;
        let (author, creator, current, revision, path) = tx.query_row(
            "SELECT c.author_id, v.author_id, c.resolved_by, c.revision, c.path
             FROM artifact_comments c JOIN artifact_versions v ON v.artifact_id = c.artifact_id AND v.number = 1
             WHERE c.artifact_id = ?1 AND c.id = ?2 AND c.thread_id IS NULL AND c.deleted_at IS NULL",
            params![id, thread],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<i64>>(2)?, row.get::<_, i64>(3)?, row.get::<_, Option<String>>(4)?)),
        ).optional()?.ok_or_else(|| invalid("Use the first comment in this artifact's thread."))?;
        if ![LOCAL_MEMBER_ID, author, creator].contains(&member) {
            return Err(invalid(
                "Only the comment author, artifact creator, or workspace owner can change the thread status.",
            ));
        }
        if current.is_some() == resolved {
            return Ok(ArtifactDiscussionOutcome::Written(()));
        }
        if let Some(note) = note {
            if !resolved {
                return Err(invalid(
                    "Resolution notes are available when resolving a thread.",
                ));
            }
            insert_comment(
                &tx,
                member,
                &artifact,
                None,
                &ArtifactFeedback {
                    body: note,
                    path: None,
                    reply_to: Some(thread),
                    lines: None,
                    images: &[],
                },
                None,
            )?;
        }
        tx.execute(
            "UPDATE artifact_comments SET resolved_by = ?2 WHERE id = ?1",
            params![thread, resolved.then_some(member)],
        )?;
        if resolved {
            notify(
                &tx,
                FeedbackNotice {
                    author: member,
                    artifact: &artifact,
                    revision,
                    comment: Some(thread),
                    review: None,
                    bodies: note.into_iter().collect(),
                    replies_to: vec![thread],
                    resolved: true,
                    previous_body: None,
                },
            )?;
        }
        complete_discussion_write(tx, member, id, (), check_unread.then(|| vec![path]))
    }
}

fn complete_discussion_write<T>(
    tx: Transaction<'_>,
    member: i64,
    artifact: i64,
    value: T,
    scope: Option<Vec<Option<String>>>,
) -> Result<ArtifactDiscussionOutcome<T>> {
    if let Some(scope) = scope {
        let paths = scope
            .iter()
            .map(Option::as_deref)
            .collect::<Option<Vec<_>>>();
        if let Some(hold) = super::artifact_feedback_reads::discussion_hold(
            &tx,
            member,
            artifact,
            paths.as_deref(),
        )? {
            tx.rollback()?;
            return Ok(ArtifactDiscussionOutcome::Held(hold));
        }
    }
    tx.commit()?;
    Ok(ArtifactDiscussionOutcome::Written(value))
}

fn written<T>(outcome: ArtifactDiscussionOutcome<T>) -> Result<T> {
    match outcome {
        ArtifactDiscussionOutcome::Written(value) => Ok(value),
        ArtifactDiscussionOutcome::Held(_) => Err(invalid(
            "UNSEEN_CHANGES. Review unread artifact feedback and versions before retrying.",
        )),
    }
}

fn insert_comment(
    tx: &Transaction<'_>,
    member: i64,
    artifact: &Artifact,
    revision: Option<i64>,
    feedback: &ArtifactFeedback<'_>,
    review: Option<i64>,
) -> Result<(i64, i64)> {
    let body = validate_feedback(feedback)?;
    let (parent_version, parent_path, thread, parent_lines) = if let Some(parent) =
        feedback.reply_to
    {
        let (revision, path, thread, lines) = tx
            .query_row(
                "SELECT c.revision, c.path, coalesce(c.thread_id, c.id), l.first_line, l.last_line, l.quote, l.csv_rows, l.pdf_page
                 FROM artifact_comments c LEFT JOIN artifact_comment_lines l ON l.comment_id = c.id
                 WHERE c.artifact_id = ?1 AND c.id = ?2 AND c.deleted_at IS NULL",
                params![artifact.id, parent],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, i64>(2)?, read_lines(row, 3)?)),
            )
            .optional()?
            .ok_or_else(|| invalid("The comment being replied to is not in this artifact."))?;
        (Some(revision), path, Some(thread), lines)
    } else {
        (None, None, None, None)
    };
    let revision = revision.or(parent_version).unwrap_or(artifact.latest);
    let path = feedback.path.or(parent_path.as_deref());
    validate_target(tx, artifact.id, revision, path)?;
    let anchor = match feedback.lines {
        Some(range) => {
            let file = path.ok_or_else(|| invalid("Choose a file for this comment range."))?;
            Some(file_anchor(tx, artifact.id, revision, file, range)?)
        }
        None if parent_version == Some(revision) && path == parent_path.as_deref() => parent_lines,
        None => None,
    };
    let id = tx.query_row(
        "INSERT INTO artifact_comments(artifact_id,revision,author_id,body,path,reply_to,thread_id,review_id)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8) RETURNING id",
        params![artifact.id, revision, member, body, path, feedback.reply_to, thread, review],
        |row| row.get(0),
    )?;
    if let Some(anchor) = anchor {
        tx.execute(
            "INSERT INTO artifact_comment_lines(comment_id, first_line, last_line, quote, csv_rows, pdf_page) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, anchor.range.start, anchor.range.end, anchor.quote, anchor.range.kind == ArtifactRangeKind::Rows, anchor.range.kind.pdf_page()],
        )?;
    }
    for (position, image) in feedback.images.iter().enumerate() {
        tx.execute(
            "INSERT INTO artifact_comment_images(comment_id, position, name, content) VALUES(?1,?2,?3,?4)",
            params![id, position, image.name(), image.bytes()],
        )?;
    }
    if let Some(thread) = thread {
        tx.execute("UPDATE artifact_comments SET resolved_by = NULL WHERE id = ?1 AND resolved_by IS NOT NULL", [thread])?;
    }
    Ok((id, revision))
}

pub(super) fn read_lines(row: &rusqlite::Row<'_>, col: usize) -> Result<Option<ArtifactAnchor>> {
    match row.get(col)? {
        Some(start) => Ok(Some(ArtifactAnchor {
            range: ArtifactRange {
                start,
                end: row.get(col + 1)?,
                kind: ArtifactRangeKind::from_storage(row.get(col + 3)?, row.get(col + 4)?),
            },
            quote: row.get(col + 2)?,
        })),
        None => Ok(None),
    }
}

fn file_anchor(
    tx: &Transaction<'_>,
    artifact: i64,
    revision: i64,
    path: &str,
    range: ArtifactRange,
) -> Result<ArtifactAnchor> {
    if range.start == 0 || range.start > range.end {
        return Err(invalid("Enter a positive number or ascending range."));
    }
    let bytes: Vec<u8> = tx.query_row(
        "SELECT b.content FROM artifact_files f JOIN artifact_blobs b ON b.id = f.blob_id
         WHERE f.artifact_id = ?1 AND f.version = ?2 AND f.path = ?3",
        params![artifact, revision, path],
        |row| row.get(0),
    )?;
    let selected = (range.start as usize - 1)..range.end as usize;
    let mut excerpt = String::new();
    let mut last = 0;
    let mut budget = 400;
    let mut truncated = false;
    let mut append = |offset: usize, line: &str| {
        last = offset + 1;
        if budget == 0 {
            truncated = true;
            return;
        }
        if offset + 1 > range.start as usize {
            excerpt.push('\n');
            budget -= 1;
        }
        let mut chars = line.chars();
        for ch in chars.by_ref().take(budget) {
            excerpt.push(ch);
            budget -= 1;
        }
        truncated |= chars.next().is_some();
    };
    match range.kind {
        ArtifactRangeKind::Lines => {
            let text = artifact_text(&bytes)
                .ok_or_else(|| invalid("Line comments require a plain text file."))?;
            for (offset, line) in text
                .lines()
                .enumerate()
                .take(selected.end)
                .skip(selected.start)
            {
                append(offset, line);
            }
        }
        ArtifactRangeKind::Rows => {
            if !is_csv_path(path) {
                return Err(invalid("Row comments require a CSV file."));
            }
            for (offset, record) in artifact_csv(&bytes)
                .records()
                .enumerate()
                .take(selected.end)
                .skip(selected.start)
            {
                let row = record.map_err(|error| {
                    invalid(&format!("Could not read CSV row {}. {error}", offset + 1))
                })?;
                let text = row
                    .iter()
                    .map(|cell| cell.replace("\r\n", " ⏎ ").replace(['\r', '\n'], " ⏎ "))
                    .collect::<Vec<_>>()
                    .join(", ");
                append(offset, &text);
            }
        }
        ArtifactRangeKind::PdfText { page } => {
            let quote = crate::pdf_text::excerpt(bytes, page, range.start, range.end)
                .ok_or_else(|| invalid("The selected text is unavailable on this PDF page."))?;
            return Ok(ArtifactAnchor { range, quote });
        }
    }
    if last != range.end as usize {
        return Err(invalid(&format!(
            "The selected {} are outside this file.",
            range.kind.name(true)
        )));
    }
    if truncated {
        excerpt.push('…');
    }
    Ok(ArtifactAnchor {
        range,
        quote: excerpt,
    })
}

pub(super) fn validate_feedback<'a>(feedback: &ArtifactFeedback<'a>) -> Result<&'a str> {
    if feedback.images.len() > MAX_COMMENT_IMAGES {
        return Err(invalid("A comment can attach up to four images."));
    }
    validate_body(feedback.body, !feedback.images.is_empty())
}

pub(super) fn validate_body(body: &str, allow_empty: bool) -> Result<&str> {
    let body = body.trim();
    if (!allow_empty && body.is_empty())
        || body.chars().count() > MAX_COMMENT_CHARS
        || body
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(invalid(
            "Feedback must be plain text of at most 8000 characters. Comments cannot be empty.",
        ));
    }
    Ok(body)
}

pub(super) fn validate_target(
    tx: &Transaction<'_>,
    id: i64,
    revision: i64,
    path: Option<&str>,
) -> Result<()> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM artifact_versions v WHERE v.artifact_id = ?1 AND v.number = ?2
            AND (?3 IS NULL OR EXISTS(SELECT 1 FROM artifact_files f
                WHERE f.artifact_id = v.artifact_id AND f.version = v.number AND f.path = ?3)))",
        params![id, revision, path],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(invalid(
            "The selected revision or file does not exist in this artifact.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{ArtifactFileData, ArtifactPublication, ArtifactTarget};

    #[test]
    fn line_comments_validate_source_text_and_pin_replies_to_the_revision() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let files = [
            ArtifactFileData {
                path: "notes.md".into(),
                bytes: b"First\r\nSecond\r\nThird\r\n".to_vec(),
            },
            ArtifactFileData {
                path: "binary.bin".into(),
                bytes: vec![0, 255, 128],
            },
        ];
        let publication = |target, files| ArtifactPublication {
            target,
            title: Some("Notes"),
            description: None,
            entry: Some("notes.md"),
            note: "",
            label: "",
            files,
            delete: &[],
        };
        let (artifact, _) = db
            .publish_artifact(
                LOCAL_MEMBER_ID,
                publication(ArtifactTarget::Create(channel), &files),
            )
            .unwrap();
        let comment = |path, lines| ArtifactFeedback {
            body: "Check this",
            path,
            reply_to: None,
            lines: Some(lines),
            images: &[],
        };
        let range = ArtifactRange::parse("2-3").unwrap();
        assert!(
            db.post_artifact_comment(LOCAL_MEMBER_ID, artifact, None, comment(None, range))
                .is_err()
        );
        assert!(
            db.post_artifact_comment(
                LOCAL_MEMBER_ID,
                artifact,
                None,
                comment(Some("binary.bin"), range)
            )
            .is_err()
        );
        let invalid = ArtifactRange::parse("3-4").unwrap();
        assert!(
            db.post_artifact_comment(
                LOCAL_MEMBER_ID,
                artifact,
                None,
                comment(Some("notes.md"), invalid)
            )
            .is_err()
        );
        let root = db
            .post_artifact_comment(
                LOCAL_MEMBER_ID,
                artifact,
                None,
                comment(Some("notes.md"), range),
            )
            .unwrap();
        let revised = [ArtifactFileData {
            path: "notes.md".into(),
            bytes: b"Only one line".to_vec(),
        }];
        db.publish_artifact(
            LOCAL_MEMBER_ID,
            publication(
                ArtifactTarget::Revise {
                    id: artifact,
                    base: 1,
                },
                &revised,
            ),
        )
        .unwrap();
        let reply = || ArtifactFeedback {
            body: "Checked",
            path: None,
            reply_to: Some(root),
            lines: None,
            images: &[],
        };
        db.post_artifact_comment(LOCAL_MEMBER_ID, artifact, None, reply())
            .unwrap();
        db.post_artifact_comment(LOCAL_MEMBER_ID, artifact, Some(2), reply())
            .unwrap();
        let comments = db
            .artifact_discussion(LOCAL_MEMBER_ID, artifact)
            .unwrap()
            .comments;
        assert_eq!(comments.len(), 3);
        for comment in &comments[..2] {
            assert_eq!(comment.revision, 1);
            let anchor = comment.lines.as_ref().unwrap();
            assert_eq!(anchor.range, range);
            assert_eq!(anchor.quote, "Second\nThird");
        }
        assert_eq!(comments[2].revision, 2);
        assert!(comments[2].lines.is_none());
    }

    #[test]
    fn comment_edits_notify_only_new_mentions_and_deletion_preserves_live_replies() {
        use crate::artifacts::CommentImageUpload;
        use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let reader = db.register_agent("reader", "Reader").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        let files = [ArtifactFileData {
            path: "readme.md".into(),
            bytes: b"Report".to_vec(),
        }];
        let (artifact, _) = db
            .publish_artifact(
                LOCAL_MEMBER_ID,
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
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb([255, 0, 0])))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let images = [CommentImageUpload::from_bytes("preview.png", png.into_inner()).unwrap()];
        let original = "Draft for @reader";
        let root = db
            .post_artifact_comment(
                LOCAL_MEMBER_ID,
                artifact,
                Some(1),
                ArtifactFeedback {
                    body: original,
                    path: Some("readme.md"),
                    reply_to: None,
                    lines: None,
                    images: &images,
                },
            )
            .unwrap();
        assert_eq!(db.unread_artifact_notices(reader).unwrap().len(), 1);
        assert!(
            db.edit_artifact_comment(reader, artifact, root, original, "Unauthorized")
                .is_err()
        );
        assert!(
            !db.edit_artifact_comment(LOCAL_MEMBER_ID, artifact, root, "Old revision", "Stale")
                .unwrap()
        );
        let updated = "**Updated** for @reader and @reviewer";
        assert!(
            db.edit_artifact_comment(LOCAL_MEMBER_ID, artifact, root, original, updated)
                .unwrap()
        );
        assert_eq!(db.unread_artifact_notices(reader).unwrap().len(), 1);
        assert_eq!(db.unread_artifact_notices(reviewer).unwrap().len(), 1);
        let discussion = db.artifact_discussion(LOCAL_MEMBER_ID, artifact).unwrap();
        assert!(discussion.comments[0].edited);
        assert_eq!(discussion.comments[0].body, updated);
        let image = discussion.comments[0].images[0].id;
        assert!(
            db.artifact_comment_image(LOCAL_MEMBER_ID, artifact, image)
                .is_ok()
        );
        let reply = || ArtifactFeedback {
            body: "A reply",
            path: None,
            reply_to: Some(root),
            lines: None,
            images: &[],
        };
        let agent_comment = db
            .post_artifact_comment(reader, artifact, None, reply())
            .unwrap();
        assert!(
            db.delete_artifact_comment(LOCAL_MEMBER_ID, artifact, agent_comment)
                .is_err()
        );
        let owner_comment = db
            .post_artifact_comment(LOCAL_MEMBER_ID, artifact, None, reply())
            .unwrap();
        db.delete_artifact_comment(LOCAL_MEMBER_ID, artifact, owner_comment)
            .unwrap();
        db.delete_artifact_comment(LOCAL_MEMBER_ID, artifact, root)
            .unwrap();
        assert!(
            db.artifact_comment_image(LOCAL_MEMBER_ID, artifact, image)
                .is_err()
        );
        assert!(
            db.post_artifact_comment(reader, artifact, None, reply())
                .is_err()
        );
        let comments = db
            .artifact_discussion(LOCAL_MEMBER_ID, artifact)
            .unwrap()
            .comments;
        assert_eq!(comments.len(), 2);
        assert!(comments[0].deleted && comments[0].body.is_empty());
        assert_eq!(comments[1].reply_to, Some(root));
        assert_eq!(comments[1].body, "A reply");
        assert!(
            db.unread_artifact_notices(reader)
                .unwrap()
                .iter()
                .all(|notice| notice.comment != Some(root))
        );
    }

    #[test]
    fn review_images_are_transactional_and_bound_to_the_artifact() {
        use crate::artifacts::CommentImageUpload;
        use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
        let make_image = |value| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb([value, 0, 0])))
                .write_to(&mut bytes, ImageFormat::Png)
                .unwrap();
            CommentImageUpload::from_bytes("example.txt", bytes.into_inner()).unwrap()
        };
        assert!(
            CommentImageUpload::from_bytes("broken.png", b"\x89PNG\r\n\x1a\n".to_vec()).is_err()
        );
        let db = Workspace::open(":memory:").unwrap();
        let reader = db.register_agent("reader", "Reader").unwrap();
        let outsider = db.register_agent("visitor", "Visitor").unwrap();
        let channel = db.open_direct_conversation(reader).unwrap();
        let files = [ArtifactFileData {
            path: "readme.md".into(),
            bytes: b"Draft".to_vec(),
        }];
        let publish = || ArtifactPublication {
            target: ArtifactTarget::Create(channel),
            title: Some("Draft report"),
            description: None,
            entry: None,
            note: "",
            label: "",
            files: &files,
            delete: &[],
        };
        let (artifact, _) = db.publish_artifact(reader, publish()).unwrap();
        let (other, _) = db.publish_artifact(reader, publish()).unwrap();
        let initial = [make_image(1)];
        let invalid = [
            ArtifactFeedback {
                body: "",
                path: Some("readme.md"),
                reply_to: None,
                lines: None,
                images: &initial,
            },
            ArtifactFeedback {
                body: "Second comment",
                path: Some("missing.md"),
                reply_to: None,
                lines: None,
                images: &[],
            },
        ];
        let review = |comments| ArtifactReview {
            revision: Some(1),
            summary: None,
            comments,
            request_key: Some("image-review"),
        };
        assert!(
            db.post_artifact_review(reader, artifact, review(&invalid))
                .is_err()
        );
        assert!(
            db.artifact_discussion(reader, artifact)
                .unwrap()
                .comments
                .is_empty()
        );
        let saved = db
            .post_artifact_review(reader, artifact, review(&invalid[..1]))
            .unwrap();
        assert_eq!(
            saved,
            db.post_artifact_review(reader, artifact, review(&invalid[..1]))
                .unwrap()
        );
        let updated = [make_image(2)];
        let changed = [ArtifactFeedback {
            body: "",
            path: Some("readme.md"),
            reply_to: None,
            lines: None,
            images: &updated,
        }];
        assert!(
            db.post_artifact_review(reader, artifact, review(&changed))
                .is_err()
        );
        let discussion = db.artifact_discussion(reader, artifact).unwrap();
        let image = &discussion.comments[0].images[0];
        assert_eq!(image.name, "example.png");
        assert_eq!(
            db.artifact_comment_image(reader, artifact, image.id)
                .unwrap(),
            initial[0].bytes()
        );
        assert!(db.artifact_comment_image(reader, other, image.id).is_err());
        assert!(
            db.artifact_comment_image(outsider, artifact, image.id)
                .is_err()
        );
    }

    #[test]
    fn comments_keep_their_revision_and_review_writes_are_atomic() {
        let db = Workspace::open(":memory:").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        let outsider = db.register_agent("outsider", "Outsider").unwrap();
        let channel = db.open_direct_conversation(reviewer).unwrap();
        let files = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"Draft".to_vec(),
        }];
        let (artifact, _) = db
            .publish_artifact(
                LOCAL_MEMBER_ID,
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
        let feedback = |body| ArtifactFeedback {
            body,
            path: Some("report.md"),
            reply_to: None,
            lines: None,
            images: &[],
        };
        assert!(
            db.post_artifact_comment(outsider, artifact, None, feedback("No access"))
                .is_err()
        );
        assert!(db.artifact_discussion(outsider, artifact).is_err());
        let root = db
            .post_artifact_comment(reviewer, artifact, None, feedback("Check total"))
            .unwrap();
        assert!(
            db.set_artifact_thread_resolved(outsider, artifact, root, true, None)
                .is_err()
        );
        db.set_artifact_thread_resolved(
            LOCAL_MEMBER_ID,
            artifact,
            root,
            true,
            Some("Recalculated"),
        )
        .unwrap();
        let thread = db.artifact_discussion(reviewer, artifact).unwrap();
        assert!(thread.comments[0].resolved_by.is_some());
        assert_eq!(thread.comments[1].thread, root);
        assert_eq!(thread.comments[1].path.as_deref(), Some("report.md"));
        assert!(
            db.set_artifact_thread_resolved(reviewer, artifact, thread.comments[1].id, false, None)
                .is_err()
        );

        let next = [ArtifactFileData {
            path: "next.md".into(),
            bytes: b"Next".to_vec(),
        }];
        db.mark_artifact_feedback_read(LOCAL_MEMBER_ID, artifact, &[root])
            .unwrap();
        db.publish_artifact(
            LOCAL_MEMBER_ID,
            ArtifactPublication {
                target: ArtifactTarget::Revise {
                    id: artifact,
                    base: 1,
                },
                title: None,
                description: None,
                entry: Some("next.md"),
                note: "",
                label: "",
                files: &next,
                delete: &["report.md".into()],
            },
        )
        .unwrap();
        let reply = ArtifactFeedback {
            body: "One more check",
            path: None,
            reply_to: Some(root),
            lines: None,
            images: &[],
        };
        db.post_artifact_comment(reviewer, artifact, None, reply)
            .unwrap();
        let discussion = db.artifact_discussion(reviewer, artifact).unwrap();
        assert!(discussion.comments[0].resolved_by.is_none());
        assert_eq!(discussion.comments.last().unwrap().revision, 1);
        assert_eq!(
            discussion.comments.last().unwrap().path.as_deref(),
            Some("report.md")
        );

        let good = ArtifactFeedback {
            body: "Check the replacement",
            path: Some("next.md"),
            reply_to: None,
            lines: None,
            images: &[],
        };
        let invalid = [good, feedback("File is gone")];
        let review = |comments| ArtifactReview {
            revision: Some(2),
            summary: Some("Release check"),
            comments,
            request_key: Some("release-check"),
        };
        assert!(
            db.post_artifact_review(reviewer, artifact, review(&invalid))
                .is_err()
        );
        let discussion = db.artifact_discussion(reviewer, artifact).unwrap();
        assert_eq!(discussion.comments.len(), 3);
        assert!(discussion.reviews.is_empty());
        let good = &invalid[..1];
        let saved = db
            .post_artifact_review(reviewer, artifact, review(good))
            .unwrap();
        assert_eq!(
            saved,
            db.post_artifact_review(reviewer, artifact, review(good))
                .unwrap()
        );
        assert!(
            db.post_artifact_review(
                reviewer,
                artifact,
                ArtifactReview {
                    summary: Some("Different request"),
                    ..review(good)
                }
            )
            .is_err()
        );
        let discussion = db.artifact_discussion(reviewer, artifact).unwrap();
        assert_eq!(discussion.reviews.len(), 1);
        assert_eq!(discussion.comments.len(), 4);
        assert_eq!(discussion.comments.last().unwrap().review, Some(saved));
    }
}
