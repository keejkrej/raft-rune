use rusqlite::{Connection, Result, Transaction, TransactionBehavior, params, types::Type};

use super::{LOCAL_MEMBER_ID, Member, QUICK_REACTIONS, Workspace, artifacts::invalid};

pub(super) const LEGACY_REACTIONS_SCHEMA: &str = "
    CREATE TABLE message_reactions (
        message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
        reaction TEXT NOT NULL,
        PRIMARY KEY(message_id, reaction)
    );
    CREATE TRIGGER reaction_message_delete AFTER UPDATE OF deleted_at ON messages
    WHEN new.deleted_at IS NOT NULL BEGIN
        DELETE FROM message_reactions WHERE message_id = new.id;
    END;";

pub(super) const IMPORTED_REACTIONS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS imported_message_reactions (
        message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
        reaction TEXT NOT NULL,
        tally INTEGER NOT NULL CHECK(typeof(tally) = 'integer' AND tally > 0),
        PRIMARY KEY(message_id, reaction)
    ) WITHOUT ROWID;
    CREATE TRIGGER IF NOT EXISTS imported_reaction_message_delete AFTER UPDATE OF deleted_at ON messages
    WHEN new.deleted_at IS NOT NULL BEGIN
        DELETE FROM imported_message_reactions WHERE message_id = new.id;
    END;";

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "DROP TRIGGER reaction_message_delete;
         ALTER TABLE message_reactions RENAME TO legacy_message_reactions;
         CREATE TABLE message_reactions (
            message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            reaction TEXT NOT NULL,
            member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
            PRIMARY KEY(message_id, reaction, member_id)
         );
         CREATE TRIGGER reaction_message_delete AFTER UPDATE OF deleted_at ON messages
         WHEN new.deleted_at IS NOT NULL BEGIN
            DELETE FROM message_reactions WHERE message_id = new.id;
         END;",
    )?;
    db.execute(
        "INSERT INTO message_reactions(message_id, reaction, member_id)
         SELECT message_id, reaction, ?1 FROM legacy_message_reactions",
        [LOCAL_MEMBER_ID],
    )?;
    db.execute_batch("DROP TABLE legacy_message_reactions;")
}

#[derive(Clone)]
pub struct MessageReaction {
    pub key: String,
    pub members: Vec<Member>,
    pub imported_count: u64,
}

impl MessageReaction {
    pub fn count(&self) -> u64 {
        self.imported_count
            .saturating_add(self.members.len() as u64)
    }

    pub fn attribution(&self) -> String {
        let mut names: Vec<_> = self
            .members
            .iter()
            .map(|member| member.display_name.clone())
            .collect();
        if self.imported_count > 0 {
            let unit = if self.imported_count == 1 {
                "reaction"
            } else {
                "reactions"
            };
            names.push(format!(
                "{} {unit} from the hosted archive",
                self.imported_count
            ));
        }
        names.join(", ")
    }

    pub fn display(&self) -> (&str, &str) {
        QUICK_REACTIONS
            .iter()
            .find(|(key, _, _)| *key == self.key)
            .map_or(
                (self.key.as_str(), self.key.as_str()),
                |(_, emoji, title)| (*emoji, *title),
            )
    }
}

pub(super) fn decode(reactions: &str) -> Result<Vec<MessageReaction>> {
    let entries: Vec<(String, Option<i64>, Option<String>, u64)> = serde_json::from_str(reactions)
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(7, Type::Text, Box::new(error))
        })?;
    let mut grouped: Vec<MessageReaction> = Vec::new();
    for (key, id, display_name, tally) in entries {
        if grouped.last().is_none_or(|previous| previous.key != key) {
            grouped.push(MessageReaction {
                key,
                members: Vec::new(),
                imported_count: 0,
            });
        }
        let reaction = grouped.last_mut().unwrap();
        if let Some(id) = id {
            reaction.members.push(Member {
                id,
                display_name: display_name.unwrap_or_default(),
            });
        }
        reaction.imported_count = reaction.imported_count.saturating_add(tally);
    }
    Ok(grouped)
}

pub(super) fn canonical_reaction(reaction: &str) -> Result<&str> {
    let reaction = reaction.trim();
    if reaction.is_empty()
        || reaction.encode_utf16().count() > 16
        || reaction.contains(|ch: char| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid("Enter a single reaction emoji."));
    }
    Ok(QUICK_REACTIONS
        .iter()
        .find_map(|(key, emoji, _)| {
            (emoji.trim_end_matches('\u{fe0f}') == reaction.trim_end_matches('\u{fe0f}'))
                .then_some(*key)
        })
        .unwrap_or(reaction))
}

impl Workspace {
    pub fn set_reaction(
        &self,
        channel: i64,
        id: i64,
        reaction: &str,
        selected: bool,
    ) -> Result<()> {
        self.set_reaction_as(LOCAL_MEMBER_ID, Some(channel), id, reaction, selected)?;
        Ok(())
    }

    pub fn set_reaction_as(
        &self,
        member: i64,
        channel: Option<i64>,
        id: i64,
        reaction: &str,
        selected: bool,
    ) -> Result<bool> {
        let reaction = canonical_reaction(reaction)?;

        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let writable: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM messages m JOIN channels c ON c.id = m.channel_id
                WHERE m.id = ?1 AND (?2 IS NULL OR c.id = ?2)
                AND m.deleted_at IS NULL AND c.archived_at IS NULL
                AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?3))",
            params![id, channel, member],
            |row| row.get(0),
        )?;
        if !writable {
            return Ok(false);
        }
        let sql = if selected {
            "INSERT INTO message_reactions(message_id, reaction, member_id)
             VALUES (?1, ?2, ?3) ON CONFLICT(message_id, reaction, member_id) DO NOTHING"
        } else {
            "DELETE FROM message_reactions WHERE message_id = ?1 AND reaction = ?2 AND member_id = ?3"
        };
        tx.execute(sql, params![id, reaction, member])?;
        tx.commit()?;
        Ok(true)
    }
}
