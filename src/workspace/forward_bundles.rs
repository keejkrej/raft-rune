use std::collections::BTreeSet;

use rusqlite::{Result, Transaction, TransactionBehavior, params, types::Type};
use serde::{Deserialize, Serialize};

use super::{LOCAL_MEMBER_ID, Workspace, enqueue_mentions};

pub const FORWARD_BUNDLE_LIMIT: usize = 20;
pub const FORWARD_DESTINATION_LIMIT: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ForwardDestination {
    pub channel: i64,
    pub parent: Option<i64>,
}

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS message_forward_bundles (
        message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
        snapshot TEXT NOT NULL
    );";

#[derive(Clone, Deserialize, Serialize)]
pub struct ForwardBundle {
    pub note: String,
    pub items: Vec<ForwardItem>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ForwardItem {
    pub source_channel: i64,
    pub source_id: i64,
    pub source_parent: Option<i64>,
    pub author: String,
    pub time: String,
    pub body: String,
    pub attachment_ids: Vec<i64>,
}

impl ForwardBundle {
    pub(super) fn decode(row: &rusqlite::Row<'_>, column: usize) -> Result<Option<Self>> {
        row.get::<_, Option<String>>(column)?
            .map(|json| {
                serde_json::from_str(&json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
                })
            })
            .transpose()
    }
}

impl Workspace {
    pub fn forward_bundle(
        &self,
        channel: i64,
        parent: Option<i64>,
        source_ids: &[i64],
        target: i64,
        note: &str,
    ) -> Result<i64> {
        if source_ids.len() < 2 {
            return Err(rusqlite::Error::InvalidParameterName(
                "Select at least two messages.".into(),
            ));
        }
        let target = ForwardDestination {
            channel: target,
            parent: None,
        };
        self.forward_to_many(channel, parent, source_ids, &[target], note)
            .map(|ids| ids[0])
    }

    pub fn forward_to_many(
        &self,
        channel: i64,
        parent: Option<i64>,
        source_ids: &[i64],
        destinations: &[ForwardDestination],
        note: &str,
    ) -> Result<Vec<i64>> {
        let ids: BTreeSet<_> = source_ids.iter().copied().collect();
        if ids.len() != source_ids.len() || !(1..=FORWARD_BUNDLE_LIMIT).contains(&ids.len()) {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "Select 1 to {FORWARD_BUNDLE_LIMIT} distinct messages."
            )));
        }
        let unique: BTreeSet<_> = destinations.iter().copied().collect();
        if unique.len() != destinations.len()
            || !(1..=FORWARD_DESTINATION_LIMIT).contains(&unique.len())
        {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "Choose 1 to {FORWARD_DESTINATION_LIMIT} distinct destinations."
            )));
        }

        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let single = ids.len() == 1;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let item = tx.query_row(
                "SELECT m.parent_id, m.body, author.display_name, datetime(m.created_at, 'localtime')
                 FROM messages m JOIN members author ON author.id = m.author_id
                 WHERE m.id = ?1 AND m.channel_id = ?2 AND m.deleted_at IS NULL
                   AND (?5 OR m.parent_id IS ?3 OR (m.id = ?3 AND m.parent_id IS NULL))
                   AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?2 AND member_id = ?4)
                   AND NOT EXISTS (SELECT 1 FROM message_forward_bundles WHERE message_id = m.id)",
                params![id, channel, parent, LOCAL_MEMBER_ID, single],
                |row| Ok(ForwardItem {
                    source_channel: channel, source_id: id, source_parent: row.get(0)?,
                    body: row.get(1)?, author: row.get(2)?, time: row.get(3)?, attachment_ids: Vec::new(),
                }),
            )?;
            items.push(item);
        }
        let note = note.trim();
        let body = std::iter::once(note)
            .chain(items.iter().map(|item| item.body.as_str()))
            .filter(|body| !body.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut bundle = ForwardBundle {
            note: note.to_owned(),
            items,
        };
        let mut delivered = Vec::with_capacity(destinations.len());
        for target in destinations {
            let original = single.then(|| bundle.items[0].source_id);
            let message = tx.query_row(
                "INSERT INTO messages(channel_id, parent_id, body, author_id, forwarded_from_id)
                 SELECT id, ?2, ?3, ?4, ?5 FROM channels WHERE id = ?1 AND archived_at IS NULL
                   AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?4)
                   AND (?2 IS NULL OR EXISTS (
                       SELECT 1 FROM messages WHERE id = ?2 AND channel_id = ?1 AND parent_id IS NULL))
                 RETURNING id",
                params![target.channel, target.parent, body, LOCAL_MEMBER_ID, original],
                |row| row.get(0),
            )?;
            for item in &mut bundle.items {
                item.attachment_ids = tx.prepare_cached(
                    "INSERT INTO attachments(message_id, name, bytes)
                     SELECT ?1, name, bytes FROM attachments WHERE message_id = ?2 ORDER BY id RETURNING id",
                )?.query_map(params![message, item.source_id], |row| row.get(0))?.collect::<Result<_>>()?;
                item.attachment_ids.sort_unstable();
            }
            if single {
                tx.execute(
                    "INSERT INTO message_forward_snapshots(message_id, body) VALUES (?1, ?2)",
                    params![message, bundle.items[0].body],
                )?;
            } else {
                let snapshot = serde_json::to_string(&bundle)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                tx.execute(
                    "INSERT INTO message_forward_bundles(message_id, snapshot) VALUES (?1, ?2)",
                    params![message, snapshot],
                )?;
            }
            enqueue_mentions(&tx, target.channel, message, crate::mentions::handles(note))?;
            delivered.push(message);
        }
        tx.commit()?;
        Ok(delivered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::PendingAttachment;

    #[test]
    fn multiple_destinations_deliver_together_with_independent_attachments() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let target = db.create_channel("Review").unwrap();
        let backup = db.create_channel("Backup").unwrap();
        let root = db.post_message(backup, None, "Review thread").unwrap();
        let source = db
            .send_with_attachments(
                channel,
                None,
                "Review me",
                &[PendingAttachment {
                    name: "notes.txt".into(),
                    bytes: b"notes".to_vec(),
                }],
                false,
            )
            .unwrap();
        let second = db.post_message(channel, None, "Second part").unwrap();
        let destinations = [
            ForwardDestination {
                channel: target,
                parent: None,
            },
            ForwardDestination {
                channel: backup,
                parent: Some(root),
            },
        ];
        db.set_channel_archived(backup, true).unwrap();
        assert!(
            db.forward_to_many(channel, None, &[source, second], &destinations, "Request")
                .is_err()
        );
        assert!(db.messages(target, None).unwrap().is_empty());
        db.set_channel_archived(backup, false).unwrap();
        let received = db
            .forward_to_many(channel, None, &[source, second], &destinations, "Request")
            .unwrap();
        let first = db.messages(target, None).unwrap().pop().unwrap();
        let reply = db.messages(backup, Some(root)).unwrap().pop().unwrap();
        assert_eq!(received, [first.id, reply.id]);
        let first_file = first.attachments[0].id;
        let reply_file = reply.attachments[0].id;
        assert_ne!(first_file, reply_file);
        assert_eq!(
            reply.forwarded_bundle.unwrap().items[0].attachment_ids,
            [reply_file]
        );
        db.delete_message(target, first.id).unwrap();
        assert_eq!(db.attachment_bytes(reply_file).unwrap(), b"notes");
        let single = db
            .forward_to_many(channel, None, &[source], &destinations, "Legacy snapshot")
            .unwrap();
        assert_eq!(single.len(), 2);
        assert_eq!(
            db.messages(backup, Some(root))
                .unwrap()
                .last()
                .unwrap()
                .forwarded_snapshot
                .as_deref(),
            Some("Review me"),
        );
    }

    #[test]
    fn ordered_bundle_keeps_snapshots_and_files_and_does_not_partially_send() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let target = db.create_channel("Review").unwrap();
        let first = db
            .send_with_attachments(
                channel,
                None,
                "First",
                &[PendingAttachment {
                    name: "example.txt".into(),
                    bytes: b"snapshot file".to_vec(),
                }],
                false,
            )
            .unwrap();
        let second = db.post_message(channel, None, "Second").unwrap();
        let wrong_scope = db.post_message(channel, Some(first), "Reply").unwrap();
        assert!(
            db.forward_bundle(channel, None, &[first, wrong_scope], target, "")
                .is_err()
        );
        assert!(db.messages(target, None).unwrap().is_empty());
        let sent = db
            .forward_bundle(channel, None, &[second, first], target, "Read together")
            .unwrap();
        assert_eq!(db.messages(target, None).unwrap().len(), 1);
        db.delete_message(channel, first).unwrap();
        db.edit_message(channel, second, "Second", "Edited")
            .unwrap();
        let delivered = db.messages(target, None).unwrap().pop().unwrap();
        assert_eq!(delivered.id, sent);
        let bundle = delivered.forwarded_bundle.unwrap();
        assert_eq!(bundle.note, "Read together");
        assert_eq!(
            bundle
                .items
                .iter()
                .map(|item| item.body.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
        let file = delivered.attachments[0].id;
        assert_eq!(bundle.items[0].attachment_ids, [file]);
        assert_eq!(db.attachment_bytes(file).unwrap(), b"snapshot file");
        assert!(db.forward_message(target, sent, channel, "").is_err());
        db.delete_message(target, sent).unwrap();
        assert!(db.attachment_bytes(file).is_err());
    }

    #[test]
    fn only_the_forwarding_note_adds_mentions() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let target = db.create_channel("Review").unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        db.join_public_channel(target, agent).unwrap();
        let first = db
            .post_message(channel, None, "Original mention for @reviewer")
            .unwrap();
        let second = db.post_message(channel, None, "Background").unwrap();
        db.forward_bundle(channel, None, &[first, second], target, "For reference")
            .unwrap();
        assert!(
            db.inbox_mentions(agent, None)
                .unwrap()
                .iter()
                .all(|mention| mention.channel_id == channel)
        );
        db.forward_bundle(
            channel,
            None,
            &[first, second],
            target,
            "@reviewer please review",
        )
        .unwrap();
        assert_eq!(
            db.inbox_mentions(agent, None)
                .unwrap()
                .iter()
                .filter(|mention| mention.channel_id == target)
                .count(),
            1
        );
    }
}
