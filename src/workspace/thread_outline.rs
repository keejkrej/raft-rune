use rusqlite::{Result, params};

use super::{Workspace, message_excerpt};

const PAGE_SIZE: usize = 200;
const MIN_REPLIES: usize = 4;
const HUMAN_REPLIES: &str = "FROM messages m JOIN members author ON author.id = m.author_id
    WHERE m.channel_id = ?1 AND m.parent_id = ?2
      AND m.deleted_at IS NULL AND author.kind = 'human'
      AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?3)";

pub struct ThreadOutlineItem {
    pub id: i64,
    pub author: String,
    pub time: String,
    pub preview: String,
    pub attachments: usize,
}

#[derive(Clone, Copy)]
pub enum ThreadOutlineSlice {
    Latest,
    Before(i64),
    After(i64),
}

pub struct ThreadOutlinePage {
    pub items: Vec<ThreadOutlineItem>,
    pub has_older: bool,
    pub has_newer: bool,
}

impl Workspace {
    pub fn thread_outline_available(&self, viewer: i64, channel: i64, root: i64) -> Result<bool> {
        self.0.query_row(
            &format!("SELECT EXISTS(SELECT 1 {HUMAN_REPLIES} LIMIT 1 OFFSET ?4)"),
            params![channel, root, viewer, MIN_REPLIES - 1],
            |row| row.get(0),
        )
    }

    pub fn thread_outline(
        &self,
        viewer: i64,
        channel: i64,
        root: i64,
        slice: ThreadOutlineSlice,
    ) -> Result<ThreadOutlinePage> {
        let (before, after, order) = match slice {
            ThreadOutlineSlice::Latest => (None, None, "DESC"),
            ThreadOutlineSlice::Before(id) => (Some(id), None, "DESC"),
            ThreadOutlineSlice::After(id) => (None, Some(id), "ASC"),
        };
        let tx = self.0.unchecked_transaction()?;
        let mut items = tx.prepare_cached(&format!(
            "SELECT m.id, author.display_name, strftime('%Y-%m-%d %H:%M', m.created_at, 'localtime'),
                    substr(coalesce(nullif(trim(m.body), ''),
                        (SELECT snapshot.body FROM message_forward_snapshots snapshot WHERE snapshot.message_id = m.id), ''), 1, 1000),
                    (SELECT count(*) FROM attachments a WHERE a.message_id = m.id)
             {HUMAN_REPLIES}
               AND (?4 IS NULL OR m.id < ?4) AND (?5 IS NULL OR m.id > ?5)
             ORDER BY m.id {order} LIMIT ?6",
        ))?.query_map(params![channel, root, viewer, before, after, PAGE_SIZE], |row| {
            Ok(ThreadOutlineItem {
                id: row.get(0)?,
                author: row.get(1)?,
                time: row.get(2)?,
                preview: message_excerpt(&row.get::<_, String>(3)?, 400),
                attachments: row.get(4)?,
            })
        })?.collect::<Result<Vec<_>>>()?;
        if after.is_none() {
            items.reverse();
        }
        let (has_older, has_newer) = match (items.first(), items.last()) {
            (Some(first), Some(last)) => tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 {HUMAN_REPLIES} AND m.id < ?4),
                                 EXISTS(SELECT 1 {HUMAN_REPLIES} AND m.id > ?5)"
                ),
                params![channel, root, viewer, first.id, last.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?,
            _ => (false, false),
        };
        tx.commit()?;
        Ok(ThreadOutlinePage {
            items,
            has_older,
            has_newer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_outline_pages_human_replies_and_checks_channel_access() {
        let db = Workspace::open(":memory:").unwrap();
        let viewer = db.local_member().unwrap().id;
        let outsider = db.register_agent("outsider", "Outsider").unwrap();
        let channel = db
            .create_channel_with_visibility(viewer, "Private", "", true)
            .unwrap();
        let root = db.post_message(channel, None, "Opening post").unwrap();
        let replies: Vec<_> = (0..PAGE_SIZE + 2)
            .map(|_| db.post_message(channel, Some(root), "Human reply").unwrap())
            .collect();
        assert!(db.thread_outline_available(viewer, channel, root).unwrap());
        let latest = db
            .thread_outline(viewer, channel, root, ThreadOutlineSlice::Latest)
            .unwrap();
        assert!(latest.has_older);
        assert!(!latest.has_newer);
        assert_eq!(latest.items.len(), PAGE_SIZE);
        assert_eq!(latest.items[0].id, replies[2]);
        let older = db
            .thread_outline(
                viewer,
                channel,
                root,
                ThreadOutlineSlice::Before(latest.items[0].id),
            )
            .unwrap();
        assert!(!older.has_older);
        assert!(older.has_newer);
        assert_eq!(
            older.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            replies[..2]
        );
        let newer = db
            .thread_outline(
                viewer,
                channel,
                root,
                ThreadOutlineSlice::After(older.items[1].id),
            )
            .unwrap();
        assert_eq!(
            newer.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            replies[2..]
        );
        assert!(
            !db.thread_outline_available(outsider, channel, root)
                .unwrap()
        );
        assert!(
            db.thread_outline(outsider, channel, root, ThreadOutlineSlice::Latest)
                .unwrap()
                .items
                .is_empty()
        );
    }
}
