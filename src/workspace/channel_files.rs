use rusqlite::{Result, params};

use super::{Attachment, LOCAL_MEMBER_ID, MentionTarget, Workspace};

pub struct ChannelFile {
    pub attachment: Attachment,
    pub source: MentionTarget,
    pub author: String,
    pub time: String,
    pub bytes: i64,
}

#[derive(Clone, Copy)]
pub struct ChannelFileCursor {
    published: i64,
    source: i64,
    attachment: i64,
}

pub struct ChannelFilePage {
    pub files: Vec<ChannelFile>,
    pub next: Option<ChannelFileCursor>,
}

impl Workspace {
    pub fn channel_files(&self, channel: i64) -> Result<Vec<ChannelFile>> {
        Ok(self
            .channel_files_page(channel, "", None, usize::MAX)?
            .files)
    }

    pub fn channel_files_page(
        &self,
        channel: i64,
        query: &str,
        cursor: Option<ChannelFileCursor>,
        limit: usize,
    ) -> Result<ChannelFilePage> {
        if limit == 0 {
            return Ok(ChannelFilePage {
                files: Vec::new(),
                next: None,
            });
        }
        let mut statement = self.0.prepare_cached(
            "WITH files AS (
                SELECT a.id, a.name, length(a.bytes) AS bytes, m.id AS source, m.parent_id AS parent,
                       NULL AS task, m.author_id, m.created_at
                FROM messages m JOIN attachments a ON a.message_id = m.id
                WHERE m.channel_id = ?1 AND m.deleted_at IS NULL
                UNION ALL
                SELECT a.id, a.name, length(a.bytes), c.id, NULL, t.id, c.author_id, c.created_at
                FROM tasks t JOIN task_comments c ON c.task_id = t.id
                JOIN attachments a ON a.task_comment_id = c.id
                WHERE t.channel_id = ?1 AND c.deleted_at IS NULL
             )
             SELECT f.id, f.name, f.bytes, f.source, f.parent, f.task, author.display_name,
                    coalesce(datetime(f.created_at, 'localtime'), f.created_at),
                    coalesce(unixepoch(f.created_at), 0) AS published
             FROM files f JOIN members author ON author.id = f.author_id
             WHERE EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?2)
               AND (?3 = '' OR raft_contains_ci(f.name, ?3))
               AND (?4 IS NULL OR (coalesce(unixepoch(f.created_at), 0), f.source, -f.id) < (?4, ?5, ?6))
             ORDER BY published DESC, f.source DESC, f.id LIMIT ?7",
        )?;
        let limit = i64::try_from(limit)
            .unwrap_or(i64::MAX - 1)
            .min(i64::MAX - 1);
        let mut rows = statement.query(params![
            channel,
            LOCAL_MEMBER_ID,
            query.trim().to_lowercase(),
            cursor.map(|cursor| cursor.published),
            cursor.map(|cursor| cursor.source),
            cursor.map(|cursor| -cursor.attachment),
            limit + 1
        ])?;
        let mut files = Vec::new();
        let mut next = None;
        while let Some(row) = rows.next()? {
            if files.len() as i64 == limit {
                return Ok(ChannelFilePage { files, next });
            }
            let id = row.get(0)?;
            let source_id = row.get(3)?;
            let source = match row.get(5)? {
                Some(task) => MentionTarget::TaskComment {
                    task,
                    id: source_id,
                },
                None => MentionTarget::Message {
                    id: source_id,
                    parent: row.get(4)?,
                },
            };
            files.push(ChannelFile {
                attachment: Attachment {
                    id,
                    name: row.get(1)?,
                },
                bytes: row.get(2)?,
                source,
                author: row.get(6)?,
                time: row.get(7)?,
            });
            next = Some(ChannelFileCursor {
                published: row.get(8)?,
                source: source_id,
                attachment: id,
            });
        }
        Ok(ChannelFilePage { files, next: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::PendingAttachment;

    #[test]
    fn file_pages_search_across_sources_and_drop_deleted_comments() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let upload = |name: &str| PendingAttachment {
            name: name.into(),
            bytes: b"content".to_vec(),
        };
        let root = db
            .send_with_attachments(
                channel,
                None,
                "Post",
                &[upload("A.txt"), upload("B.txt")],
                false,
            )
            .unwrap();
        let task = db.create_task(channel, "Review").unwrap();
        let file = db
            .stage_attachment(channel, LOCAL_MEMBER_ID, &upload("CAFÉ.txt"))
            .unwrap();
        let comment = db
            .post_task_comment_with_uploads(channel, task, "Notes", LOCAL_MEMBER_ID, &[file])
            .unwrap();
        let reply = db
            .send_with_attachments(channel, Some(root), "Reply", &[upload("thread.txt")], false)
            .unwrap();
        db.0.execute(
            "UPDATE messages SET created_at = '2026-11-01 10:00:00' WHERE id = ?1",
            [root],
        )
        .unwrap();
        db.0.execute(
            "UPDATE messages SET created_at = '2026-11-01 10:00:01' WHERE id = ?1",
            [reply],
        )
        .unwrap();
        db.0.execute(
            "UPDATE task_comments SET created_at = '2026-11-01 10:00:02' WHERE id = ?1",
            [comment],
        )
        .unwrap();
        let first = db.channel_files_page(channel, "", None, 2).unwrap();
        assert!(
            matches!(first.files[0].source, MentionTarget::TaskComment { id, task: parent } if id == comment && parent == task)
        );
        assert!(
            matches!(first.files[1].source, MentionTarget::Message { id, parent: Some(parent) } if id == reply && parent == root)
        );
        let second = db.channel_files_page(channel, "", first.next, 2).unwrap();
        assert_eq!(
            second
                .files
                .iter()
                .map(|file| file.attachment.name.as_str())
                .collect::<Vec<_>>(),
            ["A.txt", "B.txt"]
        );
        assert!(second.next.is_none());
        assert_eq!(
            db.channel_files_page(channel, " café ", None, 1)
                .unwrap()
                .files[0]
                .attachment
                .id,
            file
        );
        assert!(
            db.delete_task_comment(channel, task, comment, "Notes")
                .unwrap()
        );
        assert!(
            db.channel_files_page(channel, "café", None, 1)
                .unwrap()
                .files
                .is_empty()
        );
    }
}
