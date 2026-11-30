mod appearance;
mod artifact_activity;
mod artifact_attachment_sources;
mod artifact_backlinks;
mod artifact_discussions;
mod artifact_feedback_reads;
mod artifact_management;
mod artifact_review_drafts;
mod artifact_settlement;
mod artifacts;
mod channel_announcements;
mod channel_files;
mod channel_membership;
mod forward_bundles;
mod hosted_import;
mod hosted_links;
mod human_accounts;
mod message_reactions;
mod notification_preferences;
mod thread_outline;
mod workspace_profile;

pub use appearance::{AppearanceMode, MessageTextSize, WorkspaceTheme};
pub use channel_files::{ChannelFile, ChannelFileCursor, ChannelFilePage};
pub use channel_membership::ChannelMember;
pub use forward_bundles::{
    FORWARD_BUNDLE_LIMIT, FORWARD_DESTINATION_LIMIT, ForwardBundle, ForwardDestination,
};
pub use hosted_import::{HostedImportReport, import_hosted_workspace};
pub use human_accounts::{HumanAccount, HumanAccountError, MAX_HUMAN_ACCOUNTS, MemberSummary};
pub use message_reactions::MessageReaction;
pub use notification_preferences::NotificationLevel;
pub use thread_outline::{ThreadOutlineItem, ThreadOutlinePage, ThreadOutlineSlice};
pub use workspace_profile::{WorkspaceAvatar, WorkspaceAvatarChange, WorkspaceProfile};

use std::{
    collections::{HashMap, HashSet},
    io::{self, Read},
    path::Path,
    time::Duration,
};

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Result, Transaction, TransactionBehavior, params};

use crate::agent_runtime::{AgentWake, RuntimeConfig, RuntimeSummary, WakeState};
use crate::quote_reply::{self, QuoteReference};
use crate::reminders::{
    CalendarRepeat, Reminder, ReminderAnchor, ReminderChange, ReminderEvent, ReminderTrigger,
    Repeat, TRIGGER_DETAILS_MAX_BYTES, TRIGGER_HISTORY_SECONDS, TriggerEntry, TriggerLevel,
    validate_trigger_key,
};

pub fn message_excerpt(body: &str, limit: usize) -> String {
    use pulldown_cmark::{Event, Parser};
    let mut plain = String::new();
    for event in Parser::new(body) {
        match event {
            Event::Text(text) | Event::Code(text) => plain.push_str(&text),
            Event::SoftBreak | Event::HardBreak | Event::End(_) => plain.push(' '),
            _ => {}
        }
    }
    let one_line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = one_line.chars();
    let mut excerpt = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        excerpt.push('…');
    }
    excerpt
}

#[derive(Clone)]
pub struct Channel {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub archived: bool,
    pub private: bool,
    pub pinned: bool,
    pub sidebar_section: Option<i64>,
    pub direct_handle: Option<String>,
    pub announcement: Option<ChannelAnnouncement>,
}

#[derive(Clone)]
pub struct ChannelAnnouncement {
    pub artifact: i64,
    pub title: String,
    pub revision: i64,
}

impl Channel {
    pub fn label(&self) -> String {
        if self.direct_handle.is_some() {
            self.name.clone()
        } else {
            format!("#{}", self.name)
        }
    }

    pub fn reference(&self) -> String {
        self.direct_handle.as_ref().map_or_else(
            || format!("#{}", self.name),
            |handle| format!("dm:@{handle}"),
        )
    }
}

pub struct SidebarSection {
    pub id: i64,
    pub name: String,
}

#[derive(Clone)]
pub struct Message {
    pub id: i64,
    pub body: String,
    pub replies: i64,
    pub time: String,
    pub edited: bool,
    pub deleted: bool,
    pub saved: bool,
    pub attachments: Vec<Attachment>,
    pub reactions: Vec<MessageReaction>,
    pub forwarded_from: Option<ForwardSource>,
    pub forwarded_snapshot: Option<String>,
    pub forwarded_bundle: Option<ForwardBundle>,
    pub author: Member,
}

pub struct QuoteSource {
    pub id: i64,
    pub parent: Option<i64>,
    pub author: String,
    pub time: String,
}

#[derive(Clone, Copy, Default)]
pub enum HistorySlice {
    #[default]
    Latest,
    Before(i64),
    After(i64),
    UnreadAfter(i64),
    Through(i64),
    Exact(i64),
}

pub struct MessagePage {
    pub messages: Vec<Message>,
    pub has_older: bool,
    pub has_newer: bool,
}

const VISIBLE_HISTORY_MESSAGE: &str = "(m.deleted_at IS NULL OR (m.parent_id IS NULL AND (
    EXISTS (SELECT 1 FROM messages r WHERE r.channel_id = m.channel_id
            AND r.parent_id = m.id AND r.deleted_at IS NULL)
    OR EXISTS (SELECT 1 FROM drafts d WHERE d.channel_id = m.channel_id AND d.parent_id = m.id)
)))";

pub(crate) const LOCAL_MEMBER_ID: i64 = 1;

fn require_channel_owner(member: i64) -> Result<()> {
    if member != LOCAL_MEMBER_ID {
        return Err(artifacts::invalid(
            "Only the workspace owner can manage channels.",
        ));
    }
    Ok(())
}

fn validated_channel_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.contains(char::is_control) {
        return Err(artifacts::invalid(
            "Enter a channel name between 1 and 64 characters without control characters.",
        ));
    }
    Ok(name)
}
const NEXT_TASK_ID: &str = "(max(coalesce((SELECT max(id) FROM tasks), 0),
    (SELECT last_deleted FROM task_id_floor)) + 1)";

const TASK_WAKE_TRIGGERS: &str = "CREATE TRIGGER agent_wake_task_comment AFTER INSERT ON task_comments
                 BEGIN
                     INSERT INTO agent_wakes(member_id, channel_id, kind, task_id, comment_id)
                     SELECT f.member_id, t.channel_id, 'task_comment', NEW.task_id, NEW.id
                     FROM task_follows f JOIN agent_runtime_configs config ON config.member_id = f.member_id
                     JOIN tasks t ON t.id = f.task_id LEFT JOIN direct_conversations dm ON dm.channel_id = t.channel_id
                     WHERE f.task_id = NEW.task_id AND f.member_id <> NEW.author_id AND config.wake_on_task_comment
                       AND (dm.channel_id IS NULL OR f.member_id = dm.member_id);
                 END;
                 CREATE TRIGGER agent_wake_task_unfollow AFTER DELETE ON task_follows
                 BEGIN
                     DELETE FROM agent_wakes WHERE member_id = OLD.member_id AND task_id = OLD.task_id AND kind = 'task_comment';
                 END;";

const AGENT_WAKE_TRIGGERS: &str = "CREATE TRIGGER agent_wake_direct AFTER INSERT ON messages WHEN NEW.author_id = 1
                 BEGIN
                     INSERT INTO agent_wakes(member_id, channel_id, kind, message_id)
                     SELECT dm.member_id, NEW.channel_id, 'direct', NEW.id
                     FROM direct_conversations dm JOIN agent_runtime_configs config ON config.member_id = dm.member_id
                     WHERE dm.channel_id = NEW.channel_id AND config.wake_on_direct;
                 END;
                 CREATE TRIGGER agent_wake_delete_message AFTER UPDATE OF deleted_at ON messages WHEN NEW.deleted_at IS NOT NULL
                 BEGIN
                     DELETE FROM agent_wakes WHERE message_id = NEW.id;
                 END;
                 CREATE TRIGGER agent_wake_unassign AFTER UPDATE OF assignee_id ON tasks WHEN NEW.assignee_id IS NOT OLD.assignee_id
                 BEGIN
                     DELETE FROM agent_wakes WHERE kind = 'assignment' AND task_id = NEW.id AND member_id IS NOT NEW.assignee_id;
                 END;
                 CREATE TRIGGER agent_wake_thread_reply AFTER INSERT ON messages WHEN NEW.parent_id IS NOT NULL
                 BEGIN
                     INSERT INTO agent_wakes(member_id, channel_id, kind, message_id)
                     SELECT f.member_id, NEW.channel_id, 'thread', NEW.id
                     FROM thread_follows f JOIN agent_runtime_configs config ON config.member_id = f.member_id
                     WHERE f.root_id = NEW.parent_id AND f.channel_id = NEW.channel_id
                         AND f.member_id <> NEW.author_id AND config.wake_on_thread_reply
                         AND NOT EXISTS (SELECT 1 FROM direct_conversations WHERE channel_id = NEW.channel_id);
                 END;
                 CREATE TRIGGER agent_wake_unfollow AFTER DELETE ON thread_follows
                 BEGIN
                     DELETE FROM agent_wakes WHERE member_id = OLD.member_id AND kind = 'thread'
                         AND message_id IN (SELECT id FROM messages WHERE channel_id = OLD.channel_id AND parent_id = OLD.root_id);
                 END;";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: i64,
    pub display_name: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MemberDirectoryScope {
    #[default]
    All,
    Humans,
    Agents,
}

#[derive(Clone)]
pub struct AgentIdentity {
    pub handle: String,
    pub member: Member,
    pub description: String,
}

pub struct ArchivedAgent {
    pub identity: AgentIdentity,
    pub archived_at: String,
    pub conversation: Option<i64>,
}

#[derive(Debug)]
pub enum AgentProfileError {
    InvalidHandle,
    InvalidName,
    InvalidDescription,
    HandleTaken,
    Storage(rusqlite::Error),
}

impl std::fmt::Display for AgentProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHandle => f.write_str(
                "Use 1 to 48 lowercase letters, digits, hyphens, or underscores for the handle.",
            ),
            Self::InvalidName => f.write_str("Enter a display name between 1 and 64 characters."),
            Self::InvalidDescription => {
                f.write_str("Enter a description of at most 2,000 characters.")
            }
            Self::HandleTaken => f.write_str("An agent already uses that handle."),
            Self::Storage(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for AgentProfileError {}

impl From<rusqlite::Error> for AgentProfileError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error)
    }
}

enum PostOrigin<'a> {
    Composer {
        as_task: bool,
    },
    Draft {
        author: i64,
        as_task: bool,
        file_ids: &'a [i64],
        quote: Option<(i64, &'a str)>,
    },
    External {
        author: i64,
        attachment_ids: &'a [i64],
    },
}

enum TaskCommentFiles<'a> {
    Uploads(&'a [i64]),
    Draft(&'a [i64]),
}

#[derive(Clone)]
pub struct ForwardSource {
    pub message_id: i64,
    pub channel_id: i64,
    pub parent_id: Option<i64>,
    pub channel_name: String,
    pub available: bool,
}

pub const QUICK_REACTIONS: [(&str, &str, &str); 8] = [
    ("thumbs_up", "👍", "Thumbs up"),
    ("heart", "❤️", "Heart"),
    ("party_popper", "🎉", "Party popper"),
    ("eyes", "👀", "Eyes"),
    ("fire", "🔥", "Fire"),
    ("joy", "😂", "Laugh"),
    ("check_mark", "✅", "Check mark"),
    ("beers", "🍻", "Cheers"),
];

#[derive(Clone)]
pub struct Attachment {
    pub id: i64,
    pub name: String,
}

pub struct UnreadConversation {
    pub channel_id: i64,
    pub parent_id: Option<i64>,
    pub count: i64,
    pub activity_count: i64,
    pub has_muted_mention: bool,
    pub activity_through: Option<i64>,
    pub activity_at: Option<i64>,
    pub first_activity: Option<i64>,
    pub manually_unread: bool,
}

impl UnreadConversation {
    pub fn in_inbox(&self) -> bool {
        self.activity_through.is_some()
    }
}

pub struct InboxMention {
    pub channel_id: i64,
    pub target: MentionTarget,
    pub author: String,
    pub body: String,
    pub unread: bool,
}

#[derive(Clone, Copy)]
pub enum MentionTarget {
    Message { id: i64, parent: Option<i64> },
    TaskComment { id: i64, task: i64 },
}

pub struct ThreadFollow {
    pub channel_id: i64,
    pub root_id: i64,
    pub reason: String,
    pub body: String,
}

pub struct PendingAttachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub const ATTACHMENT_LIMIT: usize = 16 * 1024 * 1024;
pub const ATTACHMENT_COUNT: usize = 8;
pub const ATTACHMENT_TOTAL: usize = 32 * 1024 * 1024;

impl PendingAttachment {
    pub fn read(path: &Path, remaining: usize) -> io::Result<Self> {
        let limit = ATTACHMENT_LIMIT.min(remaining);
        let metadata = std::fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::other("Select a regular file."));
        }
        let too_large = || {
            io::Error::other("Attachments are limited to 16 MiB per file and 32 MiB per message.")
        };
        if metadata.len() > limit as u64 {
            return Err(too_large());
        }
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("The file has no name."))?
            .to_string_lossy()
            .into_owned();
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(too_large());
        }
        Ok(Self { name, bytes })
    }
}

#[derive(Clone)]
pub struct DraftAttachment {
    pub id: i64,
    pub name: String,
    pub byte_count: usize,
}

pub struct Task {
    pub id: i64,
    pub channel_id: i64,
    pub title: String,
    pub status: String,
    pub source_message_id: Option<i64>,
    pub description: String,
    pub created_by: i64,
    pub assignee: Option<Member>,
    pub revision: i64,
    pub assignment_reason: Option<String>,
}

pub struct TaskAssignment<'a> {
    pub expected_assignee: Option<i64>,
    pub expected_revision: Option<i64>,
    pub assignee: Option<i64>,
    pub reason: Option<&'a str>,
}

pub struct TaskRevision {
    pub revision: i64,
    pub time: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub assignee: Option<String>,
    pub assignment_reason: Option<String>,
}

pub const TASK_STATUSES: [(&str, &str); 5] = [
    ("backlog", "Backlog"),
    ("todo", "Todo"),
    ("in_progress", "In progress"),
    ("done", "Done"),
    ("closed", "Closed"),
];

pub fn task_status_label(status: &str) -> &str {
    TASK_STATUSES
        .iter()
        .find(|(key, _)| *key == status)
        .map_or("In review", |(_, label)| *label)
}

pub struct TaskStatusChange {
    pub status: String,
    pub reason: Option<String>,
    pub time: String,
}

pub struct TaskComment {
    pub id: i64,
    pub author_id: i64,
    pub author: String,
    pub body: String,
    pub time: String,
    pub edited: bool,
    pub attachments: Vec<Attachment>,
}

pub struct TaskFollow {
    pub channel_id: i64,
    pub task_id: i64,
    pub title: String,
    pub unread: i64,
    pub activity_through: Option<i64>,
    pub activity_at: Option<i64>,
}

pub struct MessagePreview {
    pub id: i64,
    pub channel_id: i64,
    pub parent_id: Option<i64>,
    pub body: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchSort {
    #[default]
    Relevant,
    Recent,
}

pub struct MessageSearch<'a> {
    pub member: i64,
    pub query: &'a str,
    pub channel: Option<i64>,
    pub thread: Option<i64>,
    pub sender: Option<i64>,
    pub sort: SearchSort,
    pub limit: u32,
    pub dates: &'a SearchDates,
    pub offset: u32,
    pub cursor: Option<&'a SearchCursor>,
}

pub struct SearchCursor {
    created_at: String,
    id: i64,
}

impl SearchCursor {
    pub fn parse(value: &str) -> std::result::Result<Self, String> {
        let invalid = || "Use the nextCursor value printed by a recent search.".to_owned();
        let (timestamp, id) = value.split_once('/').ok_or_else(invalid)?;
        let id = id
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(invalid)?;
        let created_at = NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%SZ")
            .ok()
            .filter(|time| (0..=9999).contains(&time.year()))
            .ok_or_else(invalid)?
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        Ok(Self { created_at, id })
    }
}

impl std::fmt::Display for SearchCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}Z/{}", self.created_at.replacen(' ', "T", 1), self.id)
    }
}

pub struct MessageSearchPage {
    pub hits: Vec<MessagePreview>,
    pub has_more: bool,
    pub next_cursor: Option<SearchCursor>,
}

#[derive(Default)]
pub struct SearchDates {
    after: Option<String>,
    before: Option<String>,
}

impl SearchDates {
    pub fn parse(after: &str, before: &str) -> std::result::Result<Self, String> {
        let after = parse_search_bound(after, "After")?;
        let before = parse_search_bound(before, "Before")?;
        if matches!((after, before), (Some(after), Some(before)) if after >= before) {
            return Err("Before must be later than After.".into());
        }
        Ok(Self {
            after: after
                .map(|time| sqlite_search_bound(time, "After"))
                .transpose()?,
            before: before
                .map(|time| sqlite_search_bound(time, "Before"))
                .transpose()?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.after.is_none() && self.before.is_none()
    }
}

fn parse_search_bound(
    raw: &str,
    label: &str,
) -> std::result::Result<Option<DateTime<Utc>>, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let parsed = if value.len() == 10 {
        NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .map(|time| time.and_utc())
    } else {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|time| time.to_utc())
    };
    parsed.map(Some).ok_or_else(|| {
        format!(
            "{label} must be a UTC date (YYYY-MM-DD) or an RFC 3339 timestamp with a time zone."
        )
    })
}

fn sqlite_search_bound(time: DateTime<Utc>, label: &str) -> std::result::Result<String, String> {
    // Message timestamps have whole-second precision. Both comparisons retain their
    // inclusive or exclusive behavior by rounding fractional bounds up to the next second.
    let seconds = time.timestamp() + i64::from(time.timestamp_subsec_nanos() != 0);
    DateTime::from_timestamp(seconds, 0)
        .filter(|time| (0..=9999).contains(&time.year()))
        .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string())
        .ok_or_else(|| format!("{label} is outside the supported date range."))
}

pub struct Draft {
    pub channel_id: i64,
    pub parent_id: Option<i64>,
    pub task_id: Option<i64>,
    pub body: String,
    pub files: Vec<DraftAttachment>,
}

impl Draft {
    pub fn target(&self) -> DraftTarget {
        self.task_id
            .map_or(DraftTarget::Conversation(self.parent_id), DraftTarget::Task)
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub enum DraftTarget {
    Conversation(Option<i64>),
    Task(i64),
}

impl DraftTarget {
    fn ids(self) -> (Option<i64>, Option<i64>) {
        match self {
            Self::Conversation(parent) => (parent, None),
            Self::Task(task) => (None, Some(task)),
        }
    }
}

pub struct Workspace(pub(crate) Connection);

impl Workspace {
    const APPLICATION_ID: i64 = 0x5241_4654;

    pub(crate) fn is_workspace_file(path: &Path) -> Result<bool> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Self::is_workspace_connection(&db)
    }

    pub(crate) fn is_workspace_connection(db: &Connection) -> Result<bool> {
        let identity: i64 = db.pragma_query_value(None, "application_id", |row| row.get(0))?;
        if identity == Self::APPLICATION_ID {
            return Ok(true);
        }
        if identity != 0 {
            return Ok(false);
        }
        // Workspaces written before application IDs were introduced keep their table signature.
        db.query_row(
            "SELECT count(*) = 4 FROM sqlite_schema
             WHERE type = 'table' AND name IN ('channels', 'messages', 'tasks', 'members')",
            [],
            |row| row.get(0),
        )
    }

    pub fn data_version(&self) -> Result<i64> {
        self.0
            .pragma_query_value(None, "data_version", |row| row.get(0))
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.create_scalar_function(
            "raft_has_mention",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
                | rusqlite::functions::FunctionFlags::SQLITE_DIRECTONLY,
            |args| {
                let handle = args.get::<Option<String>>(1)?;
                let Some(handle) = handle else {
                    return Ok(false);
                };
                let body: String = args.get(0)?;
                Ok(crate::mentions::handles(&body).contains(&handle))
            },
        )?;
        artifact_backlinks::register_functions(&db)?;
        db.create_scalar_function(
            "raft_contains_ci",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
                | rusqlite::functions::FunctionFlags::SQLITE_DIRECTONLY,
            |args| {
                Ok(args
                    .get::<String>(0)?
                    .to_lowercase()
                    .contains(&args.get::<String>(1)?))
            },
        )?;
        let migration = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migration.execute_batch(
            "CREATE TABLE IF NOT EXISTS channels (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK(length(trim(name)) > 0)
             );
             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY,
                 channel_id INTEGER NOT NULL REFERENCES channels(id),
                 parent_id INTEGER,
                 body TEXT NOT NULL CHECK(length(trim(body)) > 0),
                 created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 UNIQUE(channel_id, id),
                 FOREIGN KEY(channel_id, parent_id) REFERENCES messages(channel_id, id)
             );
             CREATE TABLE IF NOT EXISTS tasks (
                 id INTEGER PRIMARY KEY,
                 channel_id INTEGER NOT NULL REFERENCES channels(id),
                 title TEXT NOT NULL CHECK(length(trim(title)) > 0),
                 status TEXT NOT NULL DEFAULT 'todo'
                     CHECK(status IN ('backlog','todo','in_progress','in_review','done','closed'))
             );
             CREATE INDEX IF NOT EXISTS channel_tasks ON tasks(channel_id, id);
             CREATE INDEX IF NOT EXISTS message_timeline ON messages(channel_id, parent_id, id);
             INSERT INTO channels(name) SELECT 'general' WHERE NOT EXISTS (SELECT 1 FROM channels);",
        )?;
        let version: i64 = migration.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            migration.execute_batch(
                "CREATE VIRTUAL TABLE message_search USING fts5(
                     body, content='messages', content_rowid='id', tokenize='unicode61'
                 );
                 CREATE TRIGGER message_search_insert AFTER INSERT ON messages BEGIN
                     INSERT INTO message_search(rowid, body) VALUES (new.id, new.body);
                 END;
                 CREATE TRIGGER message_search_delete AFTER DELETE ON messages BEGIN
                     INSERT INTO message_search(message_search, rowid, body)
                         VALUES ('delete', old.id, old.body);
                 END;
                 CREATE TRIGGER message_search_update AFTER UPDATE OF body ON messages BEGIN
                     INSERT INTO message_search(message_search, rowid, body)
                         VALUES ('delete', old.id, old.body);
                     INSERT INTO message_search(rowid, body) VALUES (new.id, new.body);
                 END;
                 INSERT INTO message_search(message_search) VALUES ('rebuild');
                 PRAGMA user_version = 1;",
            )?;
        }
        if version < 2 {
            migration.execute_batch(
                "ALTER TABLE messages ADD COLUMN edited_at TEXT;
                 PRAGMA user_version = 2;",
            )?;
        }
        if version < 3 {
            migration.execute_batch(
                "CREATE TABLE drafts (
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     parent_id INTEGER,
                     body TEXT NOT NULL CHECK(length(body) > 0),
                     FOREIGN KEY(channel_id, parent_id) REFERENCES messages(channel_id, id)
                         ON DELETE CASCADE
                 );
                 CREATE UNIQUE INDEX draft_conversation ON drafts(channel_id, ifnull(parent_id, 0));
                 PRAGMA user_version = 3;",
            )?;
        }
        if version < 4 {
            migration.execute_batch(
                "ALTER TABLE drafts ADD COLUMN updated_at REAL;
                 PRAGMA user_version = 4;",
            )?;
        }
        if version < 5 {
            migration.execute_batch(
                "ALTER TABLE messages ADD COLUMN deleted_at TEXT;
                 PRAGMA user_version = 5;",
            )?;
        }
        if version < 6 {
            migration.execute_batch(
                "CREATE TABLE task_status_history (
                     id INTEGER PRIMARY KEY,
                     task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                     status TEXT NOT NULL,
                     reason TEXT,
                     created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE INDEX task_status_history_task ON task_status_history(task_id, id);
                 PRAGMA user_version = 6;",
            )?;
        }
        if version < 7 {
            migration.execute_batch(
                "ALTER TABLE tasks ADD COLUMN source_message_id INTEGER REFERENCES messages(id);
                 PRAGMA user_version = 7;",
            )?;
        }
        if version < 8 {
            migration.execute_batch(
                "ALTER TABLE channels ADD COLUMN description TEXT NOT NULL DEFAULT '';
                 PRAGMA user_version = 8;",
            )?;
        }
        if version < 9 {
            migration.execute_batch(
                "ALTER TABLE channels ADD COLUMN archived_at TEXT;
                 PRAGMA user_version = 9;",
            )?;
        }
        if version < 10 {
            migration.execute_batch(
                "CREATE TABLE saved_messages (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     message_id INTEGER NOT NULL UNIQUE REFERENCES messages(id) ON DELETE CASCADE
                 );
                 CREATE TRIGGER saved_message_delete AFTER UPDATE OF deleted_at ON messages
                 WHEN new.deleted_at IS NOT NULL BEGIN
                     DELETE FROM saved_messages WHERE message_id = new.id;
                 END;
                 PRAGMA user_version = 10;",
            )?;
        }
        if version < 11 {
            migration.execute_batch(
                "CREATE TABLE attachments (
                     id INTEGER PRIMARY KEY,
                     message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                     name TEXT NOT NULL,
                     bytes BLOB NOT NULL
                 );
                 CREATE INDEX attachments_by_message ON attachments(message_id, id);
                 CREATE TRIGGER attachment_message_delete AFTER UPDATE OF deleted_at ON messages
                 WHEN new.deleted_at IS NOT NULL BEGIN
                     DELETE FROM attachments WHERE message_id = new.id;
                 END;
                 PRAGMA user_version = 11;",
            )?;
        }
        if version < 12 {
            migration.execute_batch(message_reactions::LEGACY_REACTIONS_SCHEMA)?;
            migration.pragma_update(None, "user_version", 12)?;
        }
        if version < 13 {
            migration.execute_batch(
                "ALTER TABLE messages ADD COLUMN forwarded_from_id INTEGER REFERENCES messages(id);
                 PRAGMA user_version = 13;",
            )?;
        }
        if version < 14 {
            migration.execute_batch(
                "ALTER TABLE tasks ADD COLUMN description TEXT NOT NULL DEFAULT '';
                 PRAGMA user_version = 14;",
            )?;
        }
        if version < 15 {
            migration.execute_batch(
                "CREATE TABLE pinned_channels (
                     channel_id INTEGER PRIMARY KEY REFERENCES channels(id) ON DELETE CASCADE
                 );
                 PRAGMA user_version = 15;",
            )?;
        }
        if version < 16 {
            migration.execute_batch(
                "CREATE TABLE sidebar_sections (
                     id INTEGER PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK(length(trim(name)) > 0)
                 );
                 ALTER TABLE channels ADD COLUMN sidebar_section_id INTEGER
                     REFERENCES sidebar_sections(id) ON DELETE SET NULL;
                 PRAGMA user_version = 16;",
            )?;
        }
        if version < 17 {
            migration.execute_batch(
                "CREATE TABLE members (
                     id INTEGER PRIMARY KEY,
                     display_name TEXT NOT NULL CHECK(length(trim(display_name)) > 0),
                     kind TEXT NOT NULL CHECK(kind IN ('human', 'agent'))
                 );
                 INSERT INTO members(id, display_name, kind) VALUES (1, 'You', 'human');
                 ALTER TABLE messages ADD COLUMN author_id INTEGER REFERENCES members(id);
                 UPDATE messages SET author_id = 1;
                 PRAGMA user_version = 17;",
            )?;
        }
        if version < 18 {
            migration.execute_batch(
                "ALTER TABLE tasks ADD COLUMN created_by INTEGER REFERENCES members(id);
                 ALTER TABLE tasks ADD COLUMN assignee_id INTEGER REFERENCES members(id);
                 UPDATE tasks SET created_by = 1;
                 PRAGMA user_version = 18;",
            )?;
        }
        if version < 19 {
            migration.execute_batch(
                "CREATE TABLE task_comments (
                     id INTEGER PRIMARY KEY,
                     task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                     author_id INTEGER NOT NULL REFERENCES members(id),
                     body TEXT NOT NULL CHECK(length(trim(body)) > 0),
                     created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );
                 CREATE INDEX task_comments_by_task ON task_comments(task_id, id);
                 PRAGMA user_version = 19;",
            )?;
        }
        if version < 20 {
            migration.execute_batch(
                "ALTER TABLE members ADD COLUMN handle TEXT COLLATE NOCASE;
                 CREATE UNIQUE INDEX members_handle ON members(handle) WHERE handle IS NOT NULL;
                 PRAGMA user_version = 20;",
            )?;
        }
        if version < 21 {
            migration.execute_batch(
                "CREATE TABLE direct_conversations (
                     channel_id INTEGER PRIMARY KEY REFERENCES channels(id) ON DELETE CASCADE,
                     member_id INTEGER NOT NULL UNIQUE REFERENCES members(id)
                 );
                 PRAGMA user_version = 21;",
            )?;
        }
        if version < 22 {
            migration.execute_batch(
                "CREATE TABLE read_positions (
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     parent_key INTEGER NOT NULL,
                     last_message_id INTEGER NOT NULL,
                     PRIMARY KEY(member_id, channel_id, parent_key)
                 );
                 INSERT INTO read_positions(member_id, channel_id, parent_key, last_message_id)
                 SELECT 1, channel_id, coalesce(parent_id, 0), max(id)
                 FROM messages GROUP BY channel_id, parent_id;
                 PRAGMA user_version = 22;",
            )?;
        }
        if version < 23 {
            migration.execute_batch(
                "CREATE TABLE agent_runtime_configs (
                     member_id INTEGER PRIMARY KEY REFERENCES members(id) ON DELETE CASCADE,
                     program TEXT NOT NULL,
                     arguments TEXT NOT NULL,
                     directory TEXT NOT NULL
                 );
                 PRAGMA user_version = 23;",
            )?;
        }
        if version < 24 {
            migration.execute_batch(
                "ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_direct INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE agent_runtime_configs ADD COLUMN wake_cursor INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE agent_runtime_configs ADD COLUMN wake_paused INTEGER NOT NULL DEFAULT 0;
                 CREATE INDEX agent_wake_messages ON messages(channel_id, author_id, id)
                     WHERE deleted_at IS NULL;
                 PRAGMA user_version = 24;",
            )?;
        }
        if version < 25 {
            migration.execute_batch(
                "ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_mention INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_assignment INTEGER NOT NULL DEFAULT 0;
                 CREATE TABLE agent_wakes (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     member_id INTEGER NOT NULL REFERENCES agent_runtime_configs(member_id) ON DELETE CASCADE,
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     kind TEXT NOT NULL,
                     message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
                     task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
                     CHECK ((kind IN ('direct', 'mention') AND message_id IS NOT NULL AND task_id IS NULL)
                         OR (kind = 'assignment' AND message_id IS NULL AND task_id IS NOT NULL))
                 );
                 CREATE INDEX agent_wakes_by_member ON agent_wakes(member_id, id);
                 CREATE INDEX agent_wakes_by_message ON agent_wakes(message_id) WHERE message_id IS NOT NULL;
                 CREATE INDEX agent_wakes_by_task ON agent_wakes(task_id) WHERE task_id IS NOT NULL;
                 INSERT INTO agent_wakes(member_id, channel_id, kind, message_id)
                 SELECT dm.member_id, dm.channel_id, 'direct', m.id
                 FROM agent_runtime_configs config JOIN direct_conversations dm ON dm.member_id = config.member_id
                 JOIN messages m ON m.channel_id = dm.channel_id
                 WHERE config.wake_on_direct AND m.id > config.wake_cursor AND m.author_id = 1 AND m.deleted_at IS NULL
                 ORDER BY m.id;
                 ALTER TABLE agent_runtime_configs DROP COLUMN wake_cursor;
                 DROP INDEX agent_wake_messages;
                 CREATE TRIGGER agent_wake_direct AFTER INSERT ON messages WHEN NEW.author_id = 1
                 BEGIN
                     INSERT INTO agent_wakes(member_id, channel_id, kind, message_id)
                     SELECT dm.member_id, NEW.channel_id, 'direct', NEW.id
                     FROM direct_conversations dm JOIN agent_runtime_configs config ON config.member_id = dm.member_id
                     WHERE dm.channel_id = NEW.channel_id AND config.wake_on_direct;
                 END;
                 CREATE TRIGGER agent_wake_delete_message AFTER UPDATE OF deleted_at ON messages WHEN NEW.deleted_at IS NOT NULL
                 BEGIN
                     DELETE FROM agent_wakes WHERE message_id = NEW.id;
                 END;
                 CREATE TRIGGER agent_wake_unassign AFTER UPDATE OF assignee_id ON tasks WHEN NEW.assignee_id IS NOT OLD.assignee_id
                 BEGIN
                     DELETE FROM agent_wakes WHERE task_id = NEW.id AND member_id IS NOT NEW.assignee_id;
                 END;
                 PRAGMA user_version = 25;",
            )?;
        }
        if version < 26 {
            migration.execute_batch(
                "ALTER TABLE members ADD COLUMN description TEXT NOT NULL DEFAULT '';
                 PRAGMA user_version = 26;",
            )?;
        }
        if version < 27 {
            migration.execute_batch(
                "CREATE TABLE thread_follows (
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     channel_id INTEGER NOT NULL,
                     root_id INTEGER NOT NULL,
                     reason TEXT NOT NULL CHECK (reason IN ('manual', 'replied', 'saved', 'mentioned')),
                     PRIMARY KEY (member_id, root_id),
                     FOREIGN KEY (channel_id, root_id) REFERENCES messages(channel_id, id) ON DELETE CASCADE
                 );
                 INSERT OR IGNORE INTO thread_follows(member_id, channel_id, root_id, reason)
                 SELECT author_id, channel_id, parent_id, 'replied' FROM messages
                 WHERE parent_id IS NOT NULL AND deleted_at IS NULL;
                 INSERT OR IGNORE INTO thread_follows(member_id, channel_id, root_id, reason)
                 SELECT 1, m.channel_id, coalesce(m.parent_id, m.id), 'saved' FROM saved_messages s
                 JOIN messages m ON m.id = s.message_id WHERE m.deleted_at IS NULL;
                 CREATE TRIGGER follow_thread_on_reply AFTER INSERT ON messages WHEN NEW.parent_id IS NOT NULL
                 BEGIN
                     INSERT OR IGNORE INTO thread_follows(member_id, channel_id, root_id, reason)
                     VALUES (NEW.author_id, NEW.channel_id, NEW.parent_id, 'replied');
                 END;
                 CREATE TRIGGER follow_thread_on_save AFTER INSERT ON saved_messages
                 BEGIN
                     INSERT OR IGNORE INTO thread_follows(member_id, channel_id, root_id, reason)
                     SELECT 1, channel_id, coalesce(parent_id, id), 'saved' FROM messages WHERE id = NEW.message_id;
                 END;
                 PRAGMA user_version = 27;",
            )?;
        }
        if version < 28 {
            migration.execute_batch(
                "ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_thread_reply INTEGER NOT NULL DEFAULT 0;
                 DROP TRIGGER agent_wake_direct;
                 DROP TRIGGER agent_wake_delete_message;
                 DROP TRIGGER agent_wake_unassign;
                 ALTER TABLE agent_wakes RENAME TO previous_agent_wakes;
                 CREATE TABLE agent_wakes (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     member_id INTEGER NOT NULL REFERENCES agent_runtime_configs(member_id) ON DELETE CASCADE,
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     kind TEXT NOT NULL,
                     message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
                     task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
                     CHECK ((kind IN ('direct', 'mention', 'thread') AND message_id IS NOT NULL AND task_id IS NULL)
                         OR (kind = 'assignment' AND message_id IS NULL AND task_id IS NOT NULL))
                 );
                 INSERT INTO agent_wakes(id, member_id, channel_id, kind, message_id, task_id)
                 SELECT id, member_id, channel_id, kind, message_id, task_id FROM previous_agent_wakes;
                 INSERT INTO sqlite_sequence(name, seq)
                 SELECT 'agent_wakes', seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
                     AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'agent_wakes');
                 UPDATE sqlite_sequence SET seq = max(seq, coalesce((
                     SELECT seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
                 ), 0)) WHERE name = 'agent_wakes';
                 DROP TABLE previous_agent_wakes;
                 CREATE INDEX agent_wakes_by_member ON agent_wakes(member_id, id);
                 CREATE INDEX agent_wakes_by_message ON agent_wakes(message_id) WHERE message_id IS NOT NULL;
                 CREATE UNIQUE INDEX agent_wake_per_recipient ON agent_wakes(member_id, message_id) WHERE message_id IS NOT NULL;
                 CREATE INDEX agent_wakes_by_task ON agent_wakes(task_id) WHERE task_id IS NOT NULL;
                 CREATE INDEX thread_follows_by_root ON thread_follows(root_id);
                 PRAGMA user_version = 28;",
            )?;
            migration.execute_batch(AGENT_WAKE_TRIGGERS)?;
        }
        if version < 29 {
            migration.execute_batch(
                "CREATE TABLE task_follows (
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                     last_comment_id INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (member_id, task_id)
                 );
                 INSERT INTO task_follows(member_id, task_id, last_comment_id)
                 SELECT participant.member_id, participant.task_id, coalesce((SELECT max(id) FROM task_comments WHERE task_id = participant.task_id), 0)
                 FROM (
                     SELECT created_by AS member_id, id AS task_id FROM tasks WHERE created_by IS NOT NULL
                     UNION SELECT assignee_id, id FROM tasks WHERE assignee_id IS NOT NULL
                     UNION SELECT author_id, task_id FROM task_comments
                 ) participant;
                 CREATE TRIGGER follow_task_on_create AFTER INSERT ON tasks WHEN NEW.created_by IS NOT NULL
                 BEGIN
                     INSERT OR IGNORE INTO task_follows(member_id, task_id) VALUES (NEW.created_by, NEW.id);
                 END;
                 CREATE TRIGGER follow_task_on_assign AFTER UPDATE OF assignee_id ON tasks
                     WHEN NEW.assignee_id IS NOT NULL AND NEW.assignee_id IS NOT OLD.assignee_id
                 BEGIN
                     INSERT OR IGNORE INTO task_follows(member_id, task_id, last_comment_id)
                     SELECT NEW.assignee_id, NEW.id, coalesce((SELECT max(id) FROM task_comments WHERE task_id = NEW.id), 0)
                     WHERE NOT EXISTS (SELECT 1 FROM direct_conversations dm WHERE dm.channel_id = NEW.channel_id
                         AND NEW.assignee_id NOT IN (1, dm.member_id));
                 END;
                 CREATE TRIGGER follow_task_on_comment AFTER INSERT ON task_comments
                 BEGIN
                     INSERT OR IGNORE INTO task_follows(member_id, task_id, last_comment_id)
                     VALUES (NEW.author_id, NEW.task_id, NEW.id);
                 END;
                 PRAGMA user_version = 29;",
            )?;
        }
        if version < 30 {
            migration.execute_batch(
                "ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_task_comment INTEGER NOT NULL DEFAULT 0;
                 DROP TRIGGER agent_wake_direct;
                 DROP TRIGGER agent_wake_delete_message;
                 DROP TRIGGER agent_wake_unassign;
                 DROP TRIGGER agent_wake_thread_reply;
                 DROP TRIGGER agent_wake_unfollow;
                 ALTER TABLE agent_wakes RENAME TO previous_agent_wakes;
                 CREATE TABLE agent_wakes (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     member_id INTEGER NOT NULL REFERENCES agent_runtime_configs(member_id) ON DELETE CASCADE,
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     kind TEXT NOT NULL,
                     message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
                     task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
                     comment_id INTEGER REFERENCES task_comments(id) ON DELETE CASCADE,
                     CHECK ((kind IN ('direct', 'mention', 'thread') AND message_id IS NOT NULL AND task_id IS NULL AND comment_id IS NULL)
                         OR (kind = 'assignment' AND message_id IS NULL AND task_id IS NOT NULL AND comment_id IS NULL)
                         OR (kind = 'task_comment' AND message_id IS NULL AND task_id IS NOT NULL AND comment_id IS NOT NULL))
                 );
                 INSERT INTO agent_wakes(id, member_id, channel_id, kind, message_id, task_id)
                 SELECT id, member_id, channel_id, kind, message_id, task_id FROM previous_agent_wakes;
                 INSERT INTO sqlite_sequence(name, seq)
                 SELECT 'agent_wakes', seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
                     AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'agent_wakes');
                 UPDATE sqlite_sequence SET seq = max(seq, coalesce((
                     SELECT seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
                 ), 0)) WHERE name = 'agent_wakes';
                 DROP TABLE previous_agent_wakes;
                 CREATE INDEX agent_wakes_by_member ON agent_wakes(member_id, id);
                 CREATE INDEX agent_wakes_by_message ON agent_wakes(message_id) WHERE message_id IS NOT NULL;
                 CREATE UNIQUE INDEX agent_wake_per_recipient ON agent_wakes(member_id, message_id) WHERE message_id IS NOT NULL;
                 CREATE INDEX agent_wakes_by_task ON agent_wakes(task_id) WHERE task_id IS NOT NULL;
                 CREATE INDEX agent_wakes_by_comment ON agent_wakes(comment_id) WHERE comment_id IS NOT NULL;
                 CREATE UNIQUE INDEX agent_comment_wake_per_recipient ON agent_wakes(member_id, comment_id) WHERE comment_id IS NOT NULL;
                 CREATE INDEX task_followers_by_task ON task_follows(task_id, member_id);
                 PRAGMA user_version = 30;",
            )?;
            migration.execute_batch(AGENT_WAKE_TRIGGERS)?;
            migration.execute_batch(TASK_WAKE_TRIGGERS)?;
        }
        if version < 31 {
            migration.execute_batch(
                "CREATE VIRTUAL TABLE task_comment_search USING fts5(
                     body, content='task_comments', content_rowid='id', tokenize='unicode61'
                 );
                 INSERT INTO task_comment_search(task_comment_search) VALUES ('rebuild');
                 CREATE TRIGGER task_comment_search_insert AFTER INSERT ON task_comments BEGIN
                     INSERT INTO task_comment_search(rowid, body) VALUES (NEW.id, NEW.body);
                 END;
                 CREATE TRIGGER task_comment_search_delete AFTER DELETE ON task_comments BEGIN
                     INSERT INTO task_comment_search(task_comment_search, rowid, body) VALUES ('delete', OLD.id, OLD.body);
                 END;
                 CREATE TRIGGER task_comment_search_update AFTER UPDATE OF body ON task_comments BEGIN
                     INSERT INTO task_comment_search(task_comment_search, rowid, body) VALUES ('delete', OLD.id, OLD.body);
                     INSERT INTO task_comment_search(rowid, body) VALUES (NEW.id, NEW.body);
                 END;
                 PRAGMA user_version = 31;",
            )?;
        }
        if version < 32 {
            migration.execute_batch(
                "CREATE TABLE reminders (
                     id INTEGER PRIMARY KEY,
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     title TEXT NOT NULL,
                     due_at INTEGER NOT NULL,
                     status TEXT NOT NULL DEFAULT 'scheduled'
                         CHECK(status IN ('scheduled', 'fired', 'acknowledged', 'canceled')),
                     revision INTEGER NOT NULL DEFAULT 1,
                     channel_id INTEGER,
                     message_id INTEGER,
                     FOREIGN KEY(channel_id, message_id) REFERENCES messages(channel_id, id) ON DELETE SET NULL,
                     CHECK((channel_id IS NULL) = (message_id IS NULL))
                 );
                 CREATE INDEX reminders_by_owner ON reminders(member_id, status, due_at);
                 PRAGMA user_version = 32;",
            )?;
        }
        if version < 33 {
            migration.execute_batch(
                "ALTER TABLE reminders ADD COLUMN cadence_seconds INTEGER CHECK(cadence_seconds > 0);
                 ALTER TABLE reminders ADD COLUMN pending_at INTEGER;
                 UPDATE reminders SET pending_at = due_at WHERE status = 'fired';
                 PRAGMA user_version = 33;",
            )?;
        }
        if version < 34 {
            migration.execute_batch(
                "ALTER TABLE agent_runtime_configs ADD COLUMN wake_on_reminder INTEGER NOT NULL DEFAULT 0;
                 DROP TRIGGER agent_wake_direct;
                 DROP TRIGGER agent_wake_delete_message;
                 DROP TRIGGER agent_wake_unassign;
                 DROP TRIGGER agent_wake_thread_reply;
                 DROP TRIGGER agent_wake_unfollow;
                 DROP TRIGGER agent_wake_task_comment;
                 DROP TRIGGER agent_wake_task_unfollow;
                 ALTER TABLE agent_wakes RENAME TO previous_agent_wakes;
                 CREATE TABLE agent_wakes (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     member_id INTEGER NOT NULL REFERENCES agent_runtime_configs(member_id) ON DELETE CASCADE,
                     channel_id INTEGER REFERENCES channels(id) ON DELETE CASCADE,
                     kind TEXT NOT NULL,
                     message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
                     task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
                     comment_id INTEGER REFERENCES task_comments(id) ON DELETE CASCADE,
                     reminder_id INTEGER REFERENCES reminders(id) ON DELETE CASCADE,
                     reminder_revision INTEGER,
                     CHECK ((channel_id IS NOT NULL AND reminder_id IS NULL AND reminder_revision IS NULL AND (
                               (kind IN ('direct', 'mention', 'thread') AND message_id IS NOT NULL AND task_id IS NULL AND comment_id IS NULL)
                               OR (kind = 'assignment' AND message_id IS NULL AND task_id IS NOT NULL AND comment_id IS NULL)
                               OR (kind = 'task_comment' AND message_id IS NULL AND task_id IS NOT NULL AND comment_id IS NOT NULL)))
                         OR (kind = 'reminder' AND channel_id IS NULL AND message_id IS NULL AND task_id IS NULL AND comment_id IS NULL
                             AND reminder_id IS NOT NULL AND reminder_revision IS NOT NULL))
                 );
                 INSERT INTO agent_wakes(id, member_id, channel_id, kind, message_id, task_id, comment_id)
                 SELECT id, member_id, channel_id, kind, message_id, task_id, comment_id FROM previous_agent_wakes;
                 INSERT INTO sqlite_sequence(name, seq)
                 SELECT 'agent_wakes', seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
                     AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'agent_wakes');
                 UPDATE sqlite_sequence SET seq = max(seq, coalesce((
                     SELECT seq FROM sqlite_sequence WHERE name = 'previous_agent_wakes'
                 ), 0)) WHERE name = 'agent_wakes';
                 DROP TABLE previous_agent_wakes;
                 CREATE INDEX agent_wakes_by_member ON agent_wakes(member_id, id);
                 CREATE INDEX agent_wakes_by_message ON agent_wakes(message_id) WHERE message_id IS NOT NULL;
                 CREATE UNIQUE INDEX agent_wake_per_recipient ON agent_wakes(member_id, message_id) WHERE message_id IS NOT NULL;
                 CREATE INDEX agent_wakes_by_task ON agent_wakes(task_id) WHERE task_id IS NOT NULL;
                 CREATE INDEX agent_wakes_by_comment ON agent_wakes(comment_id) WHERE comment_id IS NOT NULL;
                 CREATE UNIQUE INDEX agent_comment_wake_per_recipient ON agent_wakes(member_id, comment_id) WHERE comment_id IS NOT NULL;
                 CREATE UNIQUE INDEX agent_wakes_by_reminder ON agent_wakes(reminder_id) WHERE reminder_id IS NOT NULL;
                 CREATE INDEX scheduled_reminders_by_due ON reminders(due_at) WHERE status = 'scheduled';
                 CREATE TRIGGER agent_wake_reminder AFTER UPDATE OF pending_at ON reminders
                     WHEN NEW.pending_at IS NOT OLD.pending_at
                 BEGIN
                     DELETE FROM agent_wakes WHERE reminder_id = NEW.id;
                     INSERT INTO agent_wakes(member_id, kind, reminder_id, reminder_revision)
                     SELECT NEW.member_id, 'reminder', NEW.id, NEW.revision FROM agent_runtime_configs config
                     WHERE config.member_id = NEW.member_id AND config.wake_on_reminder AND NEW.pending_at IS NOT NULL;
                 END;
                 CREATE TRIGGER agent_wake_reminder_on_new_runtime AFTER INSERT ON agent_runtime_configs WHEN NEW.wake_on_reminder
                 BEGIN
                     INSERT INTO agent_wakes(member_id, kind, reminder_id, reminder_revision)
                     SELECT r.member_id, 'reminder', r.id, r.revision FROM reminders r
                     WHERE r.member_id = NEW.member_id AND r.pending_at IS NOT NULL;
                 END;
                 CREATE TRIGGER agent_wake_reminder_on_enable AFTER UPDATE OF wake_on_reminder ON agent_runtime_configs
                     WHEN NEW.wake_on_reminder AND NOT OLD.wake_on_reminder
                 BEGIN
                     INSERT INTO agent_wakes(member_id, kind, reminder_id, reminder_revision)
                     SELECT r.member_id, 'reminder', r.id, r.revision FROM reminders r
                     WHERE r.member_id = NEW.member_id AND r.pending_at IS NOT NULL;
                 END;
                 PRAGMA user_version = 34;",
            )?;
            migration.execute_batch(AGENT_WAKE_TRIGGERS)?;
            migration.execute_batch(TASK_WAKE_TRIGGERS)?;
        }
        if version < 35 {
            migration.execute_batch(
                "ALTER TABLE reminders ADD COLUMN calendar_rule TEXT;
                 ALTER TABLE reminders ADD COLUMN calendar_zone TEXT CHECK (
                     (calendar_rule IS NULL AND calendar_zone IS NULL)
                     OR (calendar_rule IS NOT NULL AND calendar_zone IS NOT NULL AND cadence_seconds IS NULL));
                 PRAGMA user_version = 35;",
            )?;
        }
        if version < 36 {
            migration.execute_batch(
                "ALTER TABLE members ADD COLUMN send_with_modifier INTEGER NOT NULL DEFAULT 0
                     CHECK (send_with_modifier IN (0, 1));
                 PRAGMA user_version = 36;",
            )?;
        }
        if version < 37 {
            migration.execute_batch(
                "ALTER TABLE drafts RENAME TO old_drafts;
                 CREATE TABLE drafts (
                     id INTEGER PRIMARY KEY,
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     parent_id INTEGER,
                     body TEXT NOT NULL,
                     updated_at REAL,
                     FOREIGN KEY(channel_id, parent_id) REFERENCES messages(channel_id, id) ON DELETE CASCADE
                 );
                 INSERT INTO drafts(channel_id, parent_id, body, updated_at)
                     SELECT channel_id, parent_id, body, updated_at FROM old_drafts;
                 DROP TABLE old_drafts;
                 CREATE UNIQUE INDEX draft_conversation ON drafts(channel_id, ifnull(parent_id, 0));
                 CREATE TABLE draft_attachments (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     draft_id INTEGER NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
                     name TEXT NOT NULL,
                     bytes BLOB NOT NULL
                 );
                 CREATE INDEX draft_attachments_by_draft ON draft_attachments(draft_id, id);
                 PRAGMA user_version = 37;",
            )?;
        }
        if version < 38 {
            migration.execute_batch(
                "DROP TRIGGER attachment_message_delete;
                 ALTER TABLE attachments RENAME TO old_attachments;
                 CREATE TABLE attachments (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
                     staged_channel_id INTEGER REFERENCES channels(id) ON DELETE CASCADE,
                     staged_by INTEGER REFERENCES members(id) ON DELETE CASCADE,
                     name TEXT NOT NULL,
                     bytes BLOB NOT NULL,
                     CHECK ((message_id IS NOT NULL AND staged_channel_id IS NULL AND staged_by IS NULL)
                         OR (message_id IS NULL AND staged_channel_id IS NOT NULL AND staged_by IS NOT NULL))
                 );
                 INSERT INTO attachments(id, message_id, name, bytes)
                     SELECT id, message_id, name, bytes FROM old_attachments;
                 DROP TABLE old_attachments;
                 CREATE INDEX attachments_by_message ON attachments(message_id, id) WHERE message_id IS NOT NULL;
                 CREATE TRIGGER attachment_message_delete AFTER UPDATE OF deleted_at ON messages
                 WHEN new.deleted_at IS NOT NULL BEGIN
                     DELETE FROM attachments WHERE message_id = new.id;
                 END;
                 PRAGMA user_version = 38;",
            )?;
        }
        if version < 39 {
            migration.execute_batch(
                "DROP TRIGGER attachment_message_delete;
                 ALTER TABLE attachments RENAME TO old_attachments;
                 CREATE TABLE attachments (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
                     task_comment_id INTEGER REFERENCES task_comments(id) ON DELETE CASCADE,
                     staged_channel_id INTEGER REFERENCES channels(id) ON DELETE CASCADE,
                     staged_by INTEGER REFERENCES members(id) ON DELETE CASCADE,
                     name TEXT NOT NULL,
                     bytes BLOB NOT NULL,
                     CHECK (((message_id IS NULL) <> (task_comment_id IS NULL)
                             AND staged_channel_id IS NULL AND staged_by IS NULL)
                         OR (message_id IS NULL AND task_comment_id IS NULL
                             AND staged_channel_id IS NOT NULL AND staged_by IS NOT NULL))
                 );
                 INSERT INTO attachments(id, message_id, staged_channel_id, staged_by, name, bytes)
                     SELECT id, message_id, staged_channel_id, staged_by, name, bytes FROM old_attachments;
                 INSERT INTO sqlite_sequence(name, seq)
                     SELECT 'attachments', seq FROM sqlite_sequence WHERE name = 'old_attachments'
                         AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'attachments');
                 UPDATE sqlite_sequence SET seq = max(seq, coalesce((
                     SELECT seq FROM sqlite_sequence WHERE name = 'old_attachments'
                 ), 0)) WHERE name = 'attachments';
                 DROP TABLE old_attachments;
                 CREATE INDEX attachments_by_message ON attachments(message_id, id) WHERE message_id IS NOT NULL;
                 CREATE INDEX attachments_by_task_comment ON attachments(task_comment_id, id) WHERE task_comment_id IS NOT NULL;
                 CREATE TRIGGER attachment_message_delete AFTER UPDATE OF deleted_at ON messages
                 WHEN new.deleted_at IS NOT NULL BEGIN
                     DELETE FROM attachments WHERE message_id = new.id;
                 END;
                 PRAGMA user_version = 39;",
            )?;
        }
        if version < 40 {
            migration.execute_batch(
                "ALTER TABLE drafts ADD COLUMN task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE
                     CHECK (task_id IS NULL OR parent_id IS NULL);
                 DROP INDEX draft_conversation;
                 CREATE UNIQUE INDEX draft_conversation ON drafts(channel_id, ifnull(parent_id, 0))
                     WHERE task_id IS NULL;
                 CREATE UNIQUE INDEX draft_task ON drafts(task_id) WHERE task_id IS NOT NULL;
                 PRAGMA user_version = 40;",
            )?;
        }
        if version < 41 {
            migration.execute_batch(
                "CREATE TABLE activity_mutes (
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                     last_visible_message_id INTEGER NOT NULL,
                     PRIMARY KEY(member_id, channel_id)
                 );
                 PRAGMA user_version = 41;",
            )?;
        }
        if version < 42 {
            migration.execute_batch(
                "CREATE TABLE task_read_positions (
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                     last_comment_id INTEGER NOT NULL,
                     PRIMARY KEY(member_id, task_id)
                 );
                 INSERT INTO task_read_positions(member_id, task_id, last_comment_id)
                     SELECT member_id, task_id, last_comment_id FROM task_follows;
                 PRAGMA user_version = 42;",
            )?;
        }
        if version < 43 {
            migration.execute_batch(
                "ALTER TABLE read_positions ADD COLUMN unread_anchor INTEGER;
                 PRAGMA user_version = 43;",
            )?;
        }
        if version < 44 {
            migration.execute_batch(
                "ALTER TABLE tasks ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;
                 ALTER TABLE tasks ADD COLUMN assignment_reason TEXT;
                 CREATE TABLE task_revisions (
                     task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                     revision INTEGER NOT NULL,
                     title TEXT NOT NULL,
                     description TEXT NOT NULL,
                     status TEXT NOT NULL,
                     assignee_id INTEGER REFERENCES members(id) ON DELETE SET NULL,
                     assignment_reason TEXT,
                     created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                     PRIMARY KEY(task_id, revision)
                 );
                 INSERT INTO task_revisions(task_id, revision, title, description, status, assignee_id)
                     SELECT id, revision, title, description, status, assignee_id FROM tasks;
                 CREATE TRIGGER record_task_creation AFTER INSERT ON tasks BEGIN
                     INSERT INTO task_revisions(task_id, revision, title, description, status, assignee_id, assignment_reason)
                     VALUES (NEW.id, NEW.revision, NEW.title, NEW.description, NEW.status, NEW.assignee_id, NEW.assignment_reason);
                 END;
                 CREATE TRIGGER record_task_revision AFTER UPDATE OF title, description, status, assignee_id, assignment_reason ON tasks
                 WHEN NEW.title IS NOT OLD.title OR NEW.description IS NOT OLD.description OR NEW.status IS NOT OLD.status
                     OR NEW.assignee_id IS NOT OLD.assignee_id OR NEW.assignment_reason IS NOT OLD.assignment_reason
                 BEGIN
                     UPDATE tasks SET revision = OLD.revision + 1 WHERE id = NEW.id;
                     INSERT INTO task_revisions(task_id, revision, title, description, status, assignee_id, assignment_reason)
                     VALUES (NEW.id, OLD.revision + 1, NEW.title, NEW.description, NEW.status, NEW.assignee_id, NEW.assignment_reason);
                 END;
                 PRAGMA user_version = 44;",
            )?;
        }
        if version < 45 {
            migration.execute_batch(
                "CREATE TABLE task_id_floor (
                     singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                     last_deleted INTEGER NOT NULL
                 );
                 INSERT INTO task_id_floor(singleton, last_deleted) VALUES (1, 0);
                 CREATE TRIGGER preserve_deleted_task_id AFTER DELETE ON tasks BEGIN
                     UPDATE task_id_floor SET last_deleted = max(last_deleted, OLD.id);
                 END;
                 PRAGMA user_version = 45;",
            )?;
        }
        if version < 46 {
            migration.execute_batch(
                "ALTER TABLE reminders ADD COLUMN pending_revision INTEGER;
                 UPDATE reminders SET pending_revision = revision WHERE pending_at IS NOT NULL;
                 DROP TRIGGER agent_wake_reminder;
                 DROP TRIGGER agent_wake_reminder_on_new_runtime;
                 DROP TRIGGER agent_wake_reminder_on_enable;
                 CREATE TRIGGER agent_wake_reminder AFTER UPDATE OF pending_revision ON reminders
                     WHEN NEW.pending_revision IS NOT OLD.pending_revision
                 BEGIN
                     DELETE FROM agent_wakes WHERE reminder_id = NEW.id;
                     INSERT INTO agent_wakes(member_id, kind, reminder_id, reminder_revision)
                     SELECT NEW.member_id, 'reminder', NEW.id, NEW.pending_revision FROM agent_runtime_configs config
                     WHERE config.member_id = NEW.member_id AND config.wake_on_reminder AND NEW.pending_at IS NOT NULL;
                 END;
                 CREATE TRIGGER agent_wake_reminder_on_new_runtime AFTER INSERT ON agent_runtime_configs WHEN NEW.wake_on_reminder
                 BEGIN
                     INSERT INTO agent_wakes(member_id, kind, reminder_id, reminder_revision)
                     SELECT r.member_id, 'reminder', r.id, r.pending_revision FROM reminders r
                     WHERE r.member_id = NEW.member_id AND r.pending_at IS NOT NULL;
                 END;
                 CREATE TRIGGER agent_wake_reminder_on_enable AFTER UPDATE OF wake_on_reminder ON agent_runtime_configs
                     WHEN NEW.wake_on_reminder AND NOT OLD.wake_on_reminder
                 BEGIN
                     INSERT INTO agent_wakes(member_id, kind, reminder_id, reminder_revision)
                     SELECT r.member_id, 'reminder', r.id, r.pending_revision FROM reminders r
                     WHERE r.member_id = NEW.member_id AND r.pending_at IS NOT NULL;
                 END;
                 PRAGMA user_version = 46;",
            )?;
        }
        if version < 47 {
            migration.execute_batch(
                "CREATE TABLE reminder_triggers (
                     id INTEGER PRIMARY KEY,
                     member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
                     key TEXT NOT NULL,
                     triggered_at INTEGER NOT NULL,
                     title TEXT NOT NULL,
                     details TEXT,
                     outcome TEXT NOT NULL CHECK(outcome IN ('woke', 'merged', 'recorded')),
                     reminder_id INTEGER REFERENCES reminders(id) ON DELETE SET NULL,
                     next_wake_at INTEGER
                 );
                 CREATE INDEX reminder_triggers_by_key
                     ON reminder_triggers(member_id, key, triggered_at DESC, id DESC);
                 CREATE INDEX reminder_trigger_wakes
                     ON reminder_triggers(member_id, key, id DESC) WHERE outcome = 'woke';
                 CREATE UNIQUE INDEX reminder_trigger_notice
                     ON reminder_triggers(reminder_id) WHERE outcome = 'woke' AND reminder_id IS NOT NULL;
                 PRAGMA user_version = 47;",
            )?;
        }
        if version < 48 {
            migration.execute_batch(
                "ALTER TABLE reminders ADD COLUMN latest_event TEXT NOT NULL DEFAULT 'scheduled'
                     CHECK(latest_event IN ('scheduled', 'updated', 'fired', 'snoozed', 'acknowledged', 'canceled'));
                 CREATE TABLE reminder_events (
                     reminder_id INTEGER NOT NULL REFERENCES reminders(id) ON DELETE CASCADE,
                     revision INTEGER NOT NULL,
                     kind TEXT NOT NULL,
                     occurred_at INTEGER NOT NULL,
                     title TEXT NOT NULL,
                     status TEXT NOT NULL,
                     next_at INTEGER,
                     PRIMARY KEY (reminder_id, revision)
                 ) WITHOUT ROWID;
                 INSERT INTO reminder_events(reminder_id, revision, kind, occurred_at, title, status, next_at)
                 SELECT id, revision, 'snapshot', unixepoch(), title, status,
                     CASE WHEN status = 'scheduled' THEN due_at END
                 FROM reminders;
                 CREATE TRIGGER record_reminder_scheduled AFTER INSERT ON reminders BEGIN
                     INSERT INTO reminder_events(reminder_id, revision, kind, occurred_at, title, status, next_at)
                     VALUES (NEW.id, NEW.revision, 'scheduled', unixepoch(), NEW.title, NEW.status, NEW.due_at);
                 END;
                 CREATE TRIGGER record_reminder_changed AFTER UPDATE OF latest_event ON reminders
                     WHEN NEW.revision <> OLD.revision
                 BEGIN
                     INSERT INTO reminder_events(reminder_id, revision, kind, occurred_at, title, status, next_at)
                     VALUES (NEW.id, NEW.revision, NEW.latest_event, unixepoch(), NEW.title, NEW.status,
                         CASE WHEN NEW.status = 'scheduled' THEN NEW.due_at END);
                 END;
                 PRAGMA user_version = 48;",
            )?;
        }
        if version < 49 {
            migration.execute_batch(artifacts::ARTIFACT_SCHEMA)?;
        }
        if version < 50 {
            migration.execute_batch(artifact_discussions::DISCUSSION_SCHEMA)?;
        }
        if version < 51 {
            migration.execute_batch(artifact_discussions::COMMENT_IMAGE_SCHEMA)?;
        }
        if version < 52 {
            artifact_activity::migrate(&migration)?;
        }
        if version < 53 {
            migration.execute_batch(artifact_backlinks::BACKLINK_SCHEMA)?;
        }
        if version < 54 {
            migration.execute_batch(artifact_settlement::SETTLEMENT_SCHEMA)?;
            migration.execute_batch(artifact_settlement::NOTICE_REBUILD_SCHEMA)?;
            migration.pragma_update(None, "user_version", 54)?;
        }
        if version < 55 {
            migration.execute_batch(artifact_attachment_sources::ATTACHMENT_SOURCE_SCHEMA)?;
        }
        if version < 56 {
            migration.execute_batch(artifact_discussions::COMMENT_LINE_SCHEMA)?;
        }
        if version < 57 {
            migration.execute_batch(artifact_management::MANAGEMENT_SCHEMA)?;
        }
        if version < 58 {
            migration.execute_batch(channel_announcements::ANNOUNCEMENT_SCHEMA)?;
            migration.execute_batch(
                &artifact_settlement::NOTICE_REBUILD_SCHEMA
                    .replace("'unsettled'", "'unsettled', 'announcement'"),
            )?;
            migration.pragma_update(None, "user_version", 58)?;
        }
        if version < 59 {
            message_reactions::migrate(&migration)?;
            migration.pragma_update(None, "user_version", 59)?;
        }
        if version < 60 {
            migration.execute_batch(channel_membership::MEMBERSHIP_SCHEMA)?;
            migration.pragma_update(None, "user_version", 60)?;
        }
        if version < 61 {
            migration.execute_batch(channel_membership::CHANNEL_ROLES_SCHEMA)?;
            migration.pragma_update(None, "user_version", 61)?;
        }
        if version < 62 {
            migration.execute_batch(channel_membership::CHANNEL_DELETION_SCHEMA)?;
            migration.pragma_update(None, "user_version", 62)?;
        }
        if version < 63 {
            migration.execute_batch(
                "CREATE TABLE message_forward_snapshots (
                    message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
                    body TEXT NOT NULL
                 );",
            )?;
            migration.pragma_update(None, "user_version", 63)?;
        }
        if version < 64 {
            migration.execute_batch(artifact_discussions::COMMENT_MUTATION_SCHEMA)?;
            migration.pragma_update(None, "user_version", 64)?;
        }
        if version < 65 {
            migration.execute_batch(artifact_review_drafts::REVIEW_DRAFT_SCHEMA)?;
            migration.pragma_update(None, "user_version", 65)?;
        }
        if version < 66 {
            migration.execute_batch(
                "ALTER TABLE artifact_comment_lines ADD COLUMN csv_rows INTEGER NOT NULL DEFAULT 0 CHECK(csv_rows IN (0,1));
                 ALTER TABLE artifact_review_draft_comments ADD COLUMN csv_rows INTEGER NOT NULL DEFAULT 0 CHECK(csv_rows IN (0,1));",
            )?;
            migration.pragma_update(None, "user_version", 66)?;
        }
        if version < 67 {
            migration.execute_batch(
                "CREATE TABLE IF NOT EXISTS member_directory_view (
                     member_id INTEGER PRIMARY KEY REFERENCES members(id) ON DELETE CASCADE,
                     scope TEXT NOT NULL CHECK(scope IN ('all', 'humans', 'agents'))
                 );",
            )?;
            migration.pragma_update(None, "user_version", 67)?;
        }
        if version < 68 {
            migration.execute_batch(
                "CREATE TABLE IF NOT EXISTS artifact_revision_metadata (
                     artifact_id INTEGER NOT NULL,
                     version INTEGER NOT NULL,
                     title TEXT NOT NULL,
                     description TEXT NOT NULL,
                     PRIMARY KEY (artifact_id, version),
                     FOREIGN KEY (artifact_id, version) REFERENCES artifact_versions(artifact_id, number) ON DELETE CASCADE
                 ) WITHOUT ROWID;
                 INSERT OR IGNORE INTO artifact_revision_metadata
                     SELECT id, latest, title, description FROM artifacts
                     WHERE EXISTS (
                         SELECT 1 FROM artifact_versions WHERE artifact_id = artifacts.id AND number = artifacts.latest
                     );",
            )?;
            migration.pragma_update(None, "user_version", 68)?;
        }
        if version < 69 {
            migration.execute_batch(artifact_feedback_reads::FEEDBACK_READ_SCHEMA)?;
            migration.pragma_update(None, "user_version", 69)?;
        }
        if version < 70 {
            migration.execute_batch(artifact_feedback_reads::VERSION_READ_SCHEMA)?;
            migration.pragma_update(None, "user_version", 70)?;
        }
        if version < 71 {
            migration.execute_batch(
                "ALTER TABLE artifact_comment_lines ADD COLUMN pdf_page INTEGER NOT NULL DEFAULT 0
                     CHECK(pdf_page >= 0 AND (pdf_page = 0 OR NOT csv_rows));
                 ALTER TABLE artifact_review_draft_comments ADD COLUMN pdf_page INTEGER NOT NULL DEFAULT 0
                     CHECK(pdf_page >= 0 AND (pdf_page = 0 OR NOT csv_rows));",
            )?;
            migration.pragma_update(None, "user_version", 71)?;
        }
        if version < 72 {
            migration.pragma_update(None, "application_id", Self::APPLICATION_ID)?;
            migration.pragma_update(None, "user_version", 72)?;
        }
        if version < 73 {
            migration.execute_batch(workspace_profile::PROFILE_SCHEMA)?;
            migration.pragma_update(None, "user_version", 73)?;
        }
        if version < 74 {
            migration.execute_batch(message_reactions::IMPORTED_REACTIONS_SCHEMA)?;
            migration.pragma_update(None, "user_version", 74)?;
        }
        if version < 75 {
            migration.execute_batch(hosted_links::SCHEMA)?;
            migration.pragma_update(None, "user_version", 75)?;
        }
        if version < 76 {
            migration.execute_batch(notification_preferences::SCHEMA)?;
        }
        if version < 77 {
            if version == 76 {
                migration.execute_batch(
                    "ALTER TABLE desktop_notification_settings ADD COLUMN paused_until INTEGER;",
                )?;
            }
            migration.pragma_update(None, "user_version", 77)?;
        }
        if version < 78 {
            migration.execute_batch(notification_preferences::CHANNEL_SCHEMA)?;
            migration.pragma_update(None, "user_version", 78)?;
        }
        if version < 79 {
            for (column, sql) in [
                (
                    "edited_at",
                    "ALTER TABLE task_comments ADD COLUMN edited_at TEXT",
                ),
                (
                    "deleted_at",
                    "ALTER TABLE task_comments ADD COLUMN deleted_at TEXT",
                ),
            ] {
                let exists: bool = migration.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('task_comments') WHERE name = ?1)",
                    [column],
                    |row| row.get(0),
                )?;
                if !exists {
                    migration.execute_batch(sql)?;
                }
            }
            migration.pragma_update(None, "user_version", 79)?;
        }
        if version < 80 {
            migration.execute_batch(channel_membership::ARCHIVED_AGENT_SCHEMA)?;
            migration.pragma_update(None, "user_version", 80)?;
        }
        if version < 81 {
            migration.execute_batch(appearance::SCHEMA)?;
            migration.pragma_update(None, "user_version", 81)?;
        }
        if version < 82 {
            let has_column: bool = migration.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('desktop_appearance') WHERE name = 'message_text_size')",
                [],
                |row| row.get(0),
            )?;
            if !has_column {
                migration.execute_batch(
                    "ALTER TABLE desktop_appearance ADD COLUMN message_text_size TEXT NOT NULL
                     DEFAULT 'medium' CHECK (message_text_size IN ('small', 'medium', 'large'));",
                )?;
            }
            migration.pragma_update(None, "user_version", 82)?;
        }
        if version < 83 {
            migration.execute_batch(forward_bundles::SCHEMA)?;
            migration.pragma_update(None, "user_version", 83)?;
        }
        if version < 84 {
            migration.execute_batch(artifact_backlinks::WORKSPACE_LINK_SCHEMA)?;
            migration.pragma_update(None, "user_version", 84)?;
        }
        if version < 85 {
            let has_column: bool = migration.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('desktop_appearance') WHERE name = 'theme')",
                [],
                |row| row.get(0),
            )?;
            if !has_column {
                migration.execute_batch(
                    "ALTER TABLE desktop_appearance ADD COLUMN theme TEXT NOT NULL DEFAULT 'yellow';",
                )?;
            }
            migration.pragma_update(None, "user_version", 85)?;
        }
        if version < 86 {
            migration.execute_batch(human_accounts::SCHEMA)?;
            migration.pragma_update(None, "user_version", 86)?;
        }
        if version < 87 {
            for (column, default) in [("runtime_kind", "'custom'"), ("runtime_model", "''")] {
                let exists: bool = migration.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agent_runtime_configs') WHERE name = ?1)",
                    [column],
                    |row| row.get(0),
                )?;
                if !exists {
                    migration.execute_batch(&format!(
                        "ALTER TABLE agent_runtime_configs ADD COLUMN {column} TEXT NOT NULL DEFAULT {default};"
                    ))?;
                }
            }
            migration.pragma_update(None, "user_version", 87)?;
        }
        if version < 88 {
            migration.execute_batch(
                "CREATE TABLE IF NOT EXISTS member_focus (
                    member_id INTEGER PRIMARY KEY REFERENCES members(id) ON DELETE CASCADE,
                    target TEXT NOT NULL,
                    note TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                );",
            )?;
            migration.pragma_update(None, "user_version", 88)?;
        }
        if version < 89 {
            migration.execute_batch(crate::server_interop::SCHEMA)?;
            migration.pragma_update(None, "user_version", 89)?;
        }
        migration.commit()?;
        Ok(Self(db))
    }

    pub fn schedule_reminder(
        &self,
        member: i64,
        title: &str,
        due: i64,
        repeat: Option<Repeat>,
        anchor: Option<ReminderAnchor>,
    ) -> Result<i64> {
        let title = validate_reminder_schedule(title, due, repeat.as_ref())?;
        insert_reminder(&self.0, member, title, due, repeat, anchor)
    }

    pub fn trigger_reminder(
        &self,
        member: i64,
        input: ReminderTrigger<'_>,
        now: i64,
    ) -> Result<TriggerEntry> {
        let invalid = |message: &str| rusqlite::Error::InvalidParameterName(message.to_owned());
        let key = validate_trigger_key(input.key).map_err(invalid)?;
        if key.starts_with("raft.") {
            return Err(invalid("Trigger keys starting with raft. are reserved."));
        }
        let title = input.title.trim();
        if title.is_empty() || title.chars().count() > 200 || title.contains(char::is_control) {
            return Err(invalid(
                "Use 1 to 200 characters on one line for the trigger title.",
            ));
        }
        if !(60..=86_400).contains(&input.merge_seconds) {
            return Err(invalid("Use a merge window from 1 minute to 24 hours."));
        }
        let next_wake = crate::reminders::due_after(input.merge_seconds, now).map_err(invalid)?;
        let details = input
            .details
            .map(str::trim_end)
            .filter(|body| !body.is_empty());
        if details.is_some_and(|body| {
            body.len() > TRIGGER_DETAILS_MAX_BYTES
                || body
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        }) {
            return Err(invalid(
                "Trigger details must be plain text of at most 4096 bytes.",
            ));
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        if let Some(anchor) = input.anchor {
            let authorized: bool = tx.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM messages m
                     WHERE m.channel_id = ?2 AND m.id = ?3 AND m.deleted_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = m.channel_id AND member_id = ?1)
                 )",
                params![member, anchor.channel, anchor.message],
                |row| row.get(0),
            )?;
            if !authorized {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        }

        let (outcome, reminder, next_wake_at) = match input.level {
            TriggerLevel::Log => ("recorded", None, None),
            TriggerLevel::Wake => {
                let previous = tx
                    .query_row(
                        "SELECT t.reminder_id
                     FROM reminder_triggers t LEFT JOIN reminders r ON r.id = t.reminder_id
                     WHERE t.member_id = ?1 AND t.key = ?2 AND t.outcome = 'woke'
                         AND (t.next_wake_at > ?3 OR r.pending_at IS NOT NULL)
                     ORDER BY t.id DESC LIMIT 1",
                        params![member, key, now],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                    .optional()?;
                if let Some(id) = previous {
                    ("merged", id, None)
                } else {
                    let id = insert_reminder(&tx, member, title, now, None, input.anchor)?;
                    tx.execute(
                        "UPDATE reminders SET status = 'fired', pending_at = due_at,
                             pending_revision = revision + 1, latest_event = 'fired', revision = revision + 1 WHERE id = ?1",
                        [id],
                    )?;
                    ("woke", Some(id), Some(next_wake))
                }
            }
        };
        tx.execute(
            "INSERT INTO reminder_triggers(member_id, key, triggered_at, title, details, outcome, reminder_id, next_wake_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![member, key, now, title, details, outcome, reminder, next_wake_at],
        )?;
        tx.commit()?;
        Ok(TriggerEntry {
            at: now,
            title: title.into(),
            details: details.map(str::to_owned),
            outcome: outcome.into(),
            reminder,
        })
    }

    pub fn reminder_trigger_history(
        &self,
        member: i64,
        key: &str,
        limit: i64,
        now: i64,
    ) -> Result<Vec<TriggerEntry>> {
        let key = validate_trigger_key(key)
            .map_err(|reason| rusqlite::Error::InvalidParameterName(reason.into()))?;
        if !(1..=200).contains(&limit) {
            return Err(rusqlite::Error::InvalidParameterName(
                "Use a trigger history limit from 1 to 200.".into(),
            ));
        }
        self.0
            .prepare(
                "SELECT triggered_at, title, details, outcome, reminder_id FROM reminder_triggers
             WHERE member_id = ?1 AND key = ?2 AND triggered_at >= ?3
             ORDER BY triggered_at DESC, id DESC LIMIT ?4",
            )?
            .query_map(
                params![
                    member,
                    key,
                    now.saturating_sub(TRIGGER_HISTORY_SECONDS),
                    limit
                ],
                |row| {
                    Ok(TriggerEntry {
                        at: row.get(0)?,
                        title: row.get(1)?,
                        details: row.get(2)?,
                        outcome: row.get(3)?,
                        reminder: row.get(4)?,
                    })
                },
            )?
            .collect()
    }

    pub fn update_reminder(
        &self,
        member: i64,
        id: i64,
        revision: i64,
        title: &str,
        due: i64,
        repeat: Option<Repeat>,
    ) -> Result<bool> {
        let title = validate_reminder_schedule(title, due, repeat.as_ref())?;
        let (cadence, rule, zone) = reminder_cadence_fields(repeat);
        Ok(self.0.execute(
            "UPDATE reminders SET title = ?4, due_at = ?5, cadence_seconds = ?6,
                 calendar_rule = ?7, calendar_zone = ?8, latest_event = 'updated', revision = revision + 1
             WHERE member_id = ?1 AND id = ?2 AND revision = ?3 AND status = 'scheduled'",
            params![member, id, revision, title, due, cadence, rule, zone],
        )? != 0)
    }

    pub fn reminder_history(&self, member: i64, id: i64) -> Result<Vec<ReminderEvent>> {
        let events = self
            .0
            .prepare(
                "SELECT e.kind, e.occurred_at, e.revision, e.title, e.status, e.next_at
             FROM reminder_events e JOIN reminders r ON r.id = e.reminder_id
             WHERE r.member_id = ?1 AND r.id = ?2
             ORDER BY e.revision",
            )?
            .query_map(params![member, id], |row| {
                Ok(ReminderEvent {
                    kind: row.get(0)?,
                    at: row.get(1)?,
                    revision: row.get(2)?,
                    title: row.get(3)?,
                    status: row.get(4)?,
                    next_at: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        if events.is_empty() {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(events)
    }

    pub fn fire_due_reminders(&self, member: i64, now: i64) -> Result<bool> {
        self.fire_scheduled_reminders(Some(member), now)
    }

    pub fn fire_due_workspace_reminders(&self, now: i64) -> Result<bool> {
        self.fire_scheduled_reminders(None, now)
    }

    fn fire_scheduled_reminders(&self, member: Option<i64>, now: i64) -> Result<bool> {
        let pending: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM reminders WHERE (?1 IS NULL OR member_id = ?1) AND status = 'scheduled' AND due_at <= ?2)",
            params![member, now], |row| row.get(0),
        )?;
        if !pending {
            return Ok(false);
        }
        let tx = self.0.unchecked_transaction()?;
        let mut changed = tx.execute(
            "UPDATE reminders SET
                 pending_at = CASE WHEN cadence_seconds IS NULL THEN due_at
                                   ELSE due_at + ((?2 - due_at) / cadence_seconds) * cadence_seconds END,
                 due_at = CASE WHEN cadence_seconds IS NULL THEN due_at
                               ELSE due_at + ((?2 - due_at) / cadence_seconds + 1) * cadence_seconds END,
                 status = CASE WHEN cadence_seconds IS NULL THEN 'fired' ELSE 'scheduled' END,
                 pending_revision = revision + 1, latest_event = 'fired', revision = revision + 1
             WHERE (?1 IS NULL OR member_id = ?1) AND status = 'scheduled' AND due_at <= ?2 AND calendar_rule IS NULL",
            params![member, now],
        )?;
        let scheduled = tx
            .prepare(
                "SELECT id, due_at, calendar_rule, calendar_zone FROM reminders
                 WHERE (?1 IS NULL OR member_id = ?1) AND status = 'scheduled' AND due_at <= ?2 AND calendar_rule IS NOT NULL",
            )?
            .query_map(params![member, now], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, read_calendar_repeat(row, 2)?))
            })?
            .collect::<Result<Vec<_>>>()?;
        for (id, due, rule) in scheduled {
            let pending = rule.latest_due(now).unwrap_or(due).max(due);
            let next = rule.next_after(now);
            changed += tx.execute(
                "UPDATE reminders SET pending_at = ?2, due_at = coalesce(?3, ?2),
                     status = CASE WHEN ?3 IS NULL THEN 'fired' ELSE 'scheduled' END,
                     pending_revision = revision + 1, latest_event = 'fired', revision = revision + 1 WHERE id = ?1",
                params![id, pending, next],
            )?;
        }
        tx.commit()?;
        Ok(changed != 0)
    }

    pub fn reminders(&self, member: i64, include_finished: bool) -> Result<Vec<Reminder>> {
        self.0.prepare(
            "SELECT id, title, due_at, status, revision, channel_id, message_id, cadence_seconds, pending_at, calendar_rule, calendar_zone, pending_revision,
                 (SELECT details FROM reminder_triggers WHERE reminder_id = reminders.id AND outcome = 'woke')
             FROM reminders
             WHERE member_id = ?1 AND (?2 OR status IN ('scheduled', 'fired'))
             ORDER BY pending_at IS NULL, status NOT IN ('scheduled', 'fired'), due_at, id",
        )?.query_map(params![member, include_finished], read_reminder)?.collect()
    }

    pub fn reminder(&self, member: i64, id: i64) -> Result<Reminder> {
        self.0.query_row(
            "SELECT id, title, due_at, status, revision, channel_id, message_id, cadence_seconds, pending_at, calendar_rule, calendar_zone, pending_revision,
                 (SELECT details FROM reminder_triggers WHERE reminder_id = reminders.id AND outcome = 'woke')
             FROM reminders
             WHERE member_id = ?1 AND id = ?2",
            params![member, id],
            read_reminder,
        )
    }

    pub fn change_reminder(
        &self,
        member: i64,
        id: i64,
        revision: i64,
        change: ReminderChange,
    ) -> Result<bool> {
        let (status, due) = match change {
            ReminderChange::Snooze(due) if DateTime::from_timestamp(due, 0).is_some() => {
                ("scheduled", Some(due))
            }
            ReminderChange::Snooze(_) => {
                return Err(rusqlite::Error::InvalidParameterName(
                    "reminder date".into(),
                ));
            }
            ReminderChange::Acknowledge => ("acknowledged", None),
            ReminderChange::Cancel => ("canceled", None),
        };
        Ok(self.0.execute(
            "UPDATE reminders SET status = CASE WHEN ?4 = 'acknowledged' AND status = 'scheduled'
                                                THEN 'scheduled' ELSE ?4 END,
                 due_at = coalesce(?5, due_at), pending_at = NULL, pending_revision = NULL,
                 latest_event = CASE WHEN ?4 = 'scheduled' THEN 'snoozed' ELSE ?4 END, revision = revision + 1
             WHERE member_id = ?1 AND id = ?2 AND status IN ('scheduled', 'fired')
                 AND ?3 = CASE WHEN ?4 = 'acknowledged' THEN pending_revision ELSE revision END",
            params![member, id, revision, status, due],
        )? != 0)
    }

    pub fn channels(&self) -> Result<Vec<Channel>> {
        self.channels_as(LOCAL_MEMBER_ID)
    }

    pub fn channels_as(&self, member: i64) -> Result<Vec<Channel>> {
        self.0
            .prepare(
                "SELECT c.id, coalesce(m.display_name, pm.display_name, c.name), c.description, c.archived_at IS NOT NULL,
                        EXISTS (SELECT 1 FROM pinned_channels WHERE channel_id = c.id),
                        c.sidebar_section_id,
                        coalesce(
                            m.handle,
                            pm.handle,
                            CASE WHEN pd.channel_id IS NOT NULL AND pm.id = 1
                                 AND NOT EXISTS (SELECT 1 FROM members WHERE handle = 'you')
                                 THEN 'you' END
                        ),
                        artifact.id, artifact.title, artifact.latest,
                        EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
                 FROM channels c JOIN channel_readers reader ON reader.channel_id = c.id AND reader.member_id = ?1
                 LEFT JOIN direct_conversations d ON d.channel_id = c.id
                 LEFT JOIN members m ON m.id = d.member_id
                 LEFT JOIN peer_direct_conversations pd ON pd.channel_id = c.id
                 LEFT JOIN members pm ON pm.id = CASE WHEN pd.member_a = ?1 THEN pd.member_b ELSE pd.member_a END
                 LEFT JOIN channel_artifact_announcements announcement ON announcement.channel_id = c.id
                 LEFT JOIN artifacts artifact ON artifact.id = announcement.artifact_id
                     AND artifact.channel_id = c.id AND NOT artifact.workspace_wide AND artifact.deleted_at IS NULL
                 ORDER BY 2",
            )?
            .query_map([member], |row| {
                Ok(Channel {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    archived: row.get(3)?,
                    private: row.get(10)?,
                    pinned: row.get(4)?,
                    sidebar_section: row.get(5)?,
                    direct_handle: row.get(6)?,
                    announcement: if let Some(artifact) = row.get(7)? {
                        Some(ChannelAnnouncement { artifact, title: row.get(8)?, revision: row.get(9)? })
                    } else {
                        None
                    },
                })
            })?
            .collect()
    }

    pub fn member_can_read_channel(&self, member: i64, channel: i64) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_readers WHERE member_id = ?1 AND channel_id = ?2)",
            params![member, channel],
            |row| row.get(0),
        )
    }

    pub fn unread_conversations(&self, member: i64) -> Result<Vec<UnreadConversation>> {
        let handle = self.member_mention_handle(member)?;
        self.0.prepare(
            "WITH unread AS (
             SELECT m.channel_id, m.parent_id, m.id, m.created_at,
                 (m.parent_id IS NOT NULL OR muted.channel_id IS NULL OR m.id <= muted.last_visible_message_id) AS visible,
                 CASE WHEN m.parent_id IS NULL AND m.id > muted.last_visible_message_id
                     THEN raft_has_mention(coalesce(json_extract(bundle.snapshot, '$.note'), m.body), ?2)
                     ELSE 0 END AS mentioned,
                 0 AS manual, m.id AS navigable
             FROM messages m
             LEFT JOIN read_positions r ON r.member_id = ?1 AND r.channel_id = m.channel_id
                 AND r.parent_key = coalesce(m.parent_id, 0)
             LEFT JOIN direct_conversations d ON d.channel_id = m.channel_id
             LEFT JOIN peer_direct_conversations pd ON pd.channel_id = m.channel_id
             LEFT JOIN activity_mutes muted ON muted.member_id = ?1 AND muted.channel_id = m.channel_id
             LEFT JOIN message_forward_bundles bundle ON bundle.message_id = m.id
             WHERE m.deleted_at IS NULL AND m.author_id <> ?1 AND m.id > coalesce(r.last_message_id, 0)
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = m.channel_id AND member_id = ?1)
                 AND (m.parent_id IS NULL OR d.channel_id IS NOT NULL OR pd.channel_id IS NOT NULL OR r.unread_anchor IS NOT NULL OR EXISTS (
                     SELECT 1 FROM thread_follows f WHERE f.member_id = ?1 AND f.root_id = m.parent_id
                 ))
             UNION ALL
             SELECT r.channel_id, nullif(r.parent_key, 0), r.unread_anchor, m.created_at, 0, 0, 1,
                 CASE WHEN m.deleted_at IS NULL THEN m.id END
             FROM read_positions r
             LEFT JOIN messages m ON m.id = r.unread_anchor
             LEFT JOIN direct_conversations d ON d.channel_id = r.channel_id
             WHERE r.member_id = ?1 AND r.unread_anchor IS NOT NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = r.channel_id AND member_id = ?1)
             )
             SELECT channel_id, parent_id, sum(manual = 0), sum(visible), max(mentioned),
                 max(CASE WHEN visible OR mentioned OR manual THEN id END),
                 max(CASE WHEN visible OR mentioned OR manual THEN unixepoch(created_at) END),
                 min(CASE WHEN visible OR mentioned OR manual THEN navigable END), max(manual)
             FROM unread GROUP BY channel_id, parent_id
             ORDER BY coalesce(max(CASE WHEN visible THEN id END), max(CASE WHEN mentioned OR manual THEN id END), max(id)) DESC",
        )?.query_map(params![member, handle], |row| Ok(UnreadConversation {
            channel_id: row.get(0)?, parent_id: row.get(1)?, count: row.get(2)?,
            activity_count: row.get(3)?, has_muted_mention: row.get(4)?,
            activity_through: row.get(5)?, activity_at: row.get(6)?,
            first_activity: row.get(7)?, manually_unread: row.get(8)?,
        }))?.collect()
    }

    fn member_mention_handle(&self, member: i64) -> Result<Option<String>> {
        self.0
            .query_row(
                "SELECT coalesce(handle, CASE WHEN kind = 'human'
                AND NOT EXISTS (SELECT 1 FROM members WHERE handle = 'you') THEN 'you' END)
             FROM members WHERE id = ?1",
                [member],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
    }

    pub fn inbox_mentions(&self, member: i64, limit: Option<u32>) -> Result<Vec<InboxMention>> {
        use notification_preferences::{
            MESSAGE_MENTION_UNREAD, MESSAGE_MENTIONS, TASK_MENTION_UNREAD, TASK_MENTIONS,
        };
        let Some(handle) = self.member_mention_handle(member)? else {
            return Ok(Vec::new());
        };
        self.0
            .prepare_cached(&format!(
            "SELECT 0 AS kind, m.id AS source_id, m.channel_id, m.parent_id, a.display_name, m.body,
                 {MESSAGE_MENTION_UNREAD} AS unread, m.created_at AS sent
             {MESSAGE_MENTIONS}
             UNION ALL
             SELECT 1 AS kind, c.id, t.channel_id, c.task_id, a.display_name, c.body,
                 {TASK_MENTION_UNREAD}, c.created_at
             {TASK_MENTIONS}
             ORDER BY sent DESC, kind DESC, source_id DESC LIMIT ?3",
        ))?
            .query_map(
                params![member, handle, limit.map_or(-1, i64::from)],
                |row| {
                    let id = row.get(1)?;
                    let target = if row.get::<_, i64>(0)? == 0 {
                        MentionTarget::Message {
                            id,
                            parent: row.get(3)?,
                        }
                    } else {
                        MentionTarget::TaskComment {
                            id,
                            task: row.get(3)?,
                        }
                    };
                    Ok(InboxMention {
                        channel_id: row.get(2)?,
                        target,
                        author: row.get(4)?,
                        body: row.get(5)?,
                        unread: row.get(6)?,
                    })
                },
            )?
            .collect()
    }

    pub fn muted_channels(&self, member: i64) -> Result<std::collections::HashSet<i64>> {
        self.0
            .prepare("SELECT channel_id FROM activity_mutes WHERE member_id = ?1")?
            .query_map([member], |row| row.get(0))?
            .collect()
    }

    pub fn set_activity_muted(&self, member: i64, channel: i64, muted: bool) -> Result<()> {
        if muted {
            self.0.execute(
                "INSERT INTO activity_mutes(member_id, channel_id, last_visible_message_id)
                 SELECT ?1, c.id, coalesce((SELECT max(id) FROM messages WHERE channel_id = c.id), 0)
                 FROM channels c
                 WHERE c.id = ?2
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = c.id AND member_id = ?1)
                 ON CONFLICT(member_id, channel_id) DO NOTHING",
                params![member, channel],
            )?;
        } else {
            self.0.execute(
                "DELETE FROM activity_mutes WHERE member_id = ?1 AND channel_id = ?2",
                params![member, channel],
            )?;
        }
        Ok(())
    }

    pub fn followed_threads(&self, member: i64) -> Result<Vec<ThreadFollow>> {
        self.0.prepare(
            "SELECT f.channel_id, f.root_id, f.reason, root.body
             FROM thread_follows f JOIN messages root ON root.id = f.root_id
             WHERE f.member_id = ?1
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = f.channel_id AND member_id = ?1)
                 AND (root.deleted_at IS NULL OR EXISTS (
                     SELECT 1 FROM messages r WHERE r.channel_id = f.channel_id AND r.parent_id = f.root_id
                         AND r.deleted_at IS NULL
                 ))
             ORDER BY f.root_id DESC",
        )?.query_map(params![member], |row| Ok(ThreadFollow {
            channel_id: row.get(0)?, root_id: row.get(1)?, reason: row.get(2)?, body: row.get(3)?,
        }))?.collect()
    }

    pub fn set_thread_followed(
        &self,
        member: i64,
        channel: i64,
        root: i64,
        followed: bool,
    ) -> Result<()> {
        if followed {
            let changed = self.0.execute(
                "INSERT INTO thread_follows(member_id, channel_id, root_id, reason)
                 SELECT ?1, m.channel_id, m.id, 'manual' FROM messages m
                 WHERE m.channel_id = ?2 AND m.id = ?3 AND m.parent_id IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = m.channel_id AND member_id = ?1)
                     AND (m.deleted_at IS NULL OR EXISTS (SELECT 1 FROM messages r
                          WHERE r.channel_id = m.channel_id AND r.parent_id = m.id AND r.deleted_at IS NULL))
                 ON CONFLICT(member_id, root_id) DO UPDATE SET reason = excluded.reason",
                params![member, channel, root],
            )?;
            if changed == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        } else {
            let tx = self.0.unchecked_transaction()?;
            tx.execute("DELETE FROM thread_follows WHERE member_id = ?1 AND channel_id = ?2 AND root_id = ?3",
                params![member, channel, root])?;
            tx.execute(
                "UPDATE read_positions SET unread_anchor = NULL
                 WHERE member_id = ?1 AND channel_id = ?2 AND parent_key = ?3 AND unread_anchor IS NOT NULL",
                params![member, channel, root],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    pub fn mark_thread_unread(&self, member: i64, channel: i64, root: i64) -> Result<()> {
        self.mark_unread_from(member, channel, Some(root), None)
    }

    pub fn mark_unread_from(
        &self,
        member: i64,
        channel: i64,
        parent: Option<i64>,
        message: Option<i64>,
    ) -> Result<()> {
        let changed = self.0.execute(
            "WITH boundary AS (
                 SELECT coalesce(?4,
                     max(CASE WHEN m.author_id <> ?1 THEN m.id END), max(m.id), 0) AS anchor
                 FROM messages m WHERE m.channel_id = ?2 AND m.parent_id IS ?3 AND m.deleted_at IS NULL
             )
             INSERT INTO read_positions(member_id, channel_id, parent_key, last_message_id, unread_anchor)
             SELECT ?1, c.id, coalesce(?3, 0), max(boundary.anchor - 1, 0), boundary.anchor
             FROM channels c CROSS JOIN boundary
             WHERE c.id = ?2
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?1)
                 AND (?3 IS NULL OR EXISTS (
                     SELECT 1 FROM messages WHERE channel_id = c.id AND id = ?3 AND parent_id IS NULL
                 ))
                 AND (?4 IS NULL OR EXISTS (
                     SELECT 1 FROM messages WHERE channel_id = c.id AND id = ?4
                         AND parent_id IS ?3 AND deleted_at IS NULL
                 ))
             ON CONFLICT(member_id, channel_id, parent_key) DO UPDATE SET
                 last_message_id = CASE WHEN ?4 IS NULL THEN min(last_message_id, excluded.last_message_id)
                     ELSE excluded.last_message_id END,
                 unread_anchor = excluded.unread_anchor",
            params![member, channel, parent, message],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn mark_read(
        &self,
        member: i64,
        channel: i64,
        parent: Option<i64>,
        message: i64,
    ) -> Result<()> {
        if message == 0 {
            self.0.execute(
                "UPDATE read_positions SET unread_anchor = NULL
                 WHERE member_id = ?1 AND channel_id = ?2 AND parent_key = coalesce(?3, 0)
                     AND (unread_anchor = 0 OR NOT EXISTS (
                         SELECT 1 FROM messages WHERE channel_id = ?2 AND parent_id IS ?3 AND deleted_at IS NULL
                     ))",
                params![member, channel, parent],
            )?;
            return Ok(());
        }
        self.0.execute(
            "INSERT INTO read_positions(member_id, channel_id, parent_key, last_message_id)
             SELECT ?1, m.channel_id, coalesce(m.parent_id, 0), m.id
             FROM messages m
             WHERE m.channel_id = ?2 AND m.parent_id IS ?3 AND m.id = ?4
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = m.channel_id AND member_id = ?1)
             ON CONFLICT(member_id, channel_id, parent_key) DO UPDATE
             SET last_message_id = max(last_message_id, excluded.last_message_id),
                 unread_anchor = CASE WHEN unread_anchor <= excluded.last_message_id
                      OR NOT EXISTS (SELECT 1 FROM messages WHERE id = unread_anchor AND deleted_at IS NULL)
                      THEN NULL ELSE unread_anchor END
             WHERE last_message_id < excluded.last_message_id OR unread_anchor IS NOT NULL",
            params![member, channel, parent, message],
        )?;
        Ok(())
    }

    pub fn local_member(&self) -> Result<Member> {
        self.0.query_row(
            "SELECT id, display_name FROM members WHERE id = ?1",
            [LOCAL_MEMBER_ID],
            |row| {
                Ok(Member {
                    id: row.get(0)?,
                    display_name: row.get(1)?,
                })
            },
        )
    }

    pub fn member_directory_scope(&self, member: i64) -> Result<MemberDirectoryScope> {
        let scope = self
            .0
            .query_row(
                "SELECT scope FROM member_directory_view WHERE member_id = ?1",
                [member],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(match scope.as_deref() {
            Some("agents") => MemberDirectoryScope::Agents,
            Some("humans") => MemberDirectoryScope::Humans,
            _ => MemberDirectoryScope::All,
        })
    }

    pub fn set_member_directory_scope(
        &self,
        member: i64,
        scope: MemberDirectoryScope,
    ) -> Result<()> {
        let scope = match scope {
            MemberDirectoryScope::All => "all",
            MemberDirectoryScope::Humans => "humans",
            MemberDirectoryScope::Agents => "agents",
        };
        self.0.execute(
            "INSERT INTO member_directory_view(member_id, scope) VALUES (?1, ?2)
             ON CONFLICT(member_id) DO UPDATE SET scope = excluded.scope",
            params![member, scope],
        )?;
        Ok(())
    }

    pub fn register_agent(
        &self,
        handle: &str,
        name: &str,
    ) -> std::result::Result<i64, AgentProfileError> {
        self.register_agent_with_description(handle, name, "")
    }

    pub fn register_agent_with_description(
        &self,
        handle: &str,
        name: &str,
        description: &str,
    ) -> std::result::Result<i64, AgentProfileError> {
        if handle.is_empty()
            || handle.len() > 48
            || !handle
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
        {
            return Err(AgentProfileError::InvalidHandle);
        }
        validate_agent_profile(Some(name), Some(description))?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let id = tx.query_row(
            "INSERT INTO members(display_name, kind, handle, description) VALUES (?1, 'agent', ?2, ?3)
             ON CONFLICT(handle) WHERE handle IS NOT NULL DO NOTHING RETURNING id",
            params![name.trim(), handle, description.trim()],
            |row| row.get(0),
        ).optional()?.ok_or(AgentProfileError::HandleTaken)?;
        tx.execute(
            "INSERT INTO channel_members(channel_id, member_id)
             SELECT c.id, ?1 FROM channels c WHERE c.id = (SELECT min(id) FROM channels)
                 AND c.archived_at IS NULL
                 AND NOT EXISTS (SELECT 1 FROM private_channels p WHERE p.channel_id = c.id)
                 AND NOT EXISTS (SELECT 1 FROM direct_conversations d WHERE d.channel_id = c.id)",
            [id],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn update_agent_profile(
        &self,
        member: i64,
        name: Option<&str>,
        description: Option<&str>,
    ) -> std::result::Result<(), AgentProfileError> {
        validate_agent_profile(name, description)?;
        let changed = self.0.execute(
            "UPDATE members SET display_name = coalesce(?2, display_name), description = coalesce(?3, description)
             WHERE id = ?1 AND kind = 'agent'
               AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = ?1)",
            params![member, name.map(str::trim), description.map(str::trim)],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows.into());
        }
        Ok(())
    }

    pub fn open_direct_conversation(&self, member: i64) -> Result<i64> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO channels(name)
             SELECT char(31) || 'dm:' || m.id FROM members m
             WHERE m.id = ?1 AND m.kind = 'agent' AND m.handle IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = m.id)
               AND NOT EXISTS (SELECT 1 FROM direct_conversations WHERE member_id = m.id)",
            [member],
        )?;
        tx.execute(
            "INSERT INTO direct_conversations(channel_id, member_id)
             SELECT c.id, m.id FROM members m JOIN channels c ON c.name = char(31) || 'dm:' || m.id
             WHERE m.id = ?1 AND m.kind = 'agent' ON CONFLICT(member_id) DO NOTHING",
            [member],
        )?;
        let id = tx.query_row(
            "SELECT channel_id FROM direct_conversations WHERE member_id = ?1",
            [member],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn agent_member(&self, handle: &str) -> Result<Member> {
        self.0.query_row(
            "SELECT id, display_name FROM members WHERE kind = 'agent' AND handle = ?1",
            [handle],
            |row| {
                Ok(Member {
                    id: row.get(0)?,
                    display_name: row.get(1)?,
                })
            },
        )
    }

    pub fn agent_identities(&self) -> Result<Vec<AgentIdentity>> {
        self.0
            .prepare(
                "SELECT id, display_name, handle, description FROM members m WHERE kind = 'agent'
                 AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = m.id) ORDER BY handle",
            )?
            .query_map([], read_agent_profile)?
            .collect()
    }

    pub fn archived_agents(&self) -> Result<Vec<ArchivedAgent>> {
        self.0
            .prepare(
                "SELECT m.id, m.display_name, m.handle, m.description,
                        datetime(a.archived_at, 'localtime'), d.channel_id
                 FROM archived_agents a JOIN members m ON m.id = a.member_id
                 LEFT JOIN direct_conversations d ON d.member_id = m.id ORDER BY m.display_name COLLATE NOCASE",
            )?
            .query_map([], |row| Ok(ArchivedAgent {
                identity: read_agent_profile(row)?,
                archived_at: row.get(4)?,
                conversation: row.get(5)?,
            }))?
            .collect()
    }

    pub fn agent_is_archived(&self, member: i64) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM archived_agents WHERE member_id = ?1)",
            [member],
            |row| row.get(0),
        )
    }

    pub fn archive_agent(&self, member: i64) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO archived_agents(member_id)
             SELECT id FROM members WHERE id = ?1 AND kind = 'agent'
             ON CONFLICT DO NOTHING",
            [member],
        )?;
        if changed == 0 && !self.agent_is_archived(member)? {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "UPDATE channels SET archived_at = coalesce(archived_at, CURRENT_TIMESTAMP)
             WHERE id = (SELECT channel_id FROM direct_conversations WHERE member_id = ?1)",
            [member],
        )?;
        tx.execute(
            "UPDATE agent_runtime_configs SET wake_paused = 1,
                 wake_on_direct = 0, wake_on_mention = 0, wake_on_assignment = 0,
                 wake_on_thread_reply = 0, wake_on_task_comment = 0, wake_on_reminder = 0,
                 wake_on_artifact = 0 WHERE member_id = ?1",
            [member],
        )?;
        tx.execute("DELETE FROM agent_wakes WHERE member_id = ?1", [member])?;
        tx.commit()
    }

    pub fn agent_profile(&self, member: i64) -> Result<AgentIdentity> {
        self.0.query_row("SELECT id, display_name, handle, description FROM members WHERE id = ?1 AND kind = 'agent'",
            [member], read_agent_profile)
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.0.path().filter(|path| !path.is_empty()).map(Path::new)
    }

    pub fn agent_runtime_config(&self, member: i64) -> Result<Option<RuntimeConfig>> {
        self.0.query_row(
            "SELECT program, arguments, directory, wake_on_direct, wake_on_mention, wake_on_assignment, wake_on_thread_reply, wake_on_task_comment, wake_on_reminder, wake_on_artifact, runtime_kind, runtime_model
             FROM agent_runtime_configs WHERE member_id = ?1
             AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = ?1)",
            [member],
            |row| Ok(RuntimeConfig {
                runtime_kind: row.get(10)?,
                model: row.get(11)?,
                program: row.get(0)?,
                arguments: row.get(1)?,
                directory: row.get(2)?,
                wake_on_direct: row.get(3)?,
                wake_on_mention: row.get(4)?,
                wake_on_assignment: row.get(5)?,
                wake_on_thread_reply: row.get(6)?,
                wake_on_task_comment: row.get(7)?,
                wake_on_reminder: row.get(8)?,
                wake_on_artifact: row.get(9)?,
            }),
        ).optional()
    }

    pub fn agent_runtime_summaries(&self) -> Result<HashMap<i64, RuntimeSummary>> {
        self.0
            .prepare(
                "SELECT member_id, program, directory, wake_paused,
                        wake_on_direct OR wake_on_mention OR wake_on_assignment OR wake_on_thread_reply
                        OR wake_on_task_comment OR wake_on_reminder OR wake_on_artifact,
                        runtime_kind, runtime_model
                 FROM agent_runtime_configs",
            )?
            .query_map([], |row| {
                let wakes = match (row.get::<_, bool>(4)?, row.get::<_, bool>(3)?) {
                    (false, _) => WakeState::Disabled,
                    (true, false) => WakeState::Ready,
                    (true, true) => WakeState::Paused,
                };
                Ok((
                    row.get(0)?,
                    RuntimeSummary {
                        runtime_kind: row.get(5)?,
                        model: row.get(6)?,
                        program: row.get(1)?,
                        directory: row.get(2)?,
                        wakes,
                    },
                ))
            })?
            .collect()
    }

    pub fn save_agent_runtime(&self, member: i64, config: &RuntimeConfig) -> Result<()> {
        let runtime_kind = if config.runtime_kind.trim().is_empty() {
            "custom"
        } else {
            config.runtime_kind.trim()
        };
        let tx = self.0.unchecked_transaction()?;
        let changed = tx.execute(
            "INSERT INTO agent_runtime_configs(member_id, program, arguments, directory, wake_on_direct, wake_on_mention, wake_on_assignment, wake_on_thread_reply, wake_on_task_comment, wake_on_reminder, wake_on_artifact, runtime_kind, runtime_model)
             SELECT id, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
             FROM members WHERE id = ?1 AND kind = 'agent'
               AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = ?1)
             ON CONFLICT(member_id) DO UPDATE SET program = excluded.program,
                 arguments = excluded.arguments, directory = excluded.directory,
                 wake_on_direct = excluded.wake_on_direct, wake_on_mention = excluded.wake_on_mention,
                 wake_on_assignment = excluded.wake_on_assignment, wake_on_thread_reply = excluded.wake_on_thread_reply,
                 wake_on_task_comment = excluded.wake_on_task_comment, wake_on_reminder = excluded.wake_on_reminder, wake_on_artifact = excluded.wake_on_artifact,
                 runtime_kind = excluded.runtime_kind, runtime_model = excluded.runtime_model, wake_paused = 0",
            params![member, config.program, config.arguments, config.directory, config.wake_on_direct,
                config.wake_on_mention, config.wake_on_assignment, config.wake_on_thread_reply, config.wake_on_task_comment, config.wake_on_reminder, config.wake_on_artifact, runtime_kind, config.model.trim()],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "DELETE FROM agent_wakes WHERE member_id = ?1 AND
                ((kind = 'direct' AND NOT ?2) OR (kind = 'mention' AND NOT ?3) OR (kind = 'assignment' AND NOT ?4)
                    OR (kind = 'thread' AND NOT ?5) OR (kind = 'task_comment' AND NOT ?6) OR (kind = 'reminder' AND NOT ?7) OR (kind = 'artifact' AND NOT ?8))",
            params![member, config.wake_on_direct, config.wake_on_mention, config.wake_on_assignment, config.wake_on_thread_reply, config.wake_on_task_comment, config.wake_on_reminder, config.wake_on_artifact],
        )?;
        tx.commit()
    }

    pub fn pending_agent_wakes(&self, member: Option<i64>) -> Result<Vec<AgentWake>> {
        self.0
            .prepare(
                "SELECT w.member_id, w.id, w.kind,
                     CASE WHEN w.kind = 'reminder' THEN 'reminder:' || w.reminder_id
                          WHEN w.kind = 'artifact' THEN 'artifact:' || ar.artifact_id ELSE
                         (CASE WHEN dm.channel_id IS NULL THEN '#' || c.name ELSE 'dm:@' || peer.handle END)
                         || CASE WHEN w.task_id IS NOT NULL THEN ':#' || w.task_id
                                 WHEN m.parent_id IS NOT NULL THEN ':' || m.parent_id ELSE '' END
                     END,
                     w.message_id, w.task_id, w.comment_id, w.reminder_id, w.reminder_revision, ar.artifact_id, ar.comment_id, ar.review_id
             FROM agent_runtime_configs config
             JOIN agent_wakes w ON w.id = (
                 SELECT pending.id FROM agent_wakes pending LEFT JOIN channels active ON active.id = pending.channel_id
                 WHERE pending.member_id = config.member_id AND ((active.archived_at IS NULL
                    AND (pending.kind = 'reminder' OR EXISTS (SELECT 1 FROM channel_writers
                         WHERE channel_id = pending.channel_id AND member_id = pending.member_id)))
                    OR EXISTS (SELECT 1 FROM artifact_notices n JOIN artifacts a ON a.id = n.artifact_id
                               WHERE n.id = pending.artifact_notice_id AND a.workspace_wide AND a.deleted_at IS NULL))
                 ORDER BY pending.id LIMIT 1
             )
             LEFT JOIN artifact_notices ar ON ar.id = w.artifact_notice_id
             LEFT JOIN channels c ON c.id = w.channel_id
             LEFT JOIN messages m ON m.id = w.message_id
             LEFT JOIN direct_conversations dm ON dm.channel_id = w.channel_id
             LEFT JOIN members peer ON peer.id = dm.member_id
             WHERE NOT config.wake_paused AND (?1 IS NULL OR config.member_id = ?1)
               AND NOT EXISTS (SELECT 1 FROM archived_agents WHERE member_id = config.member_id)",
            )?
            .query_map([member], |row| {
                Ok(AgentWake {
                    member: row.get(0)?,
                    id: row.get(1)?,
                    kind: row.get(2)?,
                    target: row.get(3)?,
                    message: row.get(4)?,
                    task: row.get(5)?,
                    comment: row.get(6)?,
                    reminder: row.get(7)?,
                    reminder_revision: row.get(8)?,
                    artifact: row.get(9)?,
                    artifact_comment: row.get(10)?,
                    artifact_review: row.get(11)?,
                })
            })?
            .collect()
    }

    pub fn complete_agent_wake(&self, event: &AgentWake) -> Result<()> {
        self.0.execute(
            "DELETE FROM agent_wakes WHERE member_id = ?1 AND id = ?2",
            params![event.member, event.id],
        )?;
        Ok(())
    }

    pub fn pause_failed_agent_wake(&self, event: &AgentWake) -> Result<bool> {
        let changed = self.0.execute(
            "UPDATE agent_runtime_configs SET wake_paused = 1 WHERE member_id = ?1
             AND EXISTS (SELECT 1 FROM agent_wakes WHERE id = ?2 AND member_id = ?1)",
            params![event.member, event.id],
        )?;
        Ok(changed != 0)
    }

    pub fn set_agent_wake_paused(&self, member: i64, paused: bool) -> Result<()> {
        self.0.execute(
            "UPDATE agent_runtime_configs SET wake_paused = ?2 WHERE member_id = ?1
             AND (wake_on_direct OR wake_on_mention OR wake_on_assignment OR wake_on_thread_reply OR wake_on_task_comment OR wake_on_reminder OR wake_on_artifact)",
            params![member, paused],
        )?;
        Ok(())
    }

    pub fn rename_local_member(&self, name: &str) -> Result<()> {
        self.0.execute(
            "UPDATE members SET display_name = ?2 WHERE id = ?1",
            params![LOCAL_MEMBER_ID, name.trim()],
        )?;
        Ok(())
    }

    pub fn send_with_modifier(&self) -> Result<bool> {
        self.0.query_row(
            "SELECT send_with_modifier FROM members WHERE id = ?1",
            [LOCAL_MEMBER_ID],
            |row| row.get(0),
        )
    }

    pub fn set_send_with_modifier(&self, enabled: bool) -> Result<()> {
        self.0.execute(
            "UPDATE members SET send_with_modifier = ?2 WHERE id = ?1",
            params![LOCAL_MEMBER_ID, enabled],
        )?;
        Ok(())
    }

    pub fn create_channel(&self, name: &str) -> Result<i64> {
        self.create_channel_as(LOCAL_MEMBER_ID, name, "")
    }

    pub fn create_channel_as(&self, member: i64, name: &str, description: &str) -> Result<i64> {
        self.create_channel_with_visibility(member, name, description, false)
    }

    pub fn create_channel_with_visibility(
        &self,
        member: i64,
        name: &str,
        description: &str,
        private: bool,
    ) -> Result<i64> {
        let name = validated_channel_name(name)?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let id = tx.query_row(
            "INSERT INTO channels(name, description) VALUES (?1, ?2) RETURNING id",
            params![name, description.trim()],
            |row| row.get(0),
        )?;
        channel_membership::join_channel(&tx, id, member, true)?;
        if private {
            channel_membership::set_visibility(&tx, id, true)?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn set_channel_pinned(&self, id: i64, pinned: bool) -> Result<()> {
        if pinned {
            self.0.execute(
                "INSERT INTO pinned_channels(channel_id)
                 SELECT ?1 WHERE NOT EXISTS (SELECT 1 FROM deleted_channels WHERE channel_id = ?1)
                 ON CONFLICT DO NOTHING",
                [id],
            )?;
        } else {
            self.0
                .execute("DELETE FROM pinned_channels WHERE channel_id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn sidebar_sections(&self) -> Result<Vec<SidebarSection>> {
        self.0
            .prepare("SELECT id, name FROM sidebar_sections ORDER BY id")?
            .query_map([], |row| {
                Ok(SidebarSection {
                    id: row.get(0)?,
                    name: row.get(1)?,
                })
            })?
            .collect()
    }

    pub fn create_sidebar_section(&self, name: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO sidebar_sections(name) VALUES (?1)",
            [name.trim()],
        )?;
        Ok(())
    }

    pub fn place_channel(&self, channel: i64, section: Option<i64>) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE channels SET sidebar_section_id = ?2 WHERE id = ?1",
            params![channel, section],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "DELETE FROM pinned_channels WHERE channel_id = ?1",
            [channel],
        )?;
        tx.commit()
    }

    pub fn update_channel(&self, id: i64, name: &str, description: &str) -> Result<()> {
        self.update_channel_as(LOCAL_MEMBER_ID, id, Some(name), Some(description), None)
    }

    pub fn update_channel_as(
        &self,
        member: i64,
        id: i64,
        name: Option<&str>,
        description: Option<&str>,
        announcement: Option<Option<i64>>,
    ) -> Result<()> {
        self.update_channel_settings(member, id, name, description, announcement, None)
    }

    pub fn update_channel_settings(
        &self,
        member: i64,
        id: i64,
        name: Option<&str>,
        description: Option<&str>,
        announcement: Option<Option<i64>>,
        private: Option<bool>,
    ) -> Result<()> {
        let name = name.map(validated_channel_name).transpose()?;
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        if private.is_some() {
            require_channel_owner(member)?;
        }
        channel_membership::require_channel_admin(&tx, member, id)?;
        if name.is_some() || description.is_some() {
            let changed = tx.execute(
                "UPDATE channels SET name = coalesce(?2, name), description = coalesce(?3, description)
                 WHERE id = ?1 AND archived_at IS NULL
                 AND NOT EXISTS(SELECT 1 FROM direct_conversations WHERE channel_id = ?1)
                 AND NOT EXISTS(SELECT 1 FROM peer_direct_conversations WHERE channel_id = ?1)",
                params![id, name, description.map(str::trim)],
            )?;
            if changed == 0 {
                return Err(artifacts::invalid("Choose an active channel to update."));
            }
        }
        if let Some(artifact) = announcement {
            channel_announcements::set_announcement(&tx, member, id, artifact)?;
        }
        if let Some(private) = private {
            channel_membership::set_visibility(&tx, id, private)?;
        }
        tx.commit()
    }

    pub fn set_channel_archived(&self, id: i64, archived: bool) -> Result<()> {
        self.set_channel_archived_as(LOCAL_MEMBER_ID, id, archived)
    }

    pub fn set_channel_archived_as(&self, member: i64, id: i64, archived: bool) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        channel_membership::require_channel_admin(&tx, member, id)?;
        let changed = tx.execute(
            "UPDATE channels SET archived_at = CASE WHEN ?2
                THEN coalesce(archived_at, CURRENT_TIMESTAMP) ELSE NULL END WHERE id = ?1
             AND NOT EXISTS(SELECT 1 FROM direct_conversations WHERE channel_id = ?1)
             AND NOT EXISTS(SELECT 1 FROM peer_direct_conversations WHERE channel_id = ?1)",
            params![id, archived],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()
    }

    pub fn message_parent(&self, channel: i64, message: i64) -> Result<Option<i64>> {
        self.0.query_row(
            "SELECT parent_id FROM messages WHERE channel_id = ?1 AND id = ?2 AND deleted_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM deleted_channels WHERE channel_id = ?1)",
            params![channel, message],
            |row| row.get(0),
        )
    }

    pub fn resolve_quote(
        &self,
        member: i64,
        channel: i64,
        parent: Option<i64>,
        reference: QuoteReference<'_>,
        excerpt: &str,
    ) -> Result<Option<QuoteSource>> {
        let (local, hosted) = match reference {
            QuoteReference::Local(id) => (Some(id), None),
            QuoteReference::Hosted(reference) => (None, Some(reference)),
        };
        let mut statement = self.0.prepare_cached(
            "SELECT m.id, m.parent_id, member.display_name, datetime(m.created_at, 'localtime'), m.body
             FROM messages m JOIN members member ON member.id = m.author_id
             WHERE m.channel_id = ?2 AND m.deleted_at IS NULL
               AND (m.parent_id IS ?3 OR m.id = ?3)
               AND EXISTS (SELECT 1 FROM channel_readers WHERE member_id = ?1 AND channel_id = ?2)
               AND (m.id = ?4 OR (?5 IS NOT NULL AND EXISTS (
                   SELECT 1 FROM hosted_import_messages remote WHERE remote.message_id = m.id
                     AND NOT remote.placeholder
                     AND substr(remote.remote_id, 1, length(?5)) = ?5 COLLATE NOCASE)))
             LIMIT 2",
        )?;
        let mut rows = statement.query(params![member, channel, parent, local, hosted])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let body: String = row.get(4)?;
        let source = QuoteSource {
            id: row.get(0)?,
            parent: row.get(1)?,
            author: row.get(2)?,
            time: row.get(3)?,
        };
        Ok(
            (rows.next()?.is_none() && quote_reply::matches_excerpt(excerpt, &body))
                .then_some(source),
        )
    }

    pub fn messages(&self, channel: i64, parent: Option<i64>) -> Result<Vec<Message>> {
        self.read_history_as(LOCAL_MEMBER_ID, channel, parent, HistorySlice::Latest, -1)
    }

    pub fn history_page(
        &self,
        channel: i64,
        parent: Option<i64>,
        slice: HistorySlice,
        limit: usize,
    ) -> Result<MessagePage> {
        let messages = self.read_history_as(
            LOCAL_MEMBER_ID,
            channel,
            parent,
            slice,
            i64::try_from(limit).unwrap_or(i64::MAX),
        )?;
        let (has_older, has_newer) = match (messages.first(), messages.last()) {
            (Some(first), Some(last)) => self.0.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM messages m WHERE m.channel_id = ?1
                           AND m.parent_id IS ?2 AND m.id < ?3 AND {VISIBLE_HISTORY_MESSAGE}),
                       EXISTS(SELECT 1 FROM messages m WHERE m.channel_id = ?1
                           AND m.parent_id IS ?2 AND m.id > ?4 AND {VISIBLE_HISTORY_MESSAGE})",
                ),
                params![channel, parent, first.id, last.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?,
            _ => (false, false),
        };
        Ok(MessagePage {
            messages,
            has_older,
            has_newer,
        })
    }

    pub fn message_at(
        &self,
        channel: i64,
        parent: Option<i64>,
        id: i64,
    ) -> Result<Option<Message>> {
        Ok(self
            .read_history_as(LOCAL_MEMBER_ID, channel, parent, HistorySlice::Exact(id), 1)?
            .pop())
    }

    pub fn read_history_as(
        &self,
        member: i64,
        channel: i64,
        parent: Option<i64>,
        slice: HistorySlice,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let (start, end, order) = match slice {
            HistorySlice::Latest => (i64::MIN, i64::MAX, "DESC"),
            HistorySlice::Before(id) => {
                let Some(end) = id.checked_sub(1) else {
                    return Ok(Vec::new());
                };
                (i64::MIN, end, "DESC")
            }
            HistorySlice::After(id) | HistorySlice::UnreadAfter(id) => {
                let Some(start) = id.checked_add(1) else {
                    return Ok(Vec::new());
                };
                (start, i64::MAX, "ASC")
            }
            HistorySlice::Through(id) => (i64::MIN, id, "DESC"),
            HistorySlice::Exact(id) => (id, id, "DESC"),
        };
        let mut query = self.0.prepare_cached(&format!(
                "WITH page AS MATERIALIZED (
                     SELECT m.* FROM messages m WHERE m.channel_id = ?1 AND m.parent_id IS ?2
                         AND m.id BETWEEN ?3 AND ?4 AND {VISIBLE_HISTORY_MESSAGE}
                         AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?6)
                         AND (NOT ?7 OR (m.author_id <> ?6 AND m.deleted_at IS NULL))
                     ORDER BY m.id {order} LIMIT ?5
                 )
                 SELECT m.id, m.body, (SELECT count(*) FROM messages r
                    WHERE r.channel_id = m.channel_id AND r.parent_id = m.id AND r.deleted_at IS NULL),
                    strftime('%H:%M', m.created_at, 'localtime'), m.edited_at IS NOT NULL,
                    m.deleted_at IS NOT NULL,
                    EXISTS (SELECT 1 FROM saved_messages WHERE message_id = m.id),
                    (SELECT json_group_array(json_array(reaction, reactor, display_name, tally)
                                            ORDER BY reaction, reactor)
                     FROM (
                       SELECT reaction, member.id AS reactor, member.display_name, 0 AS tally
                       FROM message_reactions JOIN members member ON member.id = member_id
                       WHERE message_id = m.id
                       UNION ALL
                       SELECT reaction, NULL, NULL, tally FROM imported_message_reactions WHERE message_id = m.id
                     )),
                    source.id, source.channel_id, source.parent_id,
                    coalesce(peer.display_name, '#' || place.name), source.deleted_at IS NULL,
                    author.id, author.display_name, attachment.id, attachment.name,
                    snapshot.body, bundle.snapshot
                 FROM page m LEFT JOIN messages source ON source.id = m.forwarded_from_id
                    AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = source.channel_id AND member_id = ?6)
                 LEFT JOIN channels place ON place.id = source.channel_id
                 LEFT JOIN direct_conversations direct ON direct.channel_id = place.id
                 LEFT JOIN members peer ON peer.id = direct.member_id
                 JOIN members author ON author.id = m.author_id
                 LEFT JOIN attachments attachment ON attachment.message_id = m.id AND m.deleted_at IS NULL
                 LEFT JOIN message_forward_snapshots snapshot ON snapshot.message_id = m.id AND m.deleted_at IS NULL
                 LEFT JOIN message_forward_bundles bundle ON bundle.message_id = m.id AND m.deleted_at IS NULL
                 ORDER BY m.id, attachment.id",
        ))?;
        let unread = matches!(slice, HistorySlice::UnreadAfter(_));
        let mut rows = query.query(params![channel, parent, start, end, limit, member, unread])?;
        let mut messages: Vec<Message> = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if messages.last().is_none_or(|message| message.id != id) {
                let reactions: String = row.get(7)?;
                let forwarded_from = if let Some(message_id) = row.get::<_, Option<i64>>(8)? {
                    Some(ForwardSource {
                        message_id,
                        channel_id: row.get(9)?,
                        parent_id: row.get(10)?,
                        channel_name: row.get(11)?,
                        available: row.get(12)?,
                    })
                } else {
                    None
                };
                messages.push(Message {
                    id,
                    body: row.get(1)?,
                    replies: row.get(2)?,
                    time: row.get(3)?,
                    edited: row.get(4)?,
                    deleted: row.get(5)?,
                    saved: row.get(6)?,
                    attachments: Vec::new(),
                    reactions: message_reactions::decode(&reactions)?,
                    forwarded_from,
                    forwarded_snapshot: row.get(17)?,
                    forwarded_bundle: ForwardBundle::decode(row, 18)?,
                    author: Member {
                        id: row.get(13)?,
                        display_name: row.get(14)?,
                    },
                });
            }
            if let Some(id) = row.get(15)? {
                messages.last_mut().unwrap().attachments.push(Attachment {
                    id,
                    name: row.get(16)?,
                });
            }
        }
        Ok(messages)
    }

    pub fn resolve_message(
        &self,
        member: i64,
        id: i64,
    ) -> Result<Option<(i64, Option<i64>, Message)>> {
        let tx = self.0.unchecked_transaction()?;
        let location = tx.query_row(
            "SELECT m.channel_id, m.parent_id FROM messages m WHERE m.id = ?1 AND m.deleted_at IS NULL
             AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = m.channel_id AND member_id = ?2)",
            params![id, member], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let resolved = if let Some((channel, parent)) = location {
            self.read_history_as(member, channel, parent, HistorySlice::Exact(id), 1)?
                .pop()
                .map(|message| (channel, parent, message))
        } else {
            None
        };
        tx.commit()?;
        Ok(resolved)
    }

    pub fn read_position(&self, member: i64, channel: i64, parent: Option<i64>) -> Result<i64> {
        Ok(self.0.query_row(
            "SELECT last_message_id FROM read_positions WHERE member_id = ?1 AND channel_id = ?2
                AND parent_key = coalesce(?3, 0)",
            params![member, channel, parent], |row| row.get(0),
        ).optional()?.unwrap_or(0))
    }

    pub fn read_around_message(
        &self,
        member: i64,
        channel: i64,
        parent: Option<i64>,
        anchor: i64,
        limit: i64,
    ) -> Result<Vec<Message>> {
        if limit < 1 {
            return Ok(Vec::new());
        }
        let tx = self.0.unchecked_transaction()?;
        let Some(center) = self
            .read_history_as(member, channel, parent, HistorySlice::Exact(anchor), 1)?
            .pop()
            .filter(|message| !message.deleted)
        else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        };
        let total = limit - 1;
        let mut newer =
            self.read_history_as(member, channel, parent, HistorySlice::After(anchor), total)?;
        let older_limit = (total / 2).max(total - newer.len() as i64);
        let mut shown = self.read_history_as(
            member,
            channel,
            parent,
            HistorySlice::Before(anchor),
            older_limit,
        )?;
        newer.truncate((total - shown.len() as i64) as usize);
        shown.push(center);
        shown.extend(newer);
        tx.commit()?;
        Ok(shown)
    }

    pub fn forward_message(
        &self,
        channel: i64,
        source: i64,
        target: i64,
        note: &str,
    ) -> Result<i64> {
        let destination = ForwardDestination {
            channel: target,
            parent: None,
        };
        self.forward_to_many(channel, None, &[source], &[destination], note)
            .map(|ids| ids[0])
    }

    #[cfg(test)]
    pub fn send(&self, channel: i64, parent: Option<i64>, body: &str) -> Result<()> {
        self.send_with_attachments(channel, parent, body, &[], false)
            .map(|_| ())
    }

    pub fn send_with_attachments(
        &self,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        files: &[PendingAttachment],
        as_task: bool,
    ) -> Result<i64> {
        self.write_message(
            channel,
            parent,
            body,
            files,
            PostOrigin::Composer { as_task },
        )
    }

    pub fn post_message(&self, channel: i64, parent: Option<i64>, body: &str) -> Result<i64> {
        self.post_message_as(channel, parent, body, LOCAL_MEMBER_ID)
    }

    pub fn send_draft(
        &self,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        file_ids: &[i64],
        as_task: bool,
    ) -> Result<i64> {
        self.send_draft_as(LOCAL_MEMBER_ID, channel, parent, body, file_ids, as_task)
    }

    pub fn send_draft_as(
        &self,
        author: i64,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        file_ids: &[i64],
        as_task: bool,
    ) -> Result<i64> {
        self.write_message(
            channel,
            parent,
            body,
            &[],
            PostOrigin::Draft {
                author,
                as_task,
                file_ids,
                quote: None,
            },
        )
    }

    pub fn send_quoted_draft(
        &self,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        file_ids: &[i64],
        as_task: bool,
        quote: (i64, &str),
    ) -> Result<i64> {
        self.send_quoted_draft_as(
            LOCAL_MEMBER_ID,
            channel,
            parent,
            body,
            file_ids,
            as_task,
            quote,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_quoted_draft_as(
        &self,
        author: i64,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        file_ids: &[i64],
        as_task: bool,
        quote: (i64, &str),
    ) -> Result<i64> {
        self.write_message(
            channel,
            parent,
            body,
            &[],
            PostOrigin::Draft {
                author,
                as_task,
                file_ids,
                quote: Some(quote),
            },
        )
    }

    pub fn post_message_as(
        &self,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        author: i64,
    ) -> Result<i64> {
        self.post_message_with_uploads(channel, parent, body, author, &[])
    }

    pub fn post_message_with_uploads(
        &self,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        author: i64,
        attachment_ids: &[i64],
    ) -> Result<i64> {
        self.write_message(
            channel,
            parent,
            body,
            &[],
            PostOrigin::External {
                author,
                attachment_ids,
            },
        )
    }

    fn write_message(
        &self,
        channel: i64,
        parent: Option<i64>,
        body: &str,
        files: &[PendingAttachment],
        origin: PostOrigin<'_>,
    ) -> Result<i64> {
        let (author, as_task, clear_draft, expected_files, uploads, quote) = match origin {
            PostOrigin::Composer { as_task } => {
                (LOCAL_MEMBER_ID, as_task, true, None, &[][..], None)
            }
            PostOrigin::Draft {
                author,
                as_task,
                file_ids,
                quote,
            } => (author, as_task, true, Some(file_ids), &[][..], quote),
            PostOrigin::External {
                author,
                attachment_ids,
            } => (author, false, false, None, attachment_ids, None),
        };
        if as_task && parent.is_some() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let (draft_id, saved_files) = match expected_files {
            Some(expected) => checked_draft_attachments(
                &tx,
                channel,
                DraftTarget::Conversation(parent),
                expected,
            )?,
            None => (None, Vec::new()),
        };
        let uploaded_names = uploaded_attachment_names(&tx, channel, author, uploads)?;
        let caption = if body.trim().is_empty() {
            files
                .iter()
                .map(|file| file.name.as_str())
                .chain(saved_files.iter().map(|file| file.name.as_str()))
                .chain(uploaded_names.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            body.trim().to_owned()
        };
        let caption = match quote {
            Some((id, excerpt)) => quote_reply::serialize(excerpt, id, &caption),
            None => caption,
        };
        let id: i64 = tx.query_row(
            "INSERT INTO messages(channel_id, parent_id, body, author_id)
             SELECT ?1, ?2, ?3, ?4 FROM channels c
             WHERE c.id = ?1 AND c.archived_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?4)
             AND (?2 IS NULL OR EXISTS (
                 SELECT 1 FROM messages WHERE channel_id = ?1 AND id = ?2 AND parent_id IS NULL
             )) RETURNING id",
            params![channel, parent, caption, author],
            |row| row.get(0),
        )?;
        if author == LOCAL_MEMBER_ID {
            enqueue_mentions(&tx, channel, id, crate::mentions::handles(body))?;
        }
        for file in files {
            tx.execute(
                "INSERT INTO attachments(message_id, name, bytes) VALUES (?1, ?2, ?3)",
                params![id, file.name, file.bytes],
            )?;
        }
        for upload in uploads {
            tx.execute(
                "UPDATE attachments SET message_id = ?2, staged_channel_id = NULL, staged_by = NULL WHERE id = ?1",
                params![upload, id],
            )?;
        }
        if let Some(draft_id) = draft_id {
            tx.execute(
                "INSERT INTO attachments(message_id, name, bytes)
                 SELECT ?1, name, bytes FROM draft_attachments WHERE draft_id = ?2 ORDER BY id",
                params![id, draft_id],
            )?;
            tx.execute(
                "DELETE FROM draft_attachments WHERE draft_id = ?1",
                [draft_id],
            )?;
        }
        if as_task {
            let (title, description) = task_parts(body);
            tx.execute(
                &format!("INSERT INTO tasks(id, channel_id, title, description, source_message_id, created_by)
                 VALUES ({NEXT_TASK_ID}, ?1, ?2, ?3, ?4, ?5)"),
                params![channel, title, description, id, LOCAL_MEMBER_ID],
            )?;
        }
        if clear_draft {
            tx.execute(
                "DELETE FROM drafts WHERE channel_id = ?1 AND parent_id IS ?2 AND task_id IS NULL AND (body = ?3 OR body = '')
                 AND NOT EXISTS (SELECT 1 FROM draft_attachments WHERE draft_id = drafts.id)",
                params![channel, parent, body],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn stage_attachment(
        &self,
        channel: i64,
        member: i64,
        file: &PendingAttachment,
    ) -> Result<i64> {
        if file.bytes.len() > ATTACHMENT_LIMIT {
            return Err(rusqlite::Error::InvalidParameterName(
                "Attachments are limited to 16 MiB per file.".into(),
            ));
        }
        self.0.query_row(
            "INSERT INTO attachments(staged_channel_id, staged_by, name, bytes)
             SELECT c.id, ?2, ?3, ?4 FROM channels c
             WHERE c.id = ?1 AND c.archived_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?2)
             RETURNING id",
            params![channel, member, file.name, file.bytes],
            |row| row.get(0),
        )
    }

    pub fn attachment_for_member(&self, id: i64, member: i64) -> Result<Vec<u8>> {
        self.read_attachment(id, member, None, true)
    }

    fn read_attachment(
        &self,
        id: i64,
        member: i64,
        limit: Option<usize>,
        include_staged: bool,
    ) -> Result<Vec<u8>> {
        self.0.query_row(
            "SELECT CASE WHEN ?3 IS NULL THEN a.bytes ELSE substr(a.bytes, 1, ?3) END
             FROM attachments a LEFT JOIN messages m ON m.id = a.message_id
             LEFT JOIN task_comments c ON c.id = a.task_comment_id
             LEFT JOIN tasks t ON t.id = c.task_id
             WHERE a.id = ?1
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = coalesce(m.channel_id, t.channel_id, a.staged_channel_id) AND member_id = ?2)
             AND ((?4 AND a.staged_by = ?2) OR (m.id IS NOT NULL AND m.deleted_at IS NULL) OR c.id IS NOT NULL)",
            params![id, member, limit, include_staged], |row| row.get(0),
        )
    }

    pub fn attachment_bytes(&self, id: i64) -> Result<Vec<u8>> {
        self.read_attachment(id, LOCAL_MEMBER_ID, None, false)
    }

    pub fn attachment_prefix(&self, id: i64, limit: usize) -> Result<Vec<u8>> {
        self.read_attachment(id, LOCAL_MEMBER_ID, Some(limit), false)
    }

    pub fn drafts(&self) -> Result<Vec<Draft>> {
        let mut query = self.0.prepare(
            "SELECT d.id, d.channel_id, d.parent_id, d.body, a.id, a.name, length(a.bytes), d.task_id
             FROM drafts d LEFT JOIN draft_attachments a ON a.draft_id = d.id
             ORDER BY d.updated_at DESC NULLS LAST, d.channel_id, d.parent_id, d.task_id, a.id",
        )?;
        let mut rows = query.query([])?;
        let mut drafts = Vec::<Draft>::new();
        let mut previous = None;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            if previous != Some(id) {
                drafts.push(Draft {
                    channel_id: row.get(1)?,
                    parent_id: row.get(2)?,
                    task_id: row.get(7)?,
                    body: row.get(3)?,
                    files: Vec::new(),
                });
                previous = Some(id);
            }
            if let Some(id) = row.get(4)? {
                drafts.last_mut().unwrap().files.push(DraftAttachment {
                    id,
                    name: row.get(5)?,
                    byte_count: row.get(6)?,
                });
            }
        }
        Ok(drafts)
    }

    pub fn save_draft(&self, channel: i64, parent: Option<i64>, body: &str) -> Result<()> {
        self.save_draft_for(channel, DraftTarget::Conversation(parent), body)
    }

    pub fn save_draft_for(&self, channel: i64, target: DraftTarget, body: &str) -> Result<()> {
        let (parent, task) = target.ids();
        if body.is_empty() {
            let tx = self.0.unchecked_transaction()?;
            tx.execute(
                "UPDATE drafts SET body = '', updated_at = unixepoch('subsec')
                 WHERE channel_id = ?1 AND parent_id IS ?2 AND task_id IS ?3 AND body <> ''
                   AND EXISTS (SELECT 1 FROM draft_attachments WHERE draft_id = drafts.id)",
                params![channel, parent, task],
            )?;
            tx.execute(
                "DELETE FROM drafts WHERE channel_id = ?1 AND parent_id IS ?2 AND task_id IS ?3
                   AND NOT EXISTS (SELECT 1 FROM draft_attachments WHERE draft_id = drafts.id)",
                params![channel, parent, task],
            )?;
            return tx.commit();
        }
        let changed = self.0.execute(
            "INSERT INTO drafts(channel_id, parent_id, body, updated_at, task_id)
             SELECT ?1, ?2, ?3, unixepoch('subsec'), ?4
             WHERE NOT EXISTS (SELECT 1 FROM deleted_channels WHERE channel_id = ?1)
             AND (?2 IS NULL OR EXISTS (
                 SELECT 1 FROM messages WHERE channel_id = ?1 AND id = ?2 AND parent_id IS NULL
             )) AND (?4 IS NULL OR EXISTS (SELECT 1 FROM tasks WHERE channel_id = ?1 AND id = ?4))
             ON CONFLICT DO UPDATE SET body = excluded.body,
                 updated_at = CASE WHEN drafts.body <> excluded.body
                     THEN excluded.updated_at ELSE drafts.updated_at END",
            params![channel, parent, body, task],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn add_draft_attachments(
        &self,
        channel: i64,
        parent: Option<i64>,
        files: &[PendingAttachment],
    ) -> Result<Vec<DraftAttachment>> {
        self.add_draft_attachments_for(channel, DraftTarget::Conversation(parent), files)
    }

    pub fn add_draft_attachments_for(
        &self,
        channel: i64,
        target: DraftTarget,
        files: &[PendingAttachment],
    ) -> Result<Vec<DraftAttachment>> {
        let (parent, task) = target.ids();
        let tx = self.0.unchecked_transaction()?;
        let id = tx.query_row(
            "INSERT INTO drafts(channel_id, parent_id, body, updated_at, task_id)
             SELECT c.id, ?2, '', unixepoch('subsec'), ?3 FROM channels c
             WHERE c.id = ?1 AND c.archived_at IS NULL AND (?2 IS NULL OR EXISTS (
                 SELECT 1 FROM messages WHERE channel_id = ?1 AND id = ?2 AND parent_id IS NULL
             )) AND (?3 IS NULL OR EXISTS (SELECT 1 FROM tasks WHERE channel_id = ?1 AND id = ?3))
             ON CONFLICT DO UPDATE SET updated_at = excluded.updated_at RETURNING id",
            params![channel, parent, task],
            |row| row.get(0),
        )?;
        let mut existing = read_draft_attachments(&tx, Some(id))?;
        if files.len() > ATTACHMENT_COUNT.saturating_sub(existing.len()) {
            return Err(rusqlite::Error::InvalidParameterName(
                "Attach up to 8 files per message.".into(),
            ));
        }
        let mut remaining =
            ATTACHMENT_TOTAL.saturating_sub(existing.iter().map(|file| file.byte_count).sum());
        for file in files {
            if file.bytes.len() > ATTACHMENT_LIMIT.min(remaining) {
                return Err(rusqlite::Error::InvalidParameterName(
                    "Attachments are limited to 16 MiB per file and 32 MiB per message.".into(),
                ));
            }
            remaining -= file.bytes.len();
            let file_id = tx.query_row(
                "INSERT INTO draft_attachments(draft_id, name, bytes) VALUES (?1, ?2, ?3) RETURNING id",
                params![id, file.name, file.bytes], |row| row.get(0),
            )?;
            existing.push(DraftAttachment {
                id: file_id,
                name: file.name.clone(),
                byte_count: file.bytes.len(),
            });
        }
        tx.commit()?;
        Ok(existing)
    }

    pub fn remove_draft_attachment(
        &self,
        channel: i64,
        parent: Option<i64>,
        file: i64,
    ) -> Result<Vec<DraftAttachment>> {
        self.remove_draft_attachment_for(channel, DraftTarget::Conversation(parent), file)
    }

    pub fn remove_draft_attachment_for(
        &self,
        channel: i64,
        target: DraftTarget,
        file: i64,
    ) -> Result<Vec<DraftAttachment>> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let id = find_draft(&tx, channel, target)?;
        let changed = tx.execute(
            "DELETE FROM draft_attachments WHERE draft_id = ?1 AND id = ?2",
            params![id, file],
        )?;
        let remaining = read_draft_attachments(&tx, id)?;
        if changed != 0 {
            if remaining.is_empty() {
                tx.execute("DELETE FROM drafts WHERE id = ?1 AND body = ''", [id])?;
            }
            tx.execute(
                "UPDATE drafts SET updated_at = unixepoch('subsec') WHERE id = ?1",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(remaining)
    }

    pub fn tasks(&self, channel: i64) -> Result<Vec<Task>> {
        self.tasks_as(LOCAL_MEMBER_ID, Some(channel))
    }

    pub fn task_exists(&self, channel: i64, id: i64) -> Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE channel_id = ?1 AND id = ?2
                            AND NOT EXISTS (SELECT 1 FROM deleted_channels WHERE channel_id = ?1))",
            params![channel, id],
            |row| row.get(0),
        )
    }

    pub fn delete_task(&self, channel: i64, id: i64, member: i64, revision: i64) -> Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM tasks WHERE channel_id = ?1 AND id = ?2 AND revision = ?4
             AND (created_by = ?3 OR ?3 = ?5)
             AND EXISTS (SELECT 1 FROM channels c
                         WHERE c.id = ?1 AND c.archived_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?3))",
            params![channel, id, member, revision, LOCAL_MEMBER_ID],
        )? == 1)
    }

    pub fn workspace_tasks(&self) -> Result<Vec<Task>> {
        self.tasks_as(LOCAL_MEMBER_ID, None)
    }

    pub fn tasks_as(&self, member: i64, channel: Option<i64>) -> Result<Vec<Task>> {
        self.0
            .prepare(
                "SELECT t.id, t.channel_id, t.title, t.status, m.id, t.description,
                        t.created_by, assignee.id, assignee.display_name, t.revision, t.assignment_reason
                 FROM tasks t LEFT JOIN messages m
                    ON m.id = t.source_message_id AND m.channel_id = t.channel_id
                    AND m.deleted_at IS NULL
                 LEFT JOIN members assignee ON assignee.id = t.assignee_id
                 WHERE (?1 IS NULL OR t.channel_id = ?1)
                    AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = t.channel_id AND member_id = ?2)
                 ORDER BY CASE WHEN ?1 IS NULL THEN -t.id ELSE t.id END",
            )?
            .query_map(params![channel, member], |row| {
                let assignee = if let Some(id) = row.get::<_, Option<i64>>(7)? {
                    Some(Member {
                        id,
                        display_name: row.get(8)?,
                    })
                } else {
                    None
                };
                Ok(Task {
                    id: row.get(0)?,
                    channel_id: row.get(1)?,
                    title: row.get(2)?,
                    status: row.get(3)?,
                    source_message_id: row.get(4)?,
                    description: row.get(5)?,
                    created_by: row.get(6)?,
                    assignee,
                    revision: row.get(9)?,
                    assignment_reason: row.get(10)?,
                })
            })?
            .collect()
    }

    pub fn edit_message(&self, channel: i64, id: i64, original: &str, body: &str) -> Result<bool> {
        self.edit_message_as(LOCAL_MEMBER_ID, channel, id, original, body)
    }

    pub fn edit_message_as(
        &self,
        actor: i64,
        channel: i64,
        id: i64,
        original: &str,
        body: &str,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        let body = body.trim();
        let changed = tx.execute(
            "UPDATE messages SET body = ?4, edited_at = CURRENT_TIMESTAMP
             WHERE channel_id = ?1 AND id = ?2 AND body = ?3 AND deleted_at IS NULL AND author_id = ?5
             AND NOT EXISTS (SELECT 1 FROM message_forward_bundles WHERE message_id = ?2)
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)
             AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?5)",
            params![channel, id, original, body, actor],
        )?;
        if changed == 1 && body.contains('@') {
            let previous = crate::mentions::handles(original);
            let mut added = crate::mentions::handles(body);
            added.retain(|handle| !previous.contains(handle));
            enqueue_mentions(&tx, channel, id, added)?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn delete_message(&self, channel: i64, id: i64) -> Result<()> {
        self.delete_message_as(LOCAL_MEMBER_ID, channel, id)?;
        Ok(())
    }

    pub fn delete_message_as(&self, actor: i64, channel: i64, id: i64) -> Result<bool> {
        let tx = self.0.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE messages SET body = 'Message deleted', deleted_at = CURRENT_TIMESTAMP
             WHERE channel_id = ?1 AND id = ?2 AND deleted_at IS NULL AND author_id = ?3
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)",
            params![channel, id, actor],
        )?;
        if changed == 1 {
            tx.execute(
                "DELETE FROM message_forward_bundles WHERE message_id = ?1",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn focus_target(&self, member: i64) -> Result<Option<(String, String, String)>> {
        self.0
            .query_row(
                "SELECT target, note, updated_at FROM member_focus WHERE member_id = ?1",
                [member],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
    }

    pub fn set_focus_target(&self, member: i64, target: &str, note: &str) -> Result<()> {
        let target = target.trim();
        if target.is_empty() {
            return Err(artifacts::invalid("Focus target cannot be empty."));
        }
        self.0.execute(
            "INSERT INTO member_focus(member_id, target, note, updated_at)
             VALUES (?1, ?2, ?3, CURRENT_TIMESTAMP)
             ON CONFLICT(member_id) DO UPDATE SET
                 target = excluded.target,
                 note = excluded.note,
                 updated_at = CURRENT_TIMESTAMP",
            params![member, target, note.trim()],
        )?;
        Ok(())
    }

    pub fn clear_focus_target(&self, member: i64) -> Result<()> {
        self.0
            .execute("DELETE FROM member_focus WHERE member_id = ?1", [member])?;
        Ok(())
    }

    pub fn search_messages(
        &self,
        channel: Option<i64>,
        query: &str,
    ) -> Result<Vec<MessagePreview>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.search_messages_filtered(&MessageSearch {
            member: LOCAL_MEMBER_ID,
            query,
            channel,
            thread: None,
            sender: None,
            sort: SearchSort::Recent,
            limit: 100,
            dates: &SearchDates::default(),
            offset: 0,
            cursor: None,
        })
        .map(|page| page.hits)
    }

    pub fn search_messages_filtered(
        &self,
        search: &MessageSearch<'_>,
    ) -> Result<MessageSearchPage> {
        let phrase = search_phrase(search.query);
        let by_relevance = phrase.is_some() && search.sort == SearchSort::Relevant;
        if search.cursor.is_some() && (by_relevance || search.offset != 0) {
            return Err(rusqlite::Error::InvalidParameterName(
                "search cursor".into(),
            ));
        }
        let (source, matches) = if phrase.is_some() {
            (
                "message_search JOIN messages m ON m.id = message_search.rowid",
                "message_search MATCH ?1",
            )
        } else {
            ("messages m", "?1 IS NULL")
        };
        let order = if by_relevance {
            "bm25(message_search), m.created_at DESC, m.id DESC"
        } else {
            "m.created_at DESC, m.id DESC"
        };
        let sql = format!(
            "SELECT m.id, m.channel_id, m.parent_id, m.body, m.created_at FROM {source}
             WHERE {matches} AND m.deleted_at IS NULL AND (?2 IS NULL OR m.channel_id = ?2)
                 AND (?3 IS NULL OR m.parent_id = ?3 OR m.id = ?3)
                 AND (?4 IS NULL OR m.author_id = ?4)
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = m.channel_id AND member_id = ?5)
                 AND (?7 IS NULL OR m.created_at >= ?7) AND (?8 IS NULL OR m.created_at < ?8)
                 AND (?10 IS NULL OR (m.created_at, m.id) < (?10, ?11))
             ORDER BY {order} LIMIT ?6 OFFSET ?9"
        );
        let mut rows: Vec<(MessagePreview, String)> = self
            .0
            .prepare_cached(&sql)?
            .query_map(
                params![
                    phrase,
                    search.channel,
                    search.thread,
                    search.sender,
                    search.member,
                    i64::from(search.limit) + 1,
                    search.dates.after,
                    search.dates.before,
                    search.offset,
                    search.cursor.map(|cursor| cursor.created_at.as_str()),
                    search.cursor.map(|cursor| cursor.id)
                ],
                |row| {
                    Ok((
                        MessagePreview {
                            id: row.get(0)?,
                            channel_id: row.get(1)?,
                            parent_id: row.get(2)?,
                            body: row.get(3)?,
                        },
                        row.get(4)?,
                    ))
                },
            )?
            .collect::<Result<_>>()?;
        let has_more = rows.len() > search.limit as usize;
        if has_more {
            rows.pop();
        }
        let next_cursor = if has_more && !by_relevance {
            rows.last().map(|(hit, timestamp)| SearchCursor {
                created_at: timestamp.clone(),
                id: hit.id,
            })
        } else {
            None
        };
        Ok(MessageSearchPage {
            hits: rows.into_iter().map(|(hit, _)| hit).collect(),
            has_more,
            next_cursor,
        })
    }

    pub fn set_message_saved(&self, id: i64, saved: bool) -> Result<()> {
        if saved {
            self.0.execute(
                "INSERT INTO saved_messages(message_id)
                 SELECT id FROM messages WHERE id = ?1 AND deleted_at IS NULL
                 ON CONFLICT(message_id) DO NOTHING",
                [id],
            )?;
        } else {
            self.0
                .execute("DELETE FROM saved_messages WHERE message_id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn saved_messages(&self) -> Result<Vec<MessagePreview>> {
        self.0
            .prepare(
                "SELECT m.id, m.channel_id, m.parent_id, m.body FROM saved_messages s
             JOIN messages m ON m.id = s.message_id WHERE m.deleted_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM deleted_channels d WHERE d.channel_id = m.channel_id)
             ORDER BY s.id DESC",
            )?
            .query_map([], |row| {
                Ok(MessagePreview {
                    id: row.get(0)?,
                    channel_id: row.get(1)?,
                    parent_id: row.get(2)?,
                    body: row.get(3)?,
                })
            })?
            .collect()
    }

    pub fn create_task(&self, channel: i64, title: &str) -> Result<i64> {
        self.create_task_as(channel, title, LOCAL_MEMBER_ID)
    }

    pub fn create_task_as(&self, channel: i64, title: &str, author: i64) -> Result<i64> {
        let body = title.trim();
        let (title, description) = task_parts(body);
        let tx = self.0.unchecked_transaction()?;
        let message_id: i64 = tx.query_row(
            "INSERT INTO messages(channel_id, body, author_id)
             SELECT c.id, ?2, ?3 FROM channels c
             WHERE c.id = ?1 AND c.archived_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?3) RETURNING id",
            params![channel, body, author],
            |row| row.get(0),
        )?;
        if author == LOCAL_MEMBER_ID {
            enqueue_mentions(&tx, channel, message_id, crate::mentions::handles(body))?;
        }
        let id = tx.query_row(
            &format!("INSERT INTO tasks(id, channel_id, title, source_message_id, description, created_by)
             VALUES ({NEXT_TASK_ID}, ?1, ?2, ?3, ?4, ?5)
             RETURNING id"),
            params![channel, title, message_id, description, author],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn create_task_from_message(&self, channel: i64, source: i64, title: &str) -> Result<i64> {
        self.create_task_from_message_as(channel, source, title, LOCAL_MEMBER_ID)
    }

    pub fn create_task_from_message_as(
        &self,
        channel: i64,
        source: i64,
        title: &str,
        author: i64,
    ) -> Result<i64> {
        self.0.query_row(
            &format!("INSERT INTO tasks(id, channel_id, title, source_message_id, created_by)
             SELECT {NEXT_TASK_ID}, m.channel_id, ?3, m.id, ?4 FROM messages m JOIN channels c ON c.id = m.channel_id
             WHERE c.id = ?1 AND m.id = ?2 AND m.parent_id IS NULL
                 AND m.deleted_at IS NULL AND c.archived_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?4)
             RETURNING id"),
            params![channel, source, title.trim(), author],
            |row| row.get(0),
        )
    }

    pub fn set_task_status(
        &self,
        channel: i64,
        id: i64,
        status: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        self.set_task_status_as(LOCAL_MEMBER_ID, channel, id, status, reason)
    }

    pub fn set_task_status_as(
        &self,
        member: i64,
        channel: i64,
        id: i64,
        status: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        let reason = reason
            .filter(|_| status == "backlog")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO task_status_history(task_id, status, reason)
             SELECT t.id, ?3, ?4 FROM tasks t JOIN channels c ON c.id = t.channel_id
             WHERE t.channel_id = ?1 AND t.id = ?2 AND t.status <> ?3 AND c.archived_at IS NULL
               AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?5)",
            params![channel, id, status, reason, member],
        )?;
        let changed = tx.execute(
            "UPDATE tasks SET status = ?3 WHERE channel_id = ?1 AND id = ?2
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)
             AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?4)",
            params![channel, id, status, member],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()
    }

    pub fn update_task_details(
        &self,
        channel: i64,
        id: i64,
        original: (&str, &str),
        updated: (&str, &str),
    ) -> Result<bool> {
        self.update_task_details_as(LOCAL_MEMBER_ID, channel, id, original, updated)
    }

    pub fn update_task_details_as(
        &self,
        member: i64,
        channel: i64,
        id: i64,
        original: (&str, &str),
        updated: (&str, &str),
    ) -> Result<bool> {
        let changed = self.0.execute(
            "UPDATE tasks SET title = ?5, description = ?6
             WHERE channel_id = ?1 AND id = ?2 AND title = ?3 AND description = ?4
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)
             AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?7)",
            params![
                channel,
                id,
                original.0,
                original.1,
                updated.0.trim(),
                updated.1.trim(),
                member
            ],
        )?;
        Ok(changed == 1)
    }

    pub fn set_task_assigned_to_me(&self, channel: i64, id: i64, assigned: bool) -> Result<()> {
        let changed = self.0.execute(
            "UPDATE tasks SET assignee_id = CASE WHEN ?4 THEN ?3 ELSE NULL END,
                 assignment_reason = CASE WHEN ?4 AND assignee_id IS ?3 THEN assignment_reason ELSE NULL END
             WHERE channel_id = ?1 AND id = ?2 AND (assignee_id IS NULL OR assignee_id = ?3)
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)",
            params![channel, id, LOCAL_MEMBER_ID, assigned],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn assign_task(
        &self,
        channel: i64,
        id: i64,
        expected: Option<i64>,
        assignee: Option<i64>,
    ) -> Result<bool> {
        self.update_task_assignment(
            channel,
            id,
            TaskAssignment {
                expected_assignee: expected,
                expected_revision: None,
                assignee,
                reason: None,
            },
        )
    }

    pub fn update_task_assignment(
        &self,
        channel: i64,
        id: i64,
        assignment: TaskAssignment<'_>,
    ) -> Result<bool> {
        self.update_task_assignment_as(LOCAL_MEMBER_ID, channel, id, assignment)
    }

    pub fn update_task_assignment_as(
        &self,
        member: i64,
        channel: i64,
        id: i64,
        assignment: TaskAssignment<'_>,
    ) -> Result<bool> {
        let TaskAssignment {
            expected_assignee,
            expected_revision,
            assignee,
            reason,
        } = assignment;
        let reason = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .filter(|_| assignee.is_some());
        let tx = self.0.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE tasks SET assignee_id = ?4,
                 assignment_reason = CASE WHEN assignee_id IS ?4 THEN coalesce(?6, assignment_reason) ELSE ?6 END
             WHERE channel_id = ?1 AND id = ?2 AND assignee_id IS ?3
             AND (?5 IS NULL OR revision = ?5)
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)
             AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?7)
             AND (?4 IS NULL OR EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?4))",
            params![channel, id, expected_assignee, assignee, expected_revision, reason, member],
        )? == 1;
        if changed
            && expected_assignee != assignee
            && let Some(assignee) = assignee
        {
            tx.execute(
                "INSERT INTO agent_wakes(member_id, channel_id, kind, task_id)
                 SELECT config.member_id, ?1, 'assignment', ?2 FROM agent_runtime_configs config
                 LEFT JOIN direct_conversations dm ON dm.channel_id = ?1
                 WHERE config.member_id = ?3 AND config.wake_on_assignment
                     AND (dm.channel_id IS NULL OR dm.member_id = ?3)
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?3)",
                params![channel, id, assignee],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn set_task_claim(&self, channel: i64, id: i64, member: i64, claim: bool) -> Result<bool> {
        Ok(self.0.execute(
            "UPDATE tasks SET assignee_id = CASE WHEN ?4 THEN ?3 END, assignment_reason = NULL
             WHERE channel_id = ?1 AND id = ?2 AND assignee_id IS CASE WHEN NOT ?4 THEN ?3 END
             AND (NOT ?4 OR status NOT IN ('done', 'closed'))
             AND EXISTS (SELECT 1 FROM channels WHERE id = ?1 AND archived_at IS NULL)
             AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?3)",
            params![channel, id, member, claim],
        )? == 1)
    }

    pub fn task_status_history(&self, channel: i64, id: i64) -> Result<Vec<TaskStatusChange>> {
        self.task_status_history_as(LOCAL_MEMBER_ID, channel, id)
    }

    pub fn task_status_history_as(
        &self,
        member: i64,
        channel: i64,
        id: i64,
    ) -> Result<Vec<TaskStatusChange>> {
        self.0
            .prepare(
                "SELECT h.status, h.reason, datetime(h.created_at, 'localtime')
             FROM task_status_history h JOIN tasks t ON t.id = h.task_id
             WHERE t.channel_id = ?1 AND t.id = ?2
                AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?3)
             ORDER BY h.id DESC",
            )?
            .query_map(params![channel, id, member], |row| {
                Ok(TaskStatusChange {
                    status: row.get(0)?,
                    reason: row.get(1)?,
                    time: row.get(2)?,
                })
            })?
            .collect()
    }

    pub fn task_revision_history(&self, channel: i64, id: i64) -> Result<Vec<TaskRevision>> {
        self.task_revision_history_as(LOCAL_MEMBER_ID, channel, id)
    }

    pub fn task_revision_history_as(
        &self,
        member: i64,
        channel: i64,
        id: i64,
    ) -> Result<Vec<TaskRevision>> {
        self.0
            .prepare(
                "SELECT r.revision, datetime(r.created_at, 'localtime'), r.title, r.description,
                    r.status, assignee.display_name, r.assignment_reason
             FROM task_revisions r JOIN tasks t ON t.id = r.task_id
             LEFT JOIN members assignee ON assignee.id = r.assignee_id
             WHERE t.channel_id = ?1 AND r.task_id = ?2
                AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?3)
             ORDER BY r.revision DESC",
            )?
            .query_map(params![channel, id, member], |row| {
                Ok(TaskRevision {
                    revision: row.get(0)?,
                    time: row.get(1)?,
                    title: row.get(2)?,
                    description: row.get(3)?,
                    status: row.get(4)?,
                    assignee: row.get(5)?,
                    assignment_reason: row.get(6)?,
                })
            })?
            .collect()
    }

    pub fn followed_tasks(&self, member: i64) -> Result<Vec<TaskFollow>> {
        self.0
            .prepare(
                "SELECT t.channel_id, t.id, t.title, count(c.id), max(c.id), max(unixepoch(c.created_at))
             FROM task_follows f JOIN tasks t ON t.id = f.task_id
             LEFT JOIN task_read_positions r ON r.member_id = f.member_id AND r.task_id = t.id
             LEFT JOIN task_comments c ON c.task_id = t.id AND c.author_id <> ?1 AND c.deleted_at IS NULL
                 AND c.id > max(f.last_comment_id, coalesce(r.last_comment_id, 0))
             WHERE f.member_id = ?1
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = t.channel_id AND member_id = ?1)
             GROUP BY t.id ORDER BY t.id DESC",
            )?
            .query_map(params![member], |row| {
                Ok(TaskFollow {
                    channel_id: row.get(0)?,
                    task_id: row.get(1)?,
                    title: row.get(2)?,
                    unread: row.get(3)?,
                    activity_through: row.get(4)?,
                    activity_at: row.get(5)?,
                })
            })?
            .collect()
    }

    pub fn set_task_followed(
        &self,
        member: i64,
        channel: i64,
        task: i64,
        followed: bool,
    ) -> Result<()> {
        if followed {
            self.0.query_row(
                "SELECT t.id FROM tasks t
                 WHERE t.channel_id = ?2 AND t.id = ?3
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = t.channel_id AND member_id = ?1)",
                params![member, channel, task], |row| row.get::<_, i64>(0),
            )?;
            self.0.execute(
                "INSERT INTO task_follows(member_id, task_id, last_comment_id)
                 VALUES (?1, ?2, coalesce((SELECT max(id) FROM task_comments WHERE task_id = ?2), 0))
                 ON CONFLICT(member_id, task_id) DO NOTHING",
                params![member, task],
            )?;
        } else {
            self.0.execute(
                "DELETE FROM task_follows WHERE member_id = ?1 AND task_id IN (SELECT id FROM tasks WHERE channel_id = ?2 AND id = ?3)",
                params![member, channel, task],
            )?;
        }
        Ok(())
    }

    pub fn mark_task_comments_read(&self, member: i64, task: i64, comment: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO task_read_positions(member_id, task_id, last_comment_id)
             SELECT ?1, t.id, c.id FROM tasks t JOIN task_comments c ON c.task_id = t.id
             WHERE t.id = ?2 AND c.id = ?3
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = t.channel_id AND member_id = ?1)
             ON CONFLICT(member_id, task_id) DO UPDATE SET last_comment_id = excluded.last_comment_id
             WHERE last_comment_id < excluded.last_comment_id",
            params![member, task, comment],
        )?;
        Ok(())
    }

    pub fn task_comments(&self, channel: i64, task: i64) -> Result<Vec<TaskComment>> {
        self.task_comments_as(LOCAL_MEMBER_ID, channel, task)
    }

    pub fn task_comments_as(
        &self,
        member: i64,
        channel: i64,
        task: i64,
    ) -> Result<Vec<TaskComment>> {
        let comments = self
            .0
            .prepare(
                "SELECT c.id, author.display_name, c.body, datetime(c.created_at, 'localtime'),
                        c.author_id, c.edited_at IS NOT NULL
             FROM task_comments c JOIN tasks t ON t.id = c.task_id
             JOIN members author ON author.id = c.author_id
             WHERE t.channel_id = ?1 AND t.id = ?2 AND c.deleted_at IS NULL
                AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?3)
             ORDER BY c.id",
            )?
            .query_map(params![channel, task, member], read_task_comment)?
            .collect::<Result<Vec<_>>>()?;
        self.with_task_comment_attachments(comments)
    }

    pub fn search_task_comments(
        &self,
        channel: i64,
        task: i64,
        query: &str,
    ) -> Result<Vec<TaskComment>> {
        self.search_task_comments_as(LOCAL_MEMBER_ID, channel, task, query)
    }

    pub fn search_task_comments_as(
        &self,
        member: i64,
        channel: i64,
        task: i64,
        query: &str,
    ) -> Result<Vec<TaskComment>> {
        let Some(phrase) = search_phrase(query) else {
            return Ok(Vec::new());
        };
        let comments = self
            .0
            .prepare(
                "SELECT c.id, author.display_name, c.body, datetime(c.created_at, 'localtime'),
                        c.author_id, c.edited_at IS NOT NULL
             FROM task_comment_search JOIN task_comments c ON c.id = task_comment_search.rowid
             JOIN tasks t ON t.id = c.task_id JOIN members author ON author.id = c.author_id
             WHERE task_comment_search MATCH ?3 AND t.channel_id = ?1 AND t.id = ?2 AND c.deleted_at IS NULL
                AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?1 AND member_id = ?4)
             ORDER BY c.id DESC LIMIT 100",
            )?
            .query_map(params![channel, task, phrase, member], read_task_comment)?
            .collect::<Result<Vec<_>>>()?;
        self.with_task_comment_attachments(comments)
    }

    fn with_task_comment_attachments(
        &self,
        mut comments: Vec<TaskComment>,
    ) -> Result<Vec<TaskComment>> {
        let mut query = self
            .0
            .prepare("SELECT id, name FROM attachments WHERE task_comment_id = ?1 ORDER BY id")?;
        for comment in &mut comments {
            comment.attachments = query
                .query_map([comment.id], |row| {
                    Ok(Attachment {
                        id: row.get(0)?,
                        name: row.get(1)?,
                    })
                })?
                .collect::<Result<Vec<_>>>()?;
        }
        Ok(comments)
    }

    pub fn post_task_comment(&self, channel: i64, task: i64, body: &str) -> Result<i64> {
        self.post_task_comment_as(channel, task, body, LOCAL_MEMBER_ID)
    }

    pub fn edit_task_comment(
        &self,
        channel: i64,
        task: i64,
        id: i64,
        original: &str,
        body: &str,
    ) -> Result<bool> {
        self.change_task_comment(channel, task, id, original, Some(body.trim()))
    }

    pub fn delete_task_comment(
        &self,
        channel: i64,
        task: i64,
        id: i64,
        original: &str,
    ) -> Result<bool> {
        self.change_task_comment(channel, task, id, original, None)
    }

    fn change_task_comment(
        &self,
        channel: i64,
        task: i64,
        id: i64,
        original: &str,
        body: Option<&str>,
    ) -> Result<bool> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let changed = tx.execute(
            "UPDATE task_comments
             SET body = coalesce(?6, '[deleted]'),
                 edited_at = CASE WHEN ?6 IS NOT NULL AND body <> ?6 THEN CURRENT_TIMESTAMP ELSE edited_at END,
                 deleted_at = CASE WHEN ?6 IS NULL THEN CURRENT_TIMESTAMP END
             WHERE id = ?3 AND task_id = ?2 AND author_id = ?4 AND body = ?5 AND deleted_at IS NULL
                 AND EXISTS (SELECT 1 FROM tasks t JOIN channels c ON c.id = t.channel_id
                             WHERE t.id = ?2 AND c.id = ?1 AND c.archived_at IS NULL)
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = ?4)
                 AND (?6 IS NULL OR ?6 <> '')",
            params![channel, task, id, LOCAL_MEMBER_ID, original, body],
        )? != 0;
        if changed {
            if let Some(body) = body {
                let previous_mentions = crate::mentions::handles(original);
                let updated_mentions = crate::mentions::handles(body);
                enqueue_task_comment_mentions(
                    &tx,
                    channel,
                    task,
                    id,
                    updated_mentions
                        .difference(&previous_mentions)
                        .map(String::as_str),
                )?;
            } else {
                // Retain the ID so subsequent comments always advance existing read positions.
                tx.execute("DELETE FROM attachments WHERE task_comment_id = ?1", [id])?;
                tx.execute("DELETE FROM agent_wakes WHERE comment_id = ?1", [id])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn post_task_comment_as(
        &self,
        channel: i64,
        task: i64,
        body: &str,
        author: i64,
    ) -> Result<i64> {
        self.post_task_comment_with_uploads(channel, task, body, author, &[])
    }

    pub fn post_task_comment_with_uploads(
        &self,
        channel: i64,
        task: i64,
        body: &str,
        author: i64,
        uploads: &[i64],
    ) -> Result<i64> {
        self.write_task_comment(
            channel,
            task,
            body,
            author,
            TaskCommentFiles::Uploads(uploads),
        )
    }

    pub fn send_task_comment_draft(
        &self,
        channel: i64,
        task: i64,
        body: &str,
        file_ids: &[i64],
    ) -> Result<i64> {
        self.write_task_comment(
            channel,
            task,
            body,
            LOCAL_MEMBER_ID,
            TaskCommentFiles::Draft(file_ids),
        )
    }

    fn write_task_comment(
        &self,
        channel: i64,
        task: i64,
        body: &str,
        author: i64,
        files: TaskCommentFiles<'_>,
    ) -> Result<i64> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let (draft, names, uploads) = match files {
            TaskCommentFiles::Uploads(uploads) => (
                None,
                uploaded_attachment_names(&tx, channel, author, uploads)?,
                uploads,
            ),
            TaskCommentFiles::Draft(expected) => {
                let (draft, files) =
                    checked_draft_attachments(&tx, channel, DraftTarget::Task(task), expected)?;
                (
                    draft,
                    files.into_iter().map(|file| file.name).collect(),
                    &[][..],
                )
            }
        };
        let caption = if body.trim().is_empty() {
            names.join(", ")
        } else {
            body.trim().to_owned()
        };
        let id = tx.query_row(
            "INSERT INTO task_comments(task_id, author_id, body)
             SELECT t.id, ?3, ?4 FROM tasks t JOIN channels c ON c.id = t.channel_id
             WHERE t.channel_id = ?1 AND t.id = ?2 AND c.archived_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = c.id AND member_id = ?3) RETURNING id",
            params![channel, task, author, caption],
            |row| row.get(0),
        )?;
        if let Some(draft) = draft {
            tx.execute(
                "INSERT INTO attachments(task_comment_id, name, bytes)
                 SELECT ?1, name, bytes FROM draft_attachments WHERE draft_id = ?2 ORDER BY id",
                params![id, draft],
            )?;
            tx.execute("DELETE FROM draft_attachments WHERE draft_id = ?1", [draft])?;
            tx.execute(
                "DELETE FROM drafts WHERE id = ?1 AND (body = ?2 OR body = '')",
                params![draft, body],
            )?;
        }
        for upload in uploads {
            tx.execute(
                "UPDATE attachments SET task_comment_id = ?2, staged_channel_id = NULL, staged_by = NULL WHERE id = ?1",
                params![upload, id],
            )?;
        }
        if author == LOCAL_MEMBER_ID {
            let handles = crate::mentions::handles(body);
            enqueue_task_comment_mentions(
                &tx,
                channel,
                task,
                id,
                handles.iter().map(String::as_str),
            )?;
        }
        tx.commit()?;
        Ok(id)
    }
}

fn enqueue_task_comment_mentions<'a>(
    db: &Connection,
    channel: i64,
    task: i64,
    id: i64,
    handles: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    for handle in handles {
        db.execute(
            "INSERT INTO task_follows(member_id, task_id, last_comment_id)
             SELECT m.id, ?2, ?3 - 1 FROM members m LEFT JOIN direct_conversations dm ON dm.channel_id = ?1
             WHERE m.handle = ?4 AND (dm.channel_id IS NULL OR m.id = dm.member_id)
         AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = m.id)
             ON CONFLICT(member_id, task_id) DO NOTHING",
            params![channel, task, id, handle],
        )?;
        db.execute(
            "INSERT INTO agent_wakes(member_id, channel_id, kind, task_id, comment_id)
             SELECT m.id, ?1, 'task_comment', ?2, ?3 FROM members m
             JOIN agent_runtime_configs config ON config.member_id = m.id
             LEFT JOIN direct_conversations dm ON dm.channel_id = ?1
             WHERE m.handle = ?4 AND config.wake_on_task_comment AND (dm.channel_id IS NULL OR m.id = dm.member_id)
         AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = m.id)
             ON CONFLICT(member_id, comment_id) WHERE comment_id IS NOT NULL DO NOTHING",
            params![channel, task, id, handle],
        )?;
    }
    Ok(())
}

fn uploaded_attachment_names(
    db: &Connection,
    channel: i64,
    author: i64,
    uploads: &[i64],
) -> Result<Vec<String>> {
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    if uploads.len() > ATTACHMENT_COUNT {
        return Err(rusqlite::Error::InvalidParameterName(
            "Attach up to 8 files.".into(),
        ));
    }
    let mut uploaded_names = Vec::with_capacity(uploads.len());
    let mut total = 0;
    let mut query = db.prepare_cached(
        "SELECT name, length(bytes) FROM attachments WHERE id = ?1 AND staged_channel_id = ?2 AND staged_by = ?3",
    )?;
    for (index, upload) in uploads.iter().enumerate() {
        if uploads[..index].contains(upload) {
            return Err(rusqlite::Error::InvalidParameterName(
                "Use each attachment ID once.".into(),
            ));
        }
        let (name, size): (String, usize) = query
            .query_row(params![upload, channel, author], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?
            .ok_or_else(|| {
                rusqlite::Error::InvalidParameterName(format!(
                    "Attachment {upload} is unavailable for this sender and target."
                ))
            })?;
        total += size;
        if total > ATTACHMENT_TOTAL {
            return Err(rusqlite::Error::InvalidParameterName(
                "Attachments are limited to 32 MiB per post.".into(),
            ));
        }
        uploaded_names.push(name);
    }
    Ok(uploaded_names)
}

fn read_draft_attachments(db: &Connection, draft: Option<i64>) -> Result<Vec<DraftAttachment>> {
    let Some(draft) = draft else {
        return Ok(Vec::new());
    };
    db.prepare(
        "SELECT id, name, length(bytes) FROM draft_attachments WHERE draft_id = ?1 ORDER BY id",
    )?
    .query_map([draft], |row| {
        Ok(DraftAttachment {
            id: row.get(0)?,
            name: row.get(1)?,
            byte_count: row.get(2)?,
        })
    })?
    .collect()
}

fn find_draft(db: &Connection, channel: i64, target: DraftTarget) -> Result<Option<i64>> {
    let (parent, task) = target.ids();
    db.query_row(
        "SELECT id FROM drafts WHERE channel_id = ?1 AND parent_id IS ?2 AND task_id IS ?3",
        params![channel, parent, task],
        |row| row.get(0),
    )
    .optional()
}

fn checked_draft_attachments(
    db: &Connection,
    channel: i64,
    target: DraftTarget,
    expected: &[i64],
) -> Result<(Option<i64>, Vec<DraftAttachment>)> {
    let draft = find_draft(db, channel, target)?;
    let files = read_draft_attachments(db, draft)?;
    if !files
        .iter()
        .map(|file| file.id)
        .eq(expected.iter().copied())
    {
        return Err(rusqlite::Error::InvalidParameterName(
            "The draft attachments changed. Review them before sending.".into(),
        ));
    }
    Ok((draft, files))
}

fn insert_reminder(
    db: &Connection,
    member: i64,
    title: &str,
    due: i64,
    repeat: Option<Repeat>,
    anchor: Option<ReminderAnchor>,
) -> Result<i64> {
    let (cadence, rule, zone) = reminder_cadence_fields(repeat);
    db.query_row(
        "INSERT INTO reminders(member_id, title, due_at, channel_id, message_id, cadence_seconds, calendar_rule, calendar_zone)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 WHERE ?4 IS NULL OR EXISTS (
             SELECT 1 FROM messages m
             WHERE m.channel_id = ?4 AND m.id = ?5 AND m.deleted_at IS NULL
                 AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = m.channel_id AND member_id = ?1)
         ) RETURNING id",
        params![member, title, due, anchor.map(|a| a.channel), anchor.map(|a| a.message), cadence, rule, zone],
        |row| row.get(0),
    )
}

fn validate_reminder_schedule<'a>(
    title: &'a str,
    due: i64,
    repeat: Option<&Repeat>,
) -> Result<&'a str> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 120 || title.contains(char::is_control) {
        return Err(rusqlite::Error::InvalidParameterName(
            "reminder title must contain 1 to 120 characters".into(),
        ));
    }
    if DateTime::from_timestamp(due, 0).is_none() {
        return Err(rusqlite::Error::InvalidParameterName(
            "reminder date".into(),
        ));
    }
    if let Some(repeat) = repeat
        && repeat.next_after(due).is_none()
    {
        return Err(rusqlite::Error::InvalidParameterName(
            "reminder recurrence".into(),
        ));
    }
    Ok(title)
}

fn reminder_cadence_fields(
    repeat: Option<Repeat>,
) -> (Option<i64>, Option<String>, Option<&'static str>) {
    match repeat {
        Some(Repeat::Interval(seconds)) => (Some(seconds), None, None),
        Some(Repeat::Calendar(rule)) => (None, Some(rule.request()), Some(rule.zone())),
        None => (None, None, None),
    }
}

fn read_reminder(row: &rusqlite::Row<'_>) -> Result<Reminder> {
    let anchor = match row.get(5)? {
        Some(channel) => Some(ReminderAnchor {
            channel,
            message: row.get(6)?,
        }),
        None => None,
    };
    let repeat = if let Some(seconds) = row.get(7)? {
        Some(Repeat::Interval(seconds))
    } else if row.get_ref(9)?.data_type() == rusqlite::types::Type::Text {
        Some(Repeat::Calendar(read_calendar_repeat(row, 9)?))
    } else {
        None
    };
    Ok(Reminder {
        id: row.get(0)?,
        title: row.get(1)?,
        due_at: row.get(2)?,
        status: row.get(3)?,
        revision: row.get(4)?,
        anchor,
        repeat,
        pending_at: row.get(8)?,
        pending_revision: row.get(11)?,
        trigger_details: row.get(12)?,
    })
}

fn read_calendar_repeat(row: &rusqlite::Row<'_>, column: usize) -> Result<CalendarRepeat> {
    CalendarRepeat::parse(
        &row.get::<_, String>(column)?,
        &row.get::<_, String>(column + 1)?,
    )
    .map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, error.into())
    })
}

fn search_phrase(query: &str) -> Option<String> {
    let query = query.trim();
    // Quote the input so FTS operators stay literal.
    (!query.is_empty()).then(|| format!("\"{}\"", query.replace('"', "\"\"")))
}

fn read_task_comment(row: &rusqlite::Row<'_>) -> Result<TaskComment> {
    Ok(TaskComment {
        id: row.get(0)?,
        author: row.get(1)?,
        body: row.get(2)?,
        time: row.get(3)?,
        author_id: row.get(4)?,
        edited: row.get(5)?,
        attachments: Vec::new(),
    })
}

fn read_agent_profile(row: &rusqlite::Row<'_>) -> Result<AgentIdentity> {
    Ok(AgentIdentity {
        member: Member {
            id: row.get(0)?,
            display_name: row.get(1)?,
        },
        handle: row.get(2)?,
        description: row.get(3)?,
    })
}

fn validate_agent_profile(
    name: Option<&str>,
    description: Option<&str>,
) -> std::result::Result<(), AgentProfileError> {
    if let Some(name) = name.map(str::trim)
        && (name.is_empty() || name.chars().count() > 64 || name.contains(char::is_control))
    {
        return Err(AgentProfileError::InvalidName);
    }
    if let Some(description) = description.map(str::trim)
        && (description.chars().count() > 2_000 || description.contains('\0'))
    {
        return Err(AgentProfileError::InvalidDescription);
    }
    Ok(())
}

fn enqueue_mentions(
    db: &Connection,
    channel: i64,
    message: i64,
    handles: HashSet<String>,
) -> Result<()> {
    if !handles.is_empty() {
        let mut follow = db.prepare_cached(
            "INSERT INTO thread_follows(member_id, channel_id, root_id, reason)
             SELECT member.id, ?1, m.parent_id, 'mentioned' FROM members member JOIN messages m ON m.id = ?2
             WHERE member.handle = ?3 AND m.parent_id IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM direct_conversations WHERE channel_id = ?1)
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = member.id)
             ON CONFLICT(member_id, root_id) DO NOTHING",
        )?;
        let mut insert = db.prepare_cached(
            "INSERT INTO agent_wakes(member_id, channel_id, kind, message_id)
             SELECT member.id, ?1, 'mention', ?2 FROM members member
             JOIN agent_runtime_configs config ON config.member_id = member.id
             WHERE member.handle = ?3 AND config.wake_on_mention
                 AND NOT EXISTS (SELECT 1 FROM direct_conversations WHERE channel_id = ?1)
                 AND EXISTS (SELECT 1 FROM channel_writers WHERE channel_id = ?1 AND member_id = member.id)
             ON CONFLICT(member_id, message_id) WHERE message_id IS NOT NULL DO UPDATE SET kind = excluded.kind",
        )?;
        for handle in handles {
            follow.execute(params![channel, message, handle])?;
            insert.execute(params![channel, message, handle])?;
        }
    }
    Ok(())
}

fn task_parts(body: &str) -> (&str, &str) {
    let body = body.trim();
    let (title, description) = body.split_once('\n').unwrap_or((body, ""));
    (title.trim(), description.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn restore_legacy_reaction_schema(db: &Workspace) {
        drop_channel_membership_schema(db);
        db.0.execute_batch("DROP TRIGGER reaction_message_delete; DROP TABLE message_reactions;")
            .unwrap();
        db.0.execute_batch(message_reactions::LEGACY_REACTIONS_SCHEMA)
            .unwrap();
    }

    fn drop_channel_membership_schema(db: &Workspace) {
        db.0.execute_batch(artifact_review_drafts::REMOVE_REVIEW_DRAFT_SCHEMA)
            .unwrap();
        db.0.execute_batch(
            "DROP VIEW channel_writers; DROP VIEW channel_readers; DROP TABLE deleted_channels; DROP TABLE channel_members; DROP TABLE private_channels; DROP TABLE message_forward_snapshots;",
        )
        .unwrap();
    }

    #[test]
    fn legacy_forwards_keep_their_combined_body_after_the_snapshot_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let source = db.post_message(channel, None, "First version").unwrap();
        let legacy = db
            .forward_message(channel, source, channel, "My note")
            .unwrap();
        db.0.execute_batch(artifact_discussions::REMOVE_COMMENT_MUTATIONS)
            .unwrap();
        db.0.execute_batch(artifact_review_drafts::REMOVE_REVIEW_DRAFT_SCHEMA)
            .unwrap();
        db.0.execute_batch("DROP TABLE message_forward_snapshots; PRAGMA user_version = 62;")
            .unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let message = db
            .resolve_message(LOCAL_MEMBER_ID, legacy)
            .unwrap()
            .unwrap()
            .2;
        assert_eq!(message.body, "My note\n\nFirst version");
        assert!(message.forwarded_snapshot.is_none());
        let new = db
            .forward_message(channel, source, channel, "Another note")
            .unwrap();
        db.edit_message(channel, source, "First version", "Second version")
            .unwrap();
        let message = db.resolve_message(LOCAL_MEMBER_ID, new).unwrap().unwrap().2;
        assert_eq!(message.forwarded_snapshot.as_deref(), Some("First version"));
    }

    #[test]
    fn legacy_reactions_upgrade_as_owner_reactions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let id = db.post_message(channel, None, "Older post").unwrap();
        restore_legacy_reaction_schema(&db);
        db.0.execute("INSERT INTO message_reactions VALUES (?1, 'heart')", [id])
            .unwrap();
        db.0.execute_batch(artifact_discussions::REMOVE_COMMENT_MUTATIONS)
            .unwrap();
        db.0.pragma_update(None, "user_version", 58).unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let message = db.message_at(channel, None, id).unwrap().unwrap();
        assert_eq!(message.reactions[0].display().0, "❤️");
        assert_eq!(message.reactions[0].members.len(), 1);
        assert_eq!(message.reactions[0].members[0].id, LOCAL_MEMBER_ID);
        db.delete_message(channel, id).unwrap();
        assert_eq!(
            db.0.query_row("SELECT count(*) FROM message_reactions", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    fn drop_task_comment_search_schema(db: &Workspace) {
        db.0.execute_batch(
            "DROP TRIGGER preserve_deleted_task_id;
            DROP TABLE task_id_floor;
            DROP TRIGGER record_task_creation;
            DROP TRIGGER record_task_revision;
            DROP TABLE task_revisions;
            ALTER TABLE tasks DROP COLUMN assignment_reason;
            ALTER TABLE tasks DROP COLUMN revision;
            DROP TABLE task_read_positions;
            ALTER TABLE read_positions DROP COLUMN unread_anchor;
            DROP TABLE activity_mutes;
            DROP TABLE draft_attachments;
            DROP INDEX draft_task;
            DROP INDEX draft_conversation;
            ALTER TABLE drafts DROP COLUMN task_id;
            CREATE UNIQUE INDEX draft_conversation ON drafts(channel_id, ifnull(parent_id, 0));
            ALTER TABLE members DROP COLUMN send_with_modifier;
            DROP TRIGGER agent_wake_reminder;
            DROP TRIGGER agent_wake_reminder_on_new_runtime;
            DROP TRIGGER agent_wake_reminder_on_enable;
            ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_artifact;
            ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_reminder;
            DROP TRIGGER task_comment_search_insert;
            DROP TRIGGER task_comment_search_delete;
            DROP TRIGGER task_comment_search_update;
            DROP TABLE task_comment_search;",
        )
        .unwrap();
    }

    fn drop_task_follow_schema(db: &Workspace) {
        drop_task_comment_search_schema(db);
        db.0.execute_batch(
            "DROP TRIGGER agent_wake_task_comment;
            DROP TRIGGER agent_wake_task_unfollow;
            ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_task_comment;
            DROP TRIGGER follow_task_on_create;
            DROP TRIGGER follow_task_on_assign;
            DROP TRIGGER follow_task_on_comment;
            DROP TABLE task_follows;",
        )
        .unwrap();
    }

    #[test]
    fn reminder_history_begins_at_the_upgrade_and_records_successful_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let id = db
            .schedule_reminder(agent, "Review", 100, Some(Repeat::Interval(60)), None)
            .unwrap();
        assert_eq!(db.reminder_history(agent, id).unwrap()[0].kind, "scheduled");
        restore_legacy_reaction_schema(&db);
        db.0.execute_batch(
            "DROP TRIGGER record_reminder_scheduled;
             DROP TRIGGER record_reminder_changed;
             DROP TABLE reminder_events;
             ALTER TABLE reminders DROP COLUMN latest_event;
             ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_artifact;
             DROP TRIGGER record_message_artifact_links; DROP TRIGGER refresh_message_artifact_links; DROP TRIGGER record_artifact_blob_links; DROP TABLE message_artifact_links; DROP TABLE artifact_blob_links; DROP TABLE artifact_attachment_sources; DROP TABLE channel_artifact_announcements; DROP TABLE artifact_settled_holds; DROP TABLE artifact_notices; DROP TABLE artifact_follows; DROP TABLE artifact_comment_lines; DROP TABLE artifact_comment_images; DROP TABLE artifact_feedback_reads; DROP TABLE artifact_comments; DROP TABLE artifact_reviews; DROP TABLE artifact_files; DROP TABLE artifact_blobs; DROP TABLE artifact_version_reads; DROP TABLE artifact_versions; DROP TABLE artifacts; DROP TABLE artifact_workspace;
             PRAGMA user_version = 47;",
        )
        .unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let first = db.reminder_history(agent, id).unwrap();
        assert_eq!(
            (first[0].kind.as_str(), first[0].next_at),
            ("snapshot", Some(100))
        );
        assert!(matches!(
            db.reminder_history(LOCAL_MEMBER_ID, id),
            Err(rusqlite::Error::QueryReturnedNoRows)
        ));
        assert!(db.fire_due_reminders(agent, 100).unwrap());
        let fired = db.reminder(agent, id).unwrap();
        assert!(
            db.update_reminder(
                agent,
                id,
                fired.revision,
                "Review release",
                170,
                fired.repeat
            )
            .unwrap()
        );
        assert!(
            !db.update_reminder(agent, id, fired.revision, "Stale title", 180, None)
                .unwrap()
        );
        assert!(
            db.change_reminder(
                agent,
                id,
                fired.pending_revision.unwrap(),
                ReminderChange::Acknowledge
            )
            .unwrap()
        );
        let revision = db.reminder(agent, id).unwrap().revision;
        assert!(
            db.change_reminder(agent, id, revision, ReminderChange::Snooze(170))
                .unwrap()
        );
        assert!(
            db.change_reminder(agent, id, revision + 1, ReminderChange::Cancel)
                .unwrap()
        );

        let events = db.reminder_history(agent, id).unwrap();
        let transitions = events
            .iter()
            .map(|event| (event.kind.as_str(), event.revision, event.next_at))
            .collect::<Vec<_>>();
        assert_eq!(
            transitions,
            [
                ("snapshot", 1, Some(100)),
                ("fired", 2, Some(160)),
                ("updated", 3, Some(170)),
                ("acknowledged", 4, Some(170)),
                ("snoozed", 5, Some(170)),
                ("canceled", 6, None),
            ]
        );
        assert_eq!(events[1].title, "Review");
        assert_eq!(events[2].title, "Review release");
        assert_eq!(events[5].status, "canceled");
    }

    #[test]
    fn trigger_alerts_merge_while_unread_or_inside_the_window() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let agent = db.register_agent("builder", "Builder").unwrap();
        db.save_agent_runtime(
            agent,
            &RuntimeConfig {
                program: "worker".into(),
                wake_on_reminder: true,
                ..Default::default()
            },
        )
        .unwrap();
        let input = || ReminderTrigger {
            key: "build.failed",
            title: "Build failed",
            details: Some("Build 42 failed after compilation."),
            level: TriggerLevel::Wake,
            merge_seconds: 60,
            anchor: None,
        };

        let recorded = db
            .trigger_reminder(
                agent,
                ReminderTrigger {
                    level: TriggerLevel::Log,
                    ..input()
                },
                90,
            )
            .unwrap();
        assert_eq!(recorded.outcome, "recorded");
        assert!(db.reminders(agent, false).unwrap().is_empty());
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());

        let first = db.trigger_reminder(agent, input(), 100).unwrap();
        assert_eq!(first.outcome, "woke");
        let id = first.reminder.unwrap();
        let wake = db.pending_agent_wakes(Some(agent)).unwrap().pop().unwrap();
        assert_eq!(wake.reminder, Some(id));
        let reminder = db.reminder(agent, id).unwrap();
        assert_eq!(reminder.trigger_details.as_deref(), input().details);

        assert!(
            db.change_reminder(
                agent,
                id,
                wake.reminder_revision.unwrap(),
                ReminderChange::Acknowledge
            )
            .unwrap()
        );
        let merged = db.trigger_reminder(agent, input(), 159).unwrap();
        assert_eq!(merged.outcome, "merged");
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());

        let second = db.trigger_reminder(agent, input(), 160).unwrap();
        assert_eq!(second.outcome, "woke");
        assert_ne!(second.reminder, Some(id));
        let merged = db.trigger_reminder(agent, input(), 300).unwrap();
        assert_eq!(
            (merged.outcome.as_str(), merged.reminder),
            ("merged", second.reminder)
        );
        drop(db);

        let db = Workspace::open(&path).unwrap();
        assert_eq!(db.pending_agent_wakes(Some(agent)).unwrap().len(), 1);
        let history = db
            .reminder_trigger_history(agent, "build.failed", 5, 300)
            .unwrap();
        assert_eq!(
            history
                .iter()
                .map(|entry| entry.outcome.as_str())
                .collect::<Vec<_>>(),
            ["merged", "woke", "merged", "woke", "recorded"]
        );
        assert!(
            db.reminder_trigger_history(LOCAL_MEMBER_ID, "build.failed", 5, 300)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.reminder_trigger_history(agent, "build.failed", 5, 301 + TRIGGER_HISTORY_SECONDS)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn concurrent_triggers_create_one_notice_for_the_same_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let first = Workspace::open(&path).unwrap();
        let second = Workspace::open(&path).unwrap();
        let ready = std::sync::Barrier::new(2);
        let trigger = |db: Workspace| {
            ready.wait();
            db.trigger_reminder(
                LOCAL_MEMBER_ID,
                ReminderTrigger {
                    key: "build.failed",
                    title: "Build failed",
                    details: None,
                    level: TriggerLevel::Wake,
                    merge_seconds: 60,
                    anchor: None,
                },
                100,
            )
            .unwrap()
        };
        let (a, b) = std::thread::scope(|scope| {
            let other = scope.spawn(|| trigger(second));
            (trigger(first), other.join().unwrap())
        });
        assert_eq!(a.reminder, b.reminder);
        let mut outcomes = [a.outcome.as_str(), b.outcome.as_str()];
        outcomes.sort();
        assert_eq!(outcomes, ["merged", "woke"]);
        let db = Workspace::open(&path).unwrap();
        assert_eq!(db.reminders(LOCAL_MEMBER_ID, false).unwrap().len(), 1);
    }

    #[test]
    fn message_edits_queue_only_new_reachable_mentions_after_a_successful_write() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db
            .create_channel_with_visibility(LOCAL_MEMBER_ID, "Private", "", true)
            .unwrap();
        let first = db.register_agent("first", "First").unwrap();
        let added = db.register_agent("added", "Added").unwrap();
        let excluded = db.register_agent("excluded", "Excluded").unwrap();
        let literal = db.register_agent("literal", "Literal").unwrap();
        let config = RuntimeConfig {
            wake_on_mention: true,
            ..Default::default()
        };
        for agent in [first, added, excluded, literal] {
            db.save_agent_runtime(agent, &config).unwrap();
        }
        for agent in [first, added, literal] {
            db.set_channel_member(LOCAL_MEMBER_ID, channel, agent, true)
                .unwrap();
        }
        let root = db.post_message(channel, None, "Scope").unwrap();
        let original = "@first please review";
        let reply = db.post_message(channel, Some(root), original).unwrap();
        let first_wake = db.pending_agent_wakes(Some(first)).unwrap().pop().unwrap();
        db.complete_agent_wake(&first_wake).unwrap();

        let updated = "@first and @added, please review. @added again. @excluded and `@literal`";
        assert!(
            !db.edit_message(channel, reply, "Old version", updated)
                .unwrap()
        );
        assert!(db.pending_agent_wakes(None).unwrap().is_empty());
        assert!(db.edit_message(channel, reply, original, updated).unwrap());

        let wakes = db.pending_agent_wakes(None).unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].member, added);
        assert_eq!(wakes[0].message, Some(reply));
        assert_eq!(wakes[0].kind, "mention");
        assert_eq!(db.followed_threads(added).unwrap()[0].root_id, root);
        assert!(db.followed_threads(excluded).unwrap().is_empty());
        assert_eq!(db.inbox_mentions(added, None).unwrap().len(), 1);
        assert_eq!(
            db.message_at(channel, Some(root), reply)
                .unwrap()
                .unwrap()
                .body,
            updated
        );
    }

    #[test]
    fn agent_reminder_wakes_follow_the_latest_pending_revision() {
        let db = Workspace::open(Path::new(":memory:")).unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let id = db
            .schedule_reminder(agent, "Review notes", 100, Some(Repeat::Interval(60)), None)
            .unwrap();
        let config = RuntimeConfig {
            program: "worker".into(),
            ..Default::default()
        };
        db.save_agent_runtime(agent, &config).unwrap();
        assert!(!db.fire_due_reminders(LOCAL_MEMBER_ID, 100).unwrap());
        assert!(db.fire_due_workspace_reminders(100).unwrap());
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());

        let config = RuntimeConfig {
            wake_on_reminder: true,
            ..config
        };
        db.save_agent_runtime(agent, &config).unwrap();
        let first = db.pending_agent_wakes(Some(agent)).unwrap().pop().unwrap();
        assert_eq!(first.kind, "reminder");
        assert_eq!(first.target, format!("reminder:{id}"));
        assert_eq!(first.reminder, Some(id));
        assert!(db.pause_failed_agent_wake(&first).unwrap());
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());
        db.set_agent_wake_paused(agent, false).unwrap();
        assert_eq!(db.pending_agent_wakes(Some(agent)).unwrap()[0].id, first.id);

        assert!(db.fire_due_workspace_reminders(161).unwrap());
        let second = db.pending_agent_wakes(Some(agent)).unwrap().pop().unwrap();
        assert_ne!(first.id, second.id);
        db.complete_agent_wake(&first).unwrap();
        assert_eq!(
            db.pending_agent_wakes(Some(agent)).unwrap()[0].id,
            second.id
        );
        assert!(
            !db.change_reminder(
                agent,
                id,
                first.reminder_revision.unwrap(),
                ReminderChange::Acknowledge,
            )
            .unwrap()
        );
        let scheduled_revision = db.reminder(agent, id).unwrap().revision;
        assert!(
            !db.update_reminder(
                LOCAL_MEMBER_ID,
                id,
                scheduled_revision,
                "Other reminder",
                250,
                None
            )
            .unwrap()
        );
        assert!(
            db.update_reminder(
                agent,
                id,
                scheduled_revision,
                "Review updated notes",
                250,
                Some(Repeat::Interval(90))
            )
            .unwrap()
        );
        assert!(
            !db.update_reminder(agent, id, scheduled_revision, "Stale edit", 280, None)
                .unwrap()
        );
        let edited = db.reminder(agent, id).unwrap();
        assert_eq!(edited.title, "Review updated notes");
        assert_eq!(edited.revision, scheduled_revision + 1);
        assert_eq!(edited.pending_revision, second.reminder_revision);
        assert_eq!(
            db.pending_agent_wakes(Some(agent)).unwrap()[0].id,
            second.id
        );
        assert!(
            !db.change_reminder(agent, id, edited.revision, ReminderChange::Acknowledge)
                .unwrap()
        );
        db.complete_agent_wake(&second).unwrap();
        db.save_agent_runtime(agent, &config).unwrap();
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());
        assert_eq!(db.reminder(agent, id).unwrap().pending_at, Some(160));
        assert!(
            db.change_reminder(
                agent,
                id,
                second.reminder_revision.unwrap(),
                ReminderChange::Acknowledge,
            )
            .unwrap()
        );
        assert_eq!(db.reminder(agent, id).unwrap().due_at, 250);
        assert!(!db.fire_due_workspace_reminders(249).unwrap());
        assert!(db.fire_due_workspace_reminders(250).unwrap());
        assert_eq!(db.reminder(agent, id).unwrap().due_at, 340);
        let third = db.pending_agent_wakes(Some(agent)).unwrap().pop().unwrap();
        assert!(
            db.change_reminder(
                agent,
                id,
                third.reminder_revision.unwrap(),
                ReminderChange::Cancel,
            )
            .unwrap()
        );
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());
    }

    #[test]
    fn recurring_reminders_catch_up_and_keep_the_schedule_after_acknowledgment() {
        let path = std::env::temp_dir().join(format!(
            "raft-recurring-reminder-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Workspace::open(&path).unwrap();
        let id = db
            .schedule_reminder(
                LOCAL_MEMBER_ID,
                "Review notes",
                100,
                Some(Repeat::Interval(60)),
                None,
            )
            .unwrap();
        assert!(!db.fire_due_reminders(LOCAL_MEMBER_ID, 99).unwrap());
        drop(db);

        let db = Workspace::open(&path).unwrap();
        assert!(db.fire_due_reminders(LOCAL_MEMBER_ID, 285).unwrap());
        let first = db.reminder(LOCAL_MEMBER_ID, id).unwrap();
        assert_eq!(first.status, "scheduled");
        assert_eq!(first.pending_at, Some(280));
        assert_eq!(first.due_at, 340);
        assert!(
            !db.change_reminder(
                LOCAL_MEMBER_ID,
                id,
                first.revision - 1,
                ReminderChange::Acknowledge
            )
            .unwrap()
        );
        assert!(
            db.change_reminder(
                LOCAL_MEMBER_ID,
                id,
                first.revision,
                ReminderChange::Acknowledge
            )
            .unwrap()
        );
        let acknowledged = db.reminder(LOCAL_MEMBER_ID, id).unwrap();
        assert_eq!(acknowledged.pending_at, None);
        assert_eq!(acknowledged.due_at, 340);
        assert!(db.fire_due_reminders(LOCAL_MEMBER_ID, 340).unwrap());
        let second = db.reminder(LOCAL_MEMBER_ID, id).unwrap();
        assert!(db.fire_due_reminders(LOCAL_MEMBER_ID, 401).unwrap());
        let third = db.reminder(LOCAL_MEMBER_ID, id).unwrap();
        assert_eq!(third.pending_at, Some(400));
        assert_eq!(third.due_at, 460);
        assert!(
            !db.change_reminder(
                LOCAL_MEMBER_ID,
                id,
                second.revision,
                ReminderChange::Acknowledge
            )
            .unwrap()
        );
        assert!(
            db.change_reminder(
                LOCAL_MEMBER_ID,
                id,
                third.revision,
                ReminderChange::Snooze(500)
            )
            .unwrap()
        );
        assert_eq!(db.reminder(LOCAL_MEMBER_ID, id).unwrap().pending_at, None);
        assert!(db.fire_due_reminders(LOCAL_MEMBER_ID, 500).unwrap());
        let snoozed = db.reminder(LOCAL_MEMBER_ID, id).unwrap();
        assert_eq!((snoozed.pending_at, snoozed.due_at), (Some(500), 560));
        assert!(
            db.change_reminder(
                LOCAL_MEMBER_ID,
                id,
                snoozed.revision,
                ReminderChange::Cancel
            )
            .unwrap()
        );
        assert!(!db.fire_due_reminders(LOCAL_MEMBER_ID, 1000).unwrap());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn message_search_respects_utc_dates_offsets_and_fractional_bounds() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let first = db
            .post_message(channel, None, "Calendar entry at midnight")
            .unwrap();
        let second = db
            .post_message(channel, None, "Calendar entry after midnight")
            .unwrap();
        let last = db
            .post_message(channel, None, "Calendar entry on the next day")
            .unwrap();
        for (id, stamp) in [
            (first, "2026-08-10 00:00:00"),
            (second, "2026-08-10 00:00:01"),
            (last, "2026-08-11 00:00:00"),
        ] {
            db.0.execute(
                "UPDATE messages SET created_at = ?2 WHERE id = ?1",
                params![id, stamp],
            )
            .unwrap();
        }
        let ids = |dates: &SearchDates| {
            db.search_messages_filtered(&MessageSearch {
                member: LOCAL_MEMBER_ID,
                query: "Calendar entry",
                channel: Some(channel),
                thread: None,
                sender: Some(LOCAL_MEMBER_ID),
                sort: SearchSort::Recent,
                limit: 100,
                dates,
                offset: 0,
                cursor: None,
            })
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&SearchDates::parse("2026-08-10", "2026-08-11").unwrap()),
            [second, first]
        );
        assert_eq!(
            ids(
                &SearchDates::parse("2026-08-10T02:00:00.250+02:00", "2026-08-10T00:00:01.250Z")
                    .unwrap()
            ),
            [second]
        );
        assert_eq!(
            ids(&SearchDates::parse("", "2026-08-10T00:00:01Z").unwrap()),
            [first]
        );
        assert!(SearchDates::parse("2026-02-30", "").is_err());
        assert!(SearchDates::parse("2026-08-11", "2026-08-10").is_err());
        assert!(SearchDates::parse("2026-08-10T12:00:00", "").is_err());
    }

    #[test]
    fn task_comment_search_indexes_existing_and_new_comments_in_their_task() {
        let path = std::env::temp_dir().join(format!(
            "raft-task-search-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Workspace::open(&path).unwrap();
        let first = db.channels().unwrap()[0].id;
        let other = db.create_channel("Other").unwrap();
        let task = db.create_task(first, "Older task").unwrap();
        let other_task = db.create_task(other, "Other task").unwrap();
        let original = db
            .post_task_comment(first, task, "The café migration is ready")
            .unwrap();
        db.post_task_comment(other, other_task, "café migration is also in this task")
            .unwrap();
        drop_task_comment_search_schema(&db);
        restore_legacy_reaction_schema(&db);
        db.0.execute_batch(
            "DROP TABLE reminder_events; DROP TABLE reminder_triggers; DROP TABLE reminders;",
        )
        .unwrap();
        db.0.execute_batch("DROP TRIGGER record_message_artifact_links; DROP TRIGGER refresh_message_artifact_links; DROP TRIGGER record_artifact_blob_links; DROP TABLE message_artifact_links; DROP TABLE artifact_blob_links; DROP TABLE artifact_attachment_sources; DROP TABLE channel_artifact_announcements; DROP TABLE artifact_settled_holds; DROP TABLE artifact_notices; DROP TABLE artifact_follows; DROP TABLE artifact_comment_lines; DROP TABLE artifact_comment_images; DROP TABLE artifact_feedback_reads; DROP TABLE artifact_comments; DROP TABLE artifact_reviews; DROP TABLE artifact_files; DROP TABLE artifact_blobs; DROP TABLE artifact_version_reads; DROP TABLE artifact_versions; DROP TABLE artifacts; DROP TABLE artifact_workspace;").unwrap();
        db.0.pragma_update(None, "user_version", 30).unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let results = db
            .search_task_comments(first, task, "  cafe migration  ")
            .unwrap();
        assert_eq!(
            results.iter().map(|comment| comment.id).collect::<Vec<_>>(),
            [original]
        );
        assert!(
            db.search_task_comments(other, task, "cafe migration")
                .unwrap()
                .is_empty()
        );
        let newest = db
            .post_task_comment(first, task, "The cafe migration finished")
            .unwrap();
        let results = db
            .search_task_comments(first, task, "cafe migration")
            .unwrap();
        assert_eq!(
            results.iter().map(|comment| comment.id).collect::<Vec<_>>(),
            [newest, original]
        );
        assert!(
            db.search_task_comments(first, task, "cafe OR migration")
                .unwrap()
                .is_empty()
        );
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn migration_preserves_pending_direct_wakes_and_pauses() {
        let path = std::env::temp_dir().join(format!(
            "raft-wake-upgrade-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Workspace::open(&path).unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let direct = db.open_direct_conversation(agent).unwrap();
        let old = db
            .post_message(direct, None, "Already acknowledged")
            .unwrap();
        db.save_agent_runtime(
            agent,
            &RuntimeConfig {
                wake_on_direct: true,
                ..RuntimeConfig::default()
            },
        )
        .unwrap();
        let pending = db
            .post_message(direct, None, "Waiting for delivery")
            .unwrap();
        db.set_agent_wake_paused(agent, true).unwrap();
        drop_task_follow_schema(&db);
        restore_legacy_reaction_schema(&db);
        db.0.execute_batch(
            "DROP TRIGGER agent_wake_thread_reply;
             DROP TRIGGER agent_wake_unfollow;
             DROP TRIGGER follow_thread_on_reply;
             DROP TRIGGER follow_thread_on_save;
             DROP TABLE thread_follows;
             DROP TRIGGER agent_wake_direct;
             DROP TRIGGER agent_wake_delete_message;
             DROP TRIGGER agent_wake_unassign;
             DROP TRIGGER remove_deleted_artifact_wake;
             DROP TABLE agent_wakes;
             ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_mention;
             ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_assignment;
             ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_thread_reply;
             ALTER TABLE agent_runtime_configs ADD COLUMN wake_cursor INTEGER NOT NULL DEFAULT 0;
             CREATE INDEX agent_wake_messages ON messages(channel_id, author_id, id) WHERE deleted_at IS NULL;
             ALTER TABLE members DROP COLUMN description;
             DROP TABLE reminder_events; DROP TABLE reminder_triggers; DROP TABLE reminders;
             DROP TRIGGER record_message_artifact_links; DROP TRIGGER refresh_message_artifact_links; DROP TRIGGER record_artifact_blob_links; DROP TABLE message_artifact_links; DROP TABLE artifact_blob_links; DROP TABLE artifact_attachment_sources; DROP TABLE channel_artifact_announcements; DROP TABLE artifact_settled_holds; DROP TABLE artifact_notices; DROP TABLE artifact_follows; DROP TABLE artifact_comment_lines; DROP TABLE artifact_comment_images; DROP TABLE artifact_feedback_reads; DROP TABLE artifact_comments; DROP TABLE artifact_reviews; DROP TABLE artifact_files; DROP TABLE artifact_blobs; DROP TABLE artifact_version_reads; DROP TABLE artifact_versions; DROP TABLE artifacts; DROP TABLE artifact_workspace;
             PRAGMA user_version = 24;",
        ).unwrap();
        db.0.execute("UPDATE agent_runtime_configs SET wake_cursor = ?1", [old])
            .unwrap();
        drop(db);

        let upgraded = Workspace::open(&path).unwrap();
        assert!(upgraded.pending_agent_wakes(None).unwrap().is_empty());
        upgraded.set_agent_wake_paused(agent, false).unwrap();
        let events = upgraded.pending_agent_wakes(None).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, Some(pending));
        assert_eq!(events[0].kind, "direct");
        upgraded.complete_agent_wake(&events[0]).unwrap();
        assert!(upgraded.pending_agent_wakes(None).unwrap().is_empty());
        let reviewer = upgraded
            .register_agent("second", "Second reviewer")
            .unwrap();
        upgraded
            .save_agent_runtime(
                reviewer,
                &RuntimeConfig {
                    wake_on_direct: true,
                    ..RuntimeConfig::default()
                },
            )
            .unwrap();
        let second_dm = upgraded.open_direct_conversation(reviewer).unwrap();
        upgraded
            .post_message(direct, None, "Retained through the next migration")
            .unwrap();
        let retained = upgraded
            .pending_agent_wakes(Some(agent))
            .unwrap()
            .pop()
            .unwrap();
        upgraded
            .post_message(second_dm, None, "Acknowledged before the next migration")
            .unwrap();
        let acknowledged = upgraded
            .pending_agent_wakes(Some(reviewer))
            .unwrap()
            .pop()
            .unwrap();
        upgraded.complete_agent_wake(&acknowledged).unwrap();
        drop_task_follow_schema(&upgraded);
        restore_legacy_reaction_schema(&upgraded);
        upgraded
            .0
            .execute_batch(
                "DROP TRIGGER agent_wake_thread_reply;
             DROP TRIGGER agent_wake_unfollow;
             DROP INDEX thread_follows_by_root;
             DROP INDEX agent_wake_per_recipient;
             ALTER TABLE agent_runtime_configs DROP COLUMN wake_on_thread_reply;
             DROP TABLE reminder_events; DROP TABLE reminder_triggers; DROP TABLE reminders;
             DROP TRIGGER record_message_artifact_links; DROP TRIGGER refresh_message_artifact_links; DROP TRIGGER record_artifact_blob_links; DROP TABLE message_artifact_links; DROP TABLE artifact_blob_links; DROP TABLE artifact_attachment_sources; DROP TABLE channel_artifact_announcements; DROP TABLE artifact_settled_holds; DROP TABLE artifact_notices; DROP TABLE artifact_follows; DROP TABLE artifact_comment_lines; DROP TABLE artifact_comment_images; DROP TABLE artifact_feedback_reads; DROP TABLE artifact_comments; DROP TABLE artifact_reviews; DROP TABLE artifact_files; DROP TABLE artifact_blobs; DROP TABLE artifact_version_reads; DROP TABLE artifact_versions; DROP TABLE artifacts; DROP TABLE artifact_workspace;
             PRAGMA user_version = 27;",
            )
            .unwrap();
        drop(upgraded);
        let upgraded = Workspace::open(&path).unwrap();
        let migrated = upgraded
            .pending_agent_wakes(Some(agent))
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(migrated.id, retained.id);
        assert_eq!(migrated.message, retained.message);
        upgraded
            .post_message(second_dm, None, "A new wake after migration")
            .unwrap();
        let new = upgraded
            .pending_agent_wakes(Some(reviewer))
            .unwrap()
            .pop()
            .unwrap();
        assert!(new.id > acknowledged.id);
        drop(upgraded);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replies_stay_in_their_channel_and_require_a_root_message() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("design").unwrap();
        db.send(general, None, "First message").unwrap();
        let root = db.messages(general, None).unwrap()[0].id;
        let file = PendingAttachment {
            name: "no-title.txt".into(),
            bytes: vec![1],
        };
        assert!(
            db.send_with_attachments(general, None, "", &[file], true)
                .is_err()
        );
        assert_eq!(db.messages(general, None).unwrap().len(), 1);
        assert!(db.channel_files(general).unwrap().is_empty());
        db.set_message_saved(root, true).unwrap();
        db.set_message_saved(root, true).unwrap();
        assert_eq!(db.saved_messages().unwrap().len(), 1);
        let follows = db.followed_threads(LOCAL_MEMBER_ID).unwrap();
        assert_eq!(follows.len(), 1);
        assert_eq!(follows[0].root_id, root);
        assert_eq!(follows[0].reason, "saved");
        assert!(db.send(design, Some(root), "Wrong channel").is_err());
        db.send(general, Some(root), "Reply").unwrap();
        let reply = db.messages(general, Some(root)).unwrap()[0].id;
        let first_task = db
            .create_task_from_message(general, root, "First task")
            .unwrap();
        let second_task = db
            .create_task_from_message(general, root, "Second task")
            .unwrap();
        assert_ne!(first_task, second_task);
        db.post_task_comment(general, first_task, "First discussion")
            .unwrap();
        assert!(db.task_comments(general, second_task).unwrap().is_empty());
        assert!(
            db.post_task_comment(design, first_task, "Wrong channel")
                .is_err()
        );
        assert!(
            db.update_task_details(
                general,
                first_task,
                ("First task", ""),
                ("Updated task", "Details")
            )
            .unwrap()
        );
        assert!(
            !db.update_task_details(general, first_task, ("First task", ""), ("Stale edit", ""))
                .unwrap()
        );
        assert_eq!(db.messages(general, None).unwrap().len(), 1);
        assert!(
            db.create_task_from_message(design, root, "Wrong channel")
                .is_err()
        );
        assert!(
            db.create_task_from_message(general, reply, "Reply task")
                .is_err()
        );
        db.set_reaction(design, reply, "thumbs_up", true).unwrap();
        assert!(
            db.messages(general, Some(root)).unwrap()[0]
                .reactions
                .is_empty()
        );
        db.set_reaction(general, reply, "thumbs_up", true).unwrap();
        db.set_channel_archived(general, true).unwrap();
        assert!(
            db.post_task_comment(general, first_task, "Archived comment")
                .is_err()
        );
        assert_eq!(
            db.task_comments(general, first_task).unwrap()[0].body,
            "First discussion"
        );
        assert!(
            db.set_task_assigned_to_me(general, first_task, true)
                .is_err()
        );
        assert!(
            !db.update_task_details(
                general,
                first_task,
                ("Updated task", "Details"),
                ("Archived edit", "")
            )
            .unwrap()
        );
        assert!(
            db.create_task_from_message(general, root, "Archived source")
                .is_err()
        );
        db.set_reaction(general, reply, "thumbs_up", false).unwrap();
        assert_eq!(
            db.messages(general, Some(root)).unwrap()[0].reactions[0].key,
            "thumbs_up"
        );
        db.set_channel_archived(general, false).unwrap();
        assert!(db.send(general, Some(reply), "Nested reply").is_err());
        assert!(
            db.send_with_attachments(general, Some(root), "Cannot be a task", &[], true)
                .is_err()
        );
        assert!(
            !db.edit_message(design, reply, "Reply", "Wrong channel")
                .unwrap()
        );
        assert!(
            db.edit_message(general, reply, "Reply", "Edited reply")
                .unwrap()
        );
        assert!(
            !db.edit_message(general, reply, "Reply", "Stale edit")
                .unwrap()
        );
        assert_eq!(db.messages(general, None).unwrap()[0].replies, 1);
        db.delete_message(design, reply).unwrap();
        assert_eq!(db.messages(general, Some(root)).unwrap().len(), 1);
        db.delete_message(general, reply).unwrap();
        assert!(db.messages(general, Some(root)).unwrap().is_empty());
        assert_eq!(db.messages(general, None).unwrap()[0].replies, 0);
        db.delete_message(general, root).unwrap();
        assert!(db.saved_messages().unwrap().is_empty());
        assert!(db.messages(general, None).unwrap().is_empty());
        assert!(
            db.search_messages(Some(general), "Message deleted")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_reopened_workspace_retains_its_channels_messages_and_tasks() {
        let path = std::env::temp_dir().join(format!(
            "raft-rune-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Workspace::open(&path).unwrap();
        let channel = db.create_channel("Design").unwrap();
        db.send(channel, None, "First draft").unwrap();
        db.create_task(channel, "Review").unwrap();
        let task = db.tasks(channel).unwrap()[0].id;
        db.set_task_status(channel, task, "done", None).unwrap();
        // Simulate a database written before search existed.
        drop_channel_membership_schema(&db);
        drop_task_follow_schema(&db);
        db.0.execute_batch(
            "DROP TRIGGER message_search_insert;
             DROP TRIGGER message_search_delete;
             DROP TRIGGER message_search_update;
             DROP TABLE message_search;
             DROP TABLE drafts;
             DROP TABLE task_status_history;
             DROP TRIGGER attachment_message_delete;
             DROP TABLE artifact_attachment_sources;
             DROP TABLE attachments;
             DROP TABLE task_comments;
             DROP TABLE pinned_channels;
             DROP TABLE direct_conversations;
             DROP TRIGGER agent_wake_thread_reply;
             DROP TRIGGER agent_wake_unfollow;
             DROP TRIGGER follow_thread_on_reply;
             DROP TRIGGER follow_thread_on_save;
             DROP TABLE thread_follows;
             DROP TRIGGER agent_wake_direct;
             DROP TRIGGER agent_wake_delete_message;
             DROP TRIGGER agent_wake_unassign;
             DROP TRIGGER remove_deleted_artifact_wake;
             DROP TABLE agent_wakes;
             DROP TABLE reminder_events; DROP TABLE reminder_triggers; DROP TABLE reminders;
             DROP TABLE agent_runtime_configs;
             DROP TABLE read_positions;
             DROP TRIGGER saved_message_delete;
             DROP TABLE saved_messages;
             DROP TRIGGER reaction_message_delete;
             DROP TABLE message_reactions;
             DROP TRIGGER imported_reaction_message_delete;
             DROP TABLE imported_message_reactions;
             DROP TABLE hosted_import_messages;
             DROP TABLE hosted_import_channels;
             DROP TABLE hosted_import_source;
             DROP TABLE desktop_notification_settings;
             DROP TABLE channel_notification_settings;
             ALTER TABLE tasks DROP COLUMN source_message_id;
             ALTER TABLE tasks DROP COLUMN description;
             ALTER TABLE tasks DROP COLUMN created_by;
             ALTER TABLE tasks DROP COLUMN assignee_id;
             ALTER TABLE channels DROP COLUMN description;
             ALTER TABLE channels DROP COLUMN archived_at;
             ALTER TABLE channels DROP COLUMN sidebar_section_id;
             DROP TABLE sidebar_sections;
             ALTER TABLE messages DROP COLUMN edited_at;
             ALTER TABLE messages DROP COLUMN forwarded_from_id;
             ALTER TABLE messages DROP COLUMN author_id;
             DROP TABLE remote_synced_messages; DROP TABLE remote_server_config; DROP TABLE api_tokens;
             DROP TABLE member_focus; DROP TABLE active_session; DROP TABLE peer_direct_conversations; DROP TABLE human_accounts;
             DROP TRIGGER record_message_artifact_links; DROP TRIGGER refresh_message_artifact_links; DROP TRIGGER record_artifact_blob_links; DROP TABLE message_artifact_links; DROP TABLE artifact_blob_links; DROP TABLE channel_artifact_announcements; DROP TABLE artifact_settled_holds; DROP TABLE artifact_notices; DROP TABLE artifact_follows; DROP TABLE artifact_comment_lines; DROP TABLE artifact_comment_images; DROP TABLE artifact_feedback_reads; DROP TABLE artifact_comments; DROP TABLE artifact_reviews; DROP TABLE artifact_files; DROP TABLE artifact_blobs; DROP TABLE artifact_version_reads; DROP TABLE artifact_versions; DROP TABLE artifacts; DROP TABLE artifact_workspace;
             DROP TABLE members;
             ALTER TABLE messages DROP COLUMN deleted_at;
             PRAGMA user_version = 0;",
        )
        .unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        assert!(!db.send_with_modifier().unwrap());
        let channels = db.channels().unwrap();
        let messages = db.messages(channel, None).unwrap();
        let tasks = db.tasks(channel).unwrap();
        let hits = db.search_messages(Some(channel), "FIRST draft").unwrap();
        let other_channel = db
            .channels()
            .unwrap()
            .into_iter()
            .find(|c| c.id != channel)
            .unwrap()
            .id;
        assert!(
            db.search_messages(Some(other_channel), "draft")
                .unwrap()
                .is_empty()
        );
        assert!(
            db.search_messages(Some(channel), "draft OR missing")
                .unwrap()
                .is_empty()
        );
        db.save_draft(channel, Some(messages[0].id), "Unfinished reply")
            .unwrap();
        db.set_message_saved(messages[0].id, true).unwrap();
        db.set_reaction(channel, messages[0].id, "fire", true)
            .unwrap();
        db.update_channel(other_channel, "Team", "Team discussion")
            .unwrap();
        db.create_sidebar_section("Projects").unwrap();
        let section = db.sidebar_sections().unwrap()[0].id;
        db.place_channel(other_channel, Some(section)).unwrap();
        db.set_channel_pinned(other_channel, true).unwrap();
        db.rename_local_member("Morgan").unwrap();
        db.set_send_with_modifier(true).unwrap();
        db.post_task_comment(channel, task, "Persisted discussion")
            .unwrap();
        drop(db);
        let restored = Workspace::open(&path).unwrap();
        assert!(restored.send_with_modifier().unwrap());
        assert_eq!(
            restored.task_comments(channel, task).unwrap()[0].body,
            "Persisted discussion"
        );
        let author = &restored.messages(channel, None).unwrap()[0].author;
        assert_eq!(author.id, restored.local_member().unwrap().id);
        assert_eq!(author.display_name, "Morgan");
        assert_eq!(restored.saved_messages().unwrap()[0].id, messages[0].id);
        assert_eq!(
            restored.messages(channel, None).unwrap()[0].reactions[0].key,
            "fire"
        );
        let restored_channels = restored.channels().unwrap();
        assert_eq!(restored_channels.len(), 2);
        assert!(restored_channels.iter().any(|c| c.id == other_channel
            && c.name == "Team"
            && c.description == "Team discussion"
            && c.pinned
            && c.sidebar_section == Some(section)));
        assert_eq!(restored.sidebar_sections().unwrap()[0].name, "Projects");
        assert!(
            restored
                .drafts()
                .unwrap()
                .iter()
                .any(|draft| draft.channel_id == channel
                    && draft.parent_id == Some(messages[0].id)
                    && draft.body == "Unfinished reply")
        );
        drop(restored);
        std::fs::remove_file(path).unwrap();

        assert_eq!(channels.len(), 2);
        assert_eq!(messages[0].body, "First draft");
        assert_eq!(hits[0].id, messages[0].id);
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[0].created_by, LOCAL_MEMBER_ID);
        assert_eq!(tasks[0].source_message_id, None);
    }

    #[test]
    fn draft_attachments_survive_restart_and_are_sent_atomically() {
        let path = std::env::temp_dir().join(format!(
            "raft-draft-attachments-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = db.post_message(channel, None, "Review thread").unwrap();
        db.save_draft(channel, Some(root), "Will send the file")
            .unwrap();
        let attachment = PendingAttachment {
            name: "review.txt".into(),
            bytes: b"notes".to_vec(),
        };
        let attached = db
            .add_draft_attachments(channel, Some(root), &[attachment])
            .unwrap();
        let file_id = attached[0].id;
        db.save_draft(channel, Some(root), "").unwrap();
        db.save_draft(channel, None, "Different draft").unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let drafts = db.drafts().unwrap();
        let reply = drafts
            .iter()
            .find(|draft| draft.parent_id == Some(root))
            .unwrap();
        assert!(reply.body.is_empty());
        assert_eq!(reply.files[0].id, file_id);
        assert_eq!(reply.files[0].name, "review.txt");
        assert_eq!(reply.files[0].byte_count, 5);
        assert!(
            db.remove_draft_attachment(channel, None, file_id)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.send_draft(channel, Some(root), "Body", &[], false)
                .is_err()
        );
        assert!(db.messages(channel, Some(root)).unwrap().is_empty());

        db.set_channel_archived(channel, true).unwrap();
        assert!(
            db.send_draft(channel, Some(root), "", &[file_id], false)
                .is_err()
        );
        db.set_channel_archived(channel, false).unwrap();
        db.send_draft(channel, Some(root), "", &[file_id], false)
            .unwrap();
        let posted = db.messages(channel, Some(root)).unwrap();
        assert_eq!(posted[0].body, "review.txt");
        assert_eq!(
            db.attachment_bytes(posted[0].attachments[0].id).unwrap(),
            b"notes"
        );
        let drafts = db.drafts().unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].body, "Different draft");

        let more = db
            .add_draft_attachments(
                channel,
                Some(root),
                &[PendingAttachment {
                    name: "remove.txt".into(),
                    bytes: vec![1],
                }],
            )
            .unwrap();
        assert_ne!(more[0].id, file_id);
        assert!(
            db.remove_draft_attachment(channel, Some(root), more[0].id)
                .unwrap()
                .is_empty()
        );
        assert_eq!(db.drafts().unwrap().len(), 1);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn quoted_drafts_keep_the_original_text_and_only_link_visible_matching_sources() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let source = db
            .post_message(channel, None, "**Source passage**")
            .unwrap();
        let another = db.post_message(channel, None, "Other thread").unwrap();
        let target = QuoteReference::Local(source);
        let resolve = |parent, excerpt| {
            db.resolve_quote(LOCAL_MEMBER_ID, channel, parent, target, excerpt)
                .unwrap()
        };
        assert_eq!(resolve(Some(source), "Source passage").unwrap().id, source);
        assert!(resolve(Some(another), "Source passage").is_none());
        assert!(resolve(None, "Forged words").is_none());
        db.0.execute(
            "INSERT INTO hosted_import_messages(remote_id, message_id) VALUES ('abcdef10-1234-4321-abcd-123456789abc', ?1)",
            [source],
        ).unwrap();
        let hosted = db
            .resolve_quote(
                LOCAL_MEMBER_ID,
                channel,
                None,
                QuoteReference::Hosted("ABCDEF10"),
                "Source passage",
            )
            .unwrap()
            .unwrap();
        assert_eq!(hosted.id, source);
        db.save_draft(channel, Some(source), "A response").unwrap();
        let reply = db
            .send_quoted_draft(
                channel,
                Some(source),
                "A response",
                &[],
                false,
                (source, "Source passage"),
            )
            .unwrap();
        assert!(db.drafts().unwrap().is_empty());
        assert_eq!(db.messages(channel, Some(source)).unwrap()[0].id, reply);
        db.delete_message(channel, source).unwrap();
        assert!(resolve(Some(source), "Source passage").is_none());
        assert_eq!(
            db.messages(channel, Some(source)).unwrap()[0].body,
            quote_reply::serialize("Source passage", source, "A response")
        );
    }

    #[test]
    fn archived_agent_history_survives_and_runtime_stays_inactive() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let general = db.channels().unwrap()[0].id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let config = RuntimeConfig {
            program: "worker".into(),
            wake_on_direct: true,
            wake_on_mention: true,
            ..RuntimeConfig::default()
        };
        db.save_agent_runtime(agent, &config).unwrap();
        let dm = db.open_direct_conversation(agent).unwrap();
        db.post_message_as(dm, None, "Review complete", agent)
            .unwrap();
        db.post_message(dm, None, "Thank you").unwrap();
        assert_eq!(db.pending_agent_wakes(Some(agent)).unwrap().len(), 1);
        db.archive_agent(agent).unwrap();
        drop(db);

        let db = Workspace::open(&path).unwrap();
        assert!(db.agent_is_archived(agent).unwrap());
        assert!(db.agent_identities().unwrap().is_empty());
        assert!(db.join_public_channel(general, agent).is_err());
        assert!(
            db.channel_members(LOCAL_MEMBER_ID, general)
                .unwrap()
                .iter()
                .all(|member| member.id != agent)
        );
        let entry = db.archived_agents().unwrap().pop().unwrap();
        assert_eq!(entry.identity.handle, "reviewer");
        assert_eq!(entry.conversation, Some(dm));
        assert!(
            db.channels()
                .unwrap()
                .iter()
                .any(|channel| channel.id == dm && channel.archived)
        );
        assert_eq!(db.messages(dm, None).unwrap()[0].body, "Review complete");
        assert!(db.post_message(dm, None, "Are you there?").is_err());
        assert!(
            db.post_message_as(general, None, "Archived actor", agent)
                .is_err()
        );
        assert!(
            db.update_agent_profile(agent, Some("Renamed"), None)
                .is_err()
        );
        assert!(db.save_agent_runtime(agent, &config).is_err());
        assert!(db.agent_runtime_config(agent).unwrap().is_none());
        db.post_message(general, None, "Thanks @reviewer").unwrap();
        assert!(db.pending_agent_wakes(Some(agent)).unwrap().is_empty());
        let queued: i64 =
            db.0.query_row(
                "SELECT count(*) FROM agent_wakes WHERE member_id = ?1",
                [agent],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(queued, 0);
    }

    #[test]
    fn task_comment_changes_preserve_search_attachments_and_read_positions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let other = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let task = db.create_task(channel, "Review").unwrap();
        let target = DraftTarget::Task(task);
        let files = db
            .add_draft_attachments_for(
                channel,
                target,
                &[PendingAttachment {
                    name: "notes.txt".into(),
                    bytes: b"Task notes".to_vec(),
                }],
            )
            .unwrap();
        let id = db
            .send_task_comment_draft(channel, task, "First draft", &[files[0].id])
            .unwrap();
        let original = db.task_comments(channel, task).unwrap().pop().unwrap();
        let file = original.attachments[0].id;
        assert!(!original.edited);
        assert!(
            other
                .edit_task_comment(channel, task, id, &original.body, "**Revised** draft")
                .unwrap()
        );
        assert!(
            !db.edit_task_comment(channel, task, id, &original.body, "Second edit")
                .unwrap()
        );
        assert!(
            !db.delete_task_comment(channel, task, id, &original.body)
                .unwrap()
        );
        assert!(
            db.search_task_comments(channel, task, "First")
                .unwrap()
                .is_empty()
        );
        let revised = db
            .search_task_comments(channel, task, "Revised")
            .unwrap()
            .pop()
            .unwrap();
        assert!(revised.edited);
        assert_eq!(revised.attachments[0].id, file);
        db.mark_task_comments_read(LOCAL_MEMBER_ID, task, id)
            .unwrap();
        db.set_channel_archived(channel, true).unwrap();
        assert!(
            !db.delete_task_comment(channel, task, id, &revised.body)
                .unwrap()
        );
        db.set_channel_archived(channel, false).unwrap();
        assert!(
            db.delete_task_comment(channel, task, id, &revised.body)
                .unwrap()
        );
        assert!(db.task_comments(channel, task).unwrap().is_empty());
        assert!(
            db.search_task_comments(channel, task, "Revised")
                .unwrap()
                .is_empty()
        );
        assert!(db.attachment_bytes(file).is_err());
        assert!(db.post_task_comment(channel, task, "Next comment").unwrap() > id);
    }

    #[test]
    fn task_comment_drafts_survive_reopening_and_only_the_sent_draft_is_cleared() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let task = db.create_task(channel, "Review").unwrap();
        let target = DraftTarget::Task(task);
        let text = "Review notes";
        db.save_draft(channel, None, text).unwrap();
        db.save_draft_for(channel, target, text).unwrap();
        let files = db
            .add_draft_attachments_for(
                channel,
                target,
                &[PendingAttachment {
                    name: "notes.txt".into(),
                    bytes: b"Task notes".to_vec(),
                }],
            )
            .unwrap();
        let ids = [files[0].id];
        drop(db);

        let db = Workspace::open(&path).unwrap();
        let drafts = db.drafts().unwrap();
        let task_draft = drafts
            .iter()
            .find(|draft| draft.task_id == Some(task))
            .unwrap();
        assert_eq!(task_draft.body, text);
        assert_eq!(task_draft.files[0].id, ids[0]);
        assert!(
            db.send_task_comment_draft(channel, task, text, &[])
                .is_err()
        );
        db.set_channel_archived(channel, true).unwrap();
        assert!(
            db.send_task_comment_draft(channel, task, text, &ids)
                .is_err()
        );
        assert!(db.task_comments(channel, task).unwrap().is_empty());
        assert_eq!(db.drafts().unwrap().len(), 2);

        db.set_channel_archived(channel, false).unwrap();
        let posted = db
            .send_task_comment_draft(channel, task, text, &ids)
            .unwrap();
        let comment = db.task_comments(channel, task).unwrap().pop().unwrap();
        assert_eq!(comment.id, posted);
        assert_eq!(comment.body, text);
        assert_eq!(
            db.attachment_bytes(comment.attachments[0].id).unwrap(),
            b"Task notes"
        );
        let drafts = db.drafts().unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].task_id, None);
        assert_eq!(drafts[0].body, text);
    }

    #[test]
    fn drafts_stay_in_their_conversation_and_only_the_sent_draft_is_cleared() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        db.send(channel, None, "Root").unwrap();
        let root = db.messages(channel, None).unwrap()[0].id;
        db.save_draft(channel, None, "New message").unwrap();
        db.0.execute("UPDATE drafts SET updated_at = NULL", [])
            .unwrap();
        db.save_draft(channel, Some(root), "  Reply  ").unwrap();
        assert_eq!(db.drafts().unwrap()[0].parent_id, Some(root));
        assert!(db.send(channel, Some(root), " ").is_err());
        assert_eq!(db.drafts().unwrap().len(), 2);
        db.send(channel, Some(root), "  Reply  ").unwrap();
        assert_eq!(db.messages(channel, Some(root)).unwrap()[0].body, "Reply");
        assert_eq!(db.drafts().unwrap()[0].body, "New message");
        db.save_draft(channel, None, "").unwrap();
        assert!(db.drafts().unwrap().is_empty());
    }
}
