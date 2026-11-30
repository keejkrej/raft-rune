use std::collections::HashMap;

use rusqlite::{OptionalExtension, Result, params};

use super::{LOCAL_MEMBER_ID, Workspace};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS desktop_notification_settings (
        member_id INTEGER PRIMARY KEY REFERENCES members(id) ON DELETE CASCADE,
        level INTEGER NOT NULL CHECK(level IN (0, 1, 2)),
        paused_until INTEGER
    );";

pub(super) const CHANNEL_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS channel_notification_settings (
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
        level INTEGER NOT NULL CHECK(level IN (0, 1, 2)),
        PRIMARY KEY(member_id, channel_id)
    ) WITHOUT ROWID;";

pub(super) const MESSAGE_MENTION_UNREAD: &str = "m.id > coalesce(r.last_message_id, 0)";
pub(super) const TASK_MENTION_UNREAD: &str =
    "c.id > max(coalesce(r.last_comment_id, 0), coalesce(f.last_comment_id, 0))";
pub(super) const MESSAGE_MENTIONS: &str = "
    FROM messages m JOIN members a ON a.id = m.author_id
    LEFT JOIN message_forward_bundles bundle ON bundle.message_id = m.id
    LEFT JOIN read_positions r ON r.member_id = ?1 AND r.channel_id = m.channel_id
       AND r.parent_key = coalesce(m.parent_id, 0)
    WHERE m.deleted_at IS NULL AND m.author_id <> ?1
       AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = m.channel_id AND member_id = ?1)
       AND instr(m.body, '@') > 0
       AND raft_has_mention(coalesce(json_extract(bundle.snapshot, '$.note'), m.body), ?2)";
pub(super) const TASK_MENTIONS: &str = "
    FROM task_comments c JOIN tasks t ON t.id = c.task_id JOIN members a ON a.id = c.author_id
    LEFT JOIN task_read_positions r ON r.member_id = ?1 AND r.task_id = t.id
    LEFT JOIN task_follows f ON f.member_id = ?1 AND f.task_id = t.id
    WHERE c.author_id <> ?1 AND c.deleted_at IS NULL
       AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = t.channel_id AND member_id = ?1)
       AND instr(c.body, '@') > 0 AND raft_has_mention(c.body, ?2)";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotificationLevel {
    #[default]
    All,
    Mentions,
    Off,
}

impl NotificationLevel {
    fn from_value(level: i64) -> Self {
        match level {
            1 => Self::Mentions,
            2 => Self::Off,
            _ => Self::All,
        }
    }

    fn value(self) -> i64 {
        match self {
            Self::All => 0,
            Self::Mentions => 1,
            Self::Off => 2,
        }
    }
}

impl Workspace {
    pub fn notification_pause_until(&self) -> Result<Option<i64>> {
        Ok(self
            .0
            .query_row(
                "SELECT paused_until FROM desktop_notification_settings WHERE member_id = ?1",
                [LOCAL_MEMBER_ID],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn set_notification_pause_until(&self, until: Option<i64>) -> Result<()> {
        self.0.execute(
            "INSERT INTO desktop_notification_settings(member_id, level, paused_until) VALUES (?1, 0, ?2)
             ON CONFLICT(member_id) DO UPDATE SET paused_until = excluded.paused_until",
            params![LOCAL_MEMBER_ID, until],
        )?;
        Ok(())
    }

    pub fn notification_level(&self) -> Result<NotificationLevel> {
        let level: Option<i64> = self
            .0
            .query_row(
                "SELECT level FROM desktop_notification_settings WHERE member_id = ?1",
                [LOCAL_MEMBER_ID],
                |row| row.get(0),
            )
            .optional()?;
        Ok(level.map(NotificationLevel::from_value).unwrap_or_default())
    }

    pub fn set_notification_level(&self, level: NotificationLevel) -> Result<()> {
        self.0.execute(
            "INSERT INTO desktop_notification_settings(member_id, level) VALUES (?1, ?2)
             ON CONFLICT(member_id) DO UPDATE SET level = excluded.level",
            params![LOCAL_MEMBER_ID, level.value()],
        )?;
        Ok(())
    }

    pub fn channel_notification_levels(&self) -> Result<HashMap<i64, NotificationLevel>> {
        self.0.prepare_cached(
            "SELECT channel_id, level FROM channel_notification_settings
             WHERE member_id = ?1
               AND EXISTS (SELECT 1 FROM channel_readers reader
                    WHERE reader.channel_id = channel_notification_settings.channel_id AND reader.member_id = ?1)",
        )?.query_map([LOCAL_MEMBER_ID], |row| {
            Ok((row.get(0)?, NotificationLevel::from_value(row.get(1)?)))
        })?.collect()
    }

    pub fn set_channel_notification_level(
        &self,
        channel: i64,
        level: Option<NotificationLevel>,
    ) -> Result<()> {
        if let Some(level) = level {
            let changed = self.0.execute(
                "INSERT INTO channel_notification_settings(member_id, channel_id, level)
                 SELECT ?1, ?2, ?3 WHERE EXISTS (
                     SELECT 1 FROM channel_readers WHERE member_id = ?1 AND channel_id = ?2
                 )
                 ON CONFLICT(member_id, channel_id) DO UPDATE SET level = excluded.level",
                params![LOCAL_MEMBER_ID, channel, level.value()],
            )?;
            if changed == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        } else {
            self.0.execute(
                "DELETE FROM channel_notification_settings WHERE member_id = ?1 AND channel_id = ?2",
                params![LOCAL_MEMBER_ID, channel],
            )?;
        }
        Ok(())
    }

    pub fn unread_mention_watermarks(&self, member: i64) -> Result<(Option<i64>, Option<i64>)> {
        let Some(handle) = self.member_mention_handle(member)? else {
            return Ok((None, None));
        };
        self.0
            .prepare_cached(&format!(
                "WITH enabled_channels AS (
                    SELECT reader.channel_id FROM channel_writers reader
                    LEFT JOIN channel_notification_settings scoped
                       ON scoped.member_id = reader.member_id AND scoped.channel_id = reader.channel_id
                    LEFT JOIN desktop_notification_settings defaults ON defaults.member_id = reader.member_id
                    WHERE reader.member_id = ?1 AND coalesce(scoped.level, defaults.level, 0) <> 2
                 )
                 SELECT (
                 SELECT m.id {MESSAGE_MENTIONS} AND {MESSAGE_MENTION_UNREAD}
                    AND m.channel_id IN (SELECT channel_id FROM enabled_channels)
                 ORDER BY m.id DESC LIMIT 1
             ), (
                 SELECT c.id {TASK_MENTIONS} AND {TASK_MENTION_UNREAD}
                    AND t.channel_id IN (SELECT channel_id FROM enabled_channels)
                 ORDER BY c.id DESC LIMIT 1
             )",
            ))?
            .query_row(params![member, handle], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
    }
}
