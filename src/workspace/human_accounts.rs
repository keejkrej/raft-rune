use std::fmt;

use rusqlite::{OptionalExtension, Result, Transaction, TransactionBehavior, params};

use super::{LOCAL_MEMBER_ID, Member, Workspace, artifacts::invalid};

/// Raft Community Edition supports up to 5 active human accounts per workspace.
pub const MAX_HUMAN_ACCOUNTS: usize = 5;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS human_accounts (
        member_id INTEGER PRIMARY KEY REFERENCES members(id) ON DELETE CASCADE,
        role TEXT NOT NULL DEFAULT 'member' CHECK(role IN ('owner', 'admin', 'member')),
        archived_at TEXT
    );
    INSERT OR IGNORE INTO human_accounts(member_id, role)
        SELECT id, CASE WHEN id = 1 THEN 'owner' ELSE 'member' END
        FROM members WHERE kind = 'human';
    CREATE TABLE IF NOT EXISTS peer_direct_conversations (
        channel_id INTEGER PRIMARY KEY REFERENCES channels(id) ON DELETE CASCADE,
        member_a INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        member_b INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        UNIQUE(member_a, member_b),
        CHECK(member_a < member_b)
    );
    CREATE TABLE IF NOT EXISTS active_session (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        member_id INTEGER NOT NULL DEFAULT 1 REFERENCES members(id)
    );
    INSERT OR IGNORE INTO active_session(singleton, member_id) VALUES (1, 1);
    DROP VIEW IF EXISTS channel_writers;
    DROP VIEW IF EXISTS channel_readers;
    CREATE VIEW channel_readers AS
        SELECT c.id AS channel_id, m.id AS member_id
          FROM channels c CROSS JOIN members m
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = c.id)
            AND NOT EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
            AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)
            AND NOT EXISTS (SELECT 1 FROM peer_direct_conversations pd WHERE pd.channel_id = c.id)
        UNION ALL
        SELECT d.channel_id, m.id FROM direct_conversations d JOIN members m ON m.id IN (1, d.member_id)
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = d.channel_id)
        UNION ALL
        SELECT pd.channel_id, m.id FROM peer_direct_conversations pd JOIN members m ON m.id IN (pd.member_a, pd.member_b)
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = pd.channel_id)
        UNION ALL
        SELECT p.channel_id, m.member_id FROM private_channels p JOIN channel_members m USING(channel_id)
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = p.channel_id);
    CREATE VIEW channel_writers AS
        SELECT channel_id, member_id FROM channel_members m WHERE member_id <> 1
          AND NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = m.channel_id)
          AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = m.member_id)
          AND NOT EXISTS (SELECT 1 FROM human_accounts h WHERE h.member_id = m.member_id AND h.archived_at IS NOT NULL)
        UNION ALL
        SELECT channel_id, member_id FROM channel_readers WHERE member_id = 1
        UNION ALL
        SELECT channel_id, member_id FROM direct_conversations d
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = d.channel_id)
          AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = d.member_id)
        UNION ALL
        SELECT pd.channel_id, m.id FROM peer_direct_conversations pd JOIN members m ON m.id IN (pd.member_a, pd.member_b)
          WHERE NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = pd.channel_id)
          AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = m.id)
          AND NOT EXISTS (SELECT 1 FROM human_accounts h WHERE h.member_id = m.id AND h.archived_at IS NOT NULL);";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HumanAccount {
    pub member: Member,
    pub handle: Option<String>,
    pub description: String,
    pub role: String,
    pub is_owner: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberSummary {
    pub member: Member,
    pub kind: String,
    pub handle: Option<String>,
    pub description: String,
    pub role: String,
    pub archived: bool,
}

#[derive(Debug)]
pub enum HumanAccountError {
    InvalidHandle,
    HandleTaken,
    InvalidName,
    InvalidRole,
    DescriptionTooLong,
    AccountLimitReached,
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for HumanAccountError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for HumanAccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHandle => f.write_str(
                "Handles must be 1 to 48 lowercase letters, digits, hyphens, or underscores.",
            ),
            Self::HandleTaken => f.write_str("That handle is already in use in this workspace."),
            Self::InvalidName => f.write_str("Display name must be between 1 and 80 characters."),
            Self::InvalidRole => f.write_str("Role must be member or admin."),
            Self::DescriptionTooLong => f.write_str("Description must be 500 characters or fewer."),
            Self::AccountLimitReached => write!(
                f,
                "This workspace already has the maximum of {MAX_HUMAN_ACCOUNTS} active human accounts."
            ),
            Self::Database(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for HumanAccountError {}

fn valid_handle(handle: &str) -> bool {
    !handle.is_empty()
        && handle.len() <= 48
        && handle
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

impl Workspace {
    pub fn human_accounts(&self) -> Result<Vec<HumanAccount>> {
        self.0
            .prepare(
                "SELECT m.id, m.display_name, m.handle, m.description,
                        coalesce(h.role, CASE WHEN m.id = 1 THEN 'owner' ELSE 'member' END)
                 FROM members m
                 LEFT JOIN human_accounts h ON h.member_id = m.id
                 WHERE m.kind = 'human' AND (h.archived_at IS NULL)
                 ORDER BY CASE WHEN m.id = 1 THEN 0 ELSE 1 END, m.display_name COLLATE NOCASE, m.id",
            )?
            .query_map([], |row| {
                let id: i64 = row.get(0)?;
                let role: String = row.get(4)?;
                Ok(HumanAccount {
                    member: Member {
                        id,
                        display_name: row.get(1)?,
                    },
                    handle: row.get(2)?,
                    description: row.get(3)?,
                    is_owner: id == LOCAL_MEMBER_ID || role == "owner",
                    role,
                })
            })?
            .collect()
    }

    pub fn member_by_id(&self, member: i64) -> Result<Member> {
        self.0.query_row(
            "SELECT id, display_name FROM members WHERE id = ?1",
            [member],
            |row| {
                Ok(Member {
                    id: row.get(0)?,
                    display_name: row.get(1)?,
                })
            },
        )
    }

    pub fn active_human_id(&self) -> Result<i64> {
        let id: Option<i64> = self
            .0
            .query_row(
                "SELECT s.member_id FROM active_session s
                 JOIN members m ON m.id = s.member_id AND m.kind = 'human'
                 LEFT JOIN human_accounts h ON h.member_id = m.id
                 WHERE s.singleton = 1 AND h.archived_at IS NULL",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id.unwrap_or(LOCAL_MEMBER_ID))
    }

    pub fn set_active_human(&self, member: i64) -> Result<()> {
        let valid: bool = self.0.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM members m
                LEFT JOIN human_accounts h ON h.member_id = m.id
                WHERE m.id = ?1 AND m.kind = 'human' AND h.archived_at IS NULL
            )",
            [member],
            |row| row.get(0),
        )?;
        if !valid {
            return Err(invalid("That human account is not available."));
        }
        self.0.execute(
            "INSERT INTO active_session(singleton, member_id) VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET member_id = excluded.member_id",
            [member],
        )?;
        Ok(())
    }

    pub fn human_member(&self, handle: &str) -> Result<Member> {
        let handle = handle.trim().trim_start_matches('@').to_ascii_lowercase();
        if let Some(member) = self
            .0
            .query_row(
                "SELECT m.id, m.display_name FROM members m
                 LEFT JOIN human_accounts h ON h.member_id = m.id
                 WHERE m.kind = 'human' AND m.handle = ?1 AND h.archived_at IS NULL",
                [&handle],
                |row| {
                    Ok(Member {
                        id: row.get(0)?,
                        display_name: row.get(1)?,
                    })
                },
            )
            .optional()?
        {
            return Ok(member);
        }
        if handle == "you" {
            let fallback: Option<Member> = self
                .0
                .query_row(
                    "SELECT id, display_name FROM members
                     WHERE id = ?1 AND handle IS NULL
                       AND NOT EXISTS (SELECT 1 FROM members WHERE handle = 'you')",
                    [LOCAL_MEMBER_ID],
                    |row| {
                        Ok(Member {
                            id: row.get(0)?,
                            display_name: row.get(1)?,
                        })
                    },
                )
                .optional()?;
            if let Some(member) = fallback {
                return Ok(member);
            }
        }
        Err(rusqlite::Error::QueryReturnedNoRows)
    }

    pub fn member_summary(&self, member: i64) -> Result<MemberSummary> {
        self.0.query_row(
            "SELECT m.id, m.display_name, m.kind, m.handle, m.description,
                    CASE
                        WHEN m.kind = 'agent' THEN 'agent'
                        ELSE coalesce(h.role, CASE WHEN m.id = 1 THEN 'owner' ELSE 'member' END)
                    END,
                    (EXISTS(SELECT 1 FROM archived_agents a WHERE a.member_id = m.id)
                     OR h.archived_at IS NOT NULL)
             FROM members m
             LEFT JOIN human_accounts h ON h.member_id = m.id
             WHERE m.id = ?1",
            [member],
            |row| {
                Ok(MemberSummary {
                    member: Member {
                        id: row.get(0)?,
                        display_name: row.get(1)?,
                    },
                    kind: row.get(2)?,
                    handle: row.get(3)?,
                    description: row.get(4)?,
                    role: row.get(5)?,
                    archived: row.get(6)?,
                })
            },
        )
    }

    pub fn member_summary_by_handle(&self, handle: &str) -> Result<MemberSummary> {
        let clean = handle.trim().trim_start_matches('@').to_ascii_lowercase();
        let id: Option<i64> = self
            .0
            .query_row(
                "SELECT id FROM members WHERE handle = ?1",
                [&clean],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            return self.member_summary(id);
        }
        if clean == "you" {
            let member = self.human_member("you")?;
            return self.member_summary(member.id);
        }
        Err(rusqlite::Error::QueryReturnedNoRows)
    }

    pub fn register_human(
        &self,
        handle: &str,
        name: &str,
        description: &str,
        role: &str,
    ) -> std::result::Result<i64, HumanAccountError> {
        let handle = handle.trim().trim_start_matches('@');
        if !valid_handle(handle) {
            return Err(HumanAccountError::InvalidHandle);
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(HumanAccountError::InvalidName);
        }
        let description = description.trim();
        if description.chars().count() > 500 {
            return Err(HumanAccountError::DescriptionTooLong);
        }
        let role = match role.trim().to_ascii_lowercase().as_str() {
            "" | "member" => "member",
            "admin" => "admin",
            _ => return Err(HumanAccountError::InvalidRole),
        };
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let active_humans: i64 = tx.query_row(
            "SELECT count(*) FROM members m
             LEFT JOIN human_accounts h ON h.member_id = m.id
             WHERE m.kind = 'human' AND h.archived_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        if active_humans as usize >= MAX_HUMAN_ACCOUNTS {
            return Err(HumanAccountError::AccountLimitReached);
        }
        let id = tx
            .query_row(
                "INSERT INTO members(display_name, kind, handle, description) VALUES (?1, 'human', ?2, ?3)
                 ON CONFLICT(handle) WHERE handle IS NOT NULL DO NOTHING RETURNING id",
                params![name, handle, description],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(HumanAccountError::HandleTaken)?;
        tx.execute(
            "INSERT INTO human_accounts(member_id, role) VALUES (?1, ?2)",
            params![id, role],
        )?;
        let is_admin = i64::from(role == "admin");
        // Join all active public non-DM channels so the human member can participate right away.
        tx.execute(
            "INSERT OR IGNORE INTO channel_members(channel_id, member_id, is_admin)
             SELECT c.id, ?1, ?2 FROM channels c
             WHERE c.archived_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM deleted_channels x WHERE x.channel_id = c.id)
               AND NOT EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
               AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)
               AND NOT EXISTS (SELECT 1 FROM peer_direct_conversations pd WHERE pd.channel_id = c.id)",
            params![id, is_admin],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn update_human_profile(
        &self,
        member: i64,
        name: Option<&str>,
        handle: Option<&str>,
        description: Option<&str>,
    ) -> std::result::Result<(), HumanAccountError> {
        if let Some(name) = name {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 80 {
                return Err(HumanAccountError::InvalidName);
            }
        }
        if let Some(handle) = handle {
            let clean = handle.trim().trim_start_matches('@');
            if !clean.is_empty() && !valid_handle(clean) {
                return Err(HumanAccountError::InvalidHandle);
            }
        }
        if let Some(description) = description
            && description.trim().chars().count() > 500
        {
            return Err(HumanAccountError::DescriptionTooLong);
        }
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        if let Some(handle) = handle {
            let clean = handle.trim().trim_start_matches('@');
            if !clean.is_empty() {
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM members WHERE handle = ?1 AND id <> ?2)",
                    params![clean, member],
                    |row| row.get(0),
                )?;
                if taken {
                    return Err(HumanAccountError::HandleTaken);
                }
                tx.execute(
                    "UPDATE members SET handle = ?1 WHERE id = ?2 AND kind = 'human'",
                    params![clean, member],
                )?;
            }
        }
        let changed = tx.execute(
            "UPDATE members
             SET display_name = coalesce(?2, display_name),
                 description = coalesce(?3, description)
             WHERE id = ?1 AND kind = 'human'",
            params![member, name.map(str::trim), description.map(str::trim)],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
        tx.commit()?;
        Ok(())
    }

    pub fn archive_human(&self, actor: i64, member: i64) -> Result<()> {
        if actor != LOCAL_MEMBER_ID {
            return Err(invalid(
                "Only the workspace owner can archive human accounts.",
            ));
        }
        if member == LOCAL_MEMBER_ID {
            return Err(invalid("The workspace owner account cannot be archived."));
        }
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE human_accounts SET archived_at = CURRENT_TIMESTAMP
             WHERE member_id = ?1 AND archived_at IS NULL",
            [member],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "UPDATE active_session SET member_id = ?1 WHERE singleton = 1 AND member_id = ?2",
            params![LOCAL_MEMBER_ID, member],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Open (or create) a direct message conversation between any two active members:
    /// human <-> human, owner <-> agent, or secondary human <-> agent.
    pub fn open_direct_conversation_between(&self, actor: i64, peer: i64) -> Result<i64> {
        if actor == peer {
            return Err(invalid("Cannot open a direct conversation with yourself."));
        }
        let peer_kind: String = self.0.query_row(
            "SELECT m.kind FROM members m
             LEFT JOIN human_accounts h ON h.member_id = m.id
             WHERE m.id = ?1
               AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = m.id)
               AND h.archived_at IS NULL",
            [peer],
            |row| row.get(0),
        )?;
        let actor_kind: String = self.0.query_row(
            "SELECT m.kind FROM members m
             LEFT JOIN human_accounts h ON h.member_id = m.id
             WHERE m.id = ?1
               AND NOT EXISTS (SELECT 1 FROM archived_agents a WHERE a.member_id = m.id)
               AND h.archived_at IS NULL",
            [actor],
            |row| row.get(0),
        )?;
        // Preserve canonical direct_conversations table for owner <-> agent DMs.
        if actor == LOCAL_MEMBER_ID && peer_kind == "agent" {
            return self.open_direct_conversation(peer);
        }
        if peer == LOCAL_MEMBER_ID && actor_kind == "agent" {
            return self.open_direct_conversation(actor);
        }
        let (a, b) = if actor < peer {
            (actor, peer)
        } else {
            (peer, actor)
        };
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        if let Some(existing) = tx
            .query_row(
                "SELECT channel_id FROM peer_direct_conversations WHERE member_a = ?1 AND member_b = ?2",
                params![a, b],
                |row| row.get(0),
            )
            .optional()?
        {
            tx.commit()?;
            return Ok(existing);
        }
        let internal_name = format!("\x1fdm:{a}:{b}");
        tx.execute("INSERT INTO channels(name) VALUES (?1)", [&internal_name])?;
        let channel_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO peer_direct_conversations(channel_id, member_a, member_b) VALUES (?1, ?2, ?3)",
            params![channel_id, a, b],
        )?;
        tx.commit()?;
        Ok(channel_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_accounts_support_peer_dms_visibility_and_account_limit() {
        let db = Workspace::open(":memory:").unwrap();
        let alice = db
            .register_human("alice", "Alice Chen", "Design lead", "admin")
            .unwrap();
        let bob = db
            .register_human("bob", "Bob Park", "Backend engineer", "member")
            .unwrap();
        assert_eq!(db.human_accounts().unwrap().len(), 3);

        // Owner <-> Alice DM
        let owner_alice_dm = db
            .open_direct_conversation_between(LOCAL_MEMBER_ID, alice)
            .unwrap();
        // Alice <-> Bob DM (private between Alice and Bob; owner cannot read it!)
        let alice_bob_dm = db.open_direct_conversation_between(alice, bob).unwrap();
        assert!(db.member_can_read_channel(alice, alice_bob_dm).unwrap());
        assert!(db.member_can_read_channel(bob, alice_bob_dm).unwrap());
        assert!(
            !db.member_can_read_channel(LOCAL_MEMBER_ID, alice_bob_dm)
                .unwrap()
        );

        // Channels view shows the peer's display name and handle for each participant
        let alice_channels = db.channels_as(alice).unwrap();
        let bob_view = alice_channels
            .iter()
            .find(|c| c.id == alice_bob_dm)
            .unwrap();
        assert_eq!(bob_view.name, "Bob Park");
        assert_eq!(bob_view.direct_handle.as_deref(), Some("bob"));

        let bob_channels = db.channels_as(bob).unwrap();
        let alice_view = bob_channels.iter().find(|c| c.id == alice_bob_dm).unwrap();
        assert_eq!(alice_view.name, "Alice Chen");
        assert_eq!(alice_view.direct_handle.as_deref(), Some("alice"));

        // Posting a DM between Alice and Bob creates unread activity for Bob
        db.post_message_as(alice_bob_dm, None, "Ready for review?", alice)
            .unwrap();
        let bob_unread = db.unread_conversations(bob).unwrap();
        assert!(
            bob_unread
                .iter()
                .any(|u| u.channel_id == alice_bob_dm && u.count == 1)
        );
        assert!(db.unread_conversations(LOCAL_MEMBER_ID).unwrap().is_empty());

        // Switching active session persists and resets on archive
        db.set_active_human(alice).unwrap();
        assert_eq!(db.active_human_id().unwrap(), alice);
        db.archive_human(LOCAL_MEMBER_ID, alice).unwrap();
        assert_eq!(db.active_human_id().unwrap(), LOCAL_MEMBER_ID);

        // Owner <-> Owner DM is rejected; owner archive is rejected
        assert!(
            db.open_direct_conversation_between(LOCAL_MEMBER_ID, LOCAL_MEMBER_ID)
                .is_err()
        );
        assert!(db.archive_human(LOCAL_MEMBER_ID, LOCAL_MEMBER_ID).is_err());

        // Re-opening existing DM returns the same channel
        assert_eq!(
            db.open_direct_conversation_between(LOCAL_MEMBER_ID, bob)
                .unwrap(),
            db.open_direct_conversation_between(bob, LOCAL_MEMBER_ID)
                .unwrap()
        );
        let _ = owner_alice_dm;

        // Enforce 5 active human accounts limit (currently owner + bob = 2)
        db.register_human("carol", "Carol", "", "member").unwrap();
        db.register_human("dave", "Dave", "", "member").unwrap();
        db.register_human("erin", "Erin", "", "member").unwrap();
        assert!(matches!(
            db.register_human("frank", "Frank", "", "member"),
            Err(HumanAccountError::AccountLimitReached)
        ));
    }
}
