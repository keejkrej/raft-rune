use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use chrono::DateTime;
use rusqlite::{Connection, MAIN_DB, blob::ZeroBlob, params};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use super::{LOCAL_MEMBER_ID, Workspace, message_reactions::canonical_reaction};
use crate::workspace_directory::{check_new_workspace_destination, path_identity};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const METADATA_LIMIT: u64 = 64 * 1024 * 1024;
const MESSAGE_LINE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    format_version: u32,
    kind: String,
    requester_user_id: String,
    server_id: String,
    volume: usize,
    earlier_volumes: Vec<Volume>,
    missing_files: HashSet<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Volume {
    index: usize,
    size_bytes: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct Channels {
    server: Server,
    conversations: Vec<Conversation>,
}

#[derive(Deserialize)]
struct Server {
    id: String,
    name: String,
    slug: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Conversation {
    id: String,
    #[serde(rename = "type")]
    kind: ConversationKind,
    name: String,
    parent_conversation_id: Option<String>,
    parent_message_id: Option<String>,
    archived: bool,
    path: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ConversationKind {
    Channel,
    Thread,
    Task,
}

#[derive(Deserialize, Copy, Clone, Hash, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ActorKind {
    User,
    Agent,
    External,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Actor {
    id: String,
    #[serde(rename = "type")]
    kind: ActorKind,
    display_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    id: String,
    conversation_id: String,
    created_at: String,
    author_type: ActorKind,
    author_id: String,
    retracted: bool,
    content: Option<String>,
    thread_conversation_id: Option<String>,
    attachments: Vec<Attachment>,
    #[serde(default)]
    reactions: Vec<Reaction>,
}

#[derive(Deserialize)]
struct Reaction {
    emoji: String,
    count: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attachment {
    filename: String,
    size_bytes: u64,
    file: Option<String>,
}

pub struct HostedImportReport {
    pub path: PathBuf,
    pub channels: usize,
    pub messages: usize,
    pub attachments: usize,
    pub missing_attachments: usize,
}

struct Archive {
    volumes: Vec<ZipArchive<File>>,
    entries: HashMap<String, usize>,
    messages: HashMap<String, Vec<(usize, String)>>,
}

impl Archive {
    fn open(paths: &[PathBuf]) -> Result<(Self, Manifest)> {
        let mut volumes = Vec::new();
        let mut last = None;
        for path in paths {
            let mut zip = ZipArchive::new(File::open(path)?)?;
            if zip.index_for_name("manifest.json").is_some() {
                if last.is_some() {
                    return Err("Select volumes from one Raft export.".into());
                }
                let manifest: Manifest = read_json(&mut zip, "manifest.json")?;
                last = Some((zip, manifest));
            } else {
                volumes.push(zip);
            }
        }
        let (last, manifest) = last.ok_or(
            "Select the Raft export ZIP containing manifest.json and any earlier volumes.",
        )?;
        if manifest.format_version != 1 || manifest.kind != "server" {
            return Err("Choose a version 1 Raft server export.".into());
        }
        if manifest.volume != paths.len() || manifest.earlier_volumes.len() != volumes.len() {
            return Err("Select every ZIP volume from this Raft export.".into());
        }
        let mut by_hash = HashMap::new();
        for zip in volumes {
            let mut file = zip.into_inner();
            let size = file.metadata()?.len();
            file.seek(SeekFrom::Start(0))?;
            let mut hash = Sha256::new();
            io::copy(&mut file, &mut hash)?;
            if by_hash
                .insert(format!("{:x}", hash.finalize()), (size, file))
                .is_some()
            {
                return Err("The same export volume was selected more than once.".into());
            }
        }
        let mut volumes = Vec::new();
        for (position, entry) in manifest.earlier_volumes.iter().enumerate() {
            let Some((size, file)) = by_hash.remove(&entry.sha256) else {
                return Err(
                    format!("Export volume {} is missing or has changed.", entry.index).into(),
                );
            };
            if size != entry.size_bytes || entry.index != position + 1 {
                return Err("The Raft export volume metadata does not match its files.".into());
            }
            volumes.push(ZipArchive::new(file)?);
        }
        volumes.push(last);
        let mut entries = HashMap::new();
        let mut messages: HashMap<String, Vec<_>> = HashMap::new();
        for (index, zip) in volumes.iter().enumerate() {
            for name in zip.file_names() {
                if entries.insert(name.to_owned(), index).is_some() {
                    return Err(format!("Duplicate Raft export entry {name}.").into());
                }
                if name.starts_with("conversations/")
                    && name.ends_with(".jsonl")
                    && let Some((folder, _)) = name.rsplit_once('/')
                {
                    messages
                        .entry(format!("{folder}/"))
                        .or_default()
                        .push((index, name.to_owned()));
                }
            }
        }
        // Continue a split month by volume order before advancing to the next month's file.
        for paths in messages.values_mut() {
            paths.sort_unstable();
        }
        Ok((
            Self {
                volumes,
                entries,
                messages,
            },
            manifest,
        ))
    }

    fn json<T: DeserializeOwned>(&mut self, name: &str) -> Result<T> {
        let volume = self
            .entries
            .get(name)
            .ok_or_else(|| format!("The export is missing {name}."))?;
        read_json(&mut self.volumes[*volume], name)
    }
}

fn read_json<T: DeserializeOwned>(archive: &mut ZipArchive<File>, name: &str) -> Result<T> {
    let file = archive.by_name(name)?;
    if file.size() > METADATA_LIMIT {
        return Err(format!("The export entry {name} exceeds the metadata size limit.").into());
    }
    Ok(serde_json::from_reader(BufReader::new(file))?)
}

pub fn import_hosted_workspace(
    paths: &[PathBuf],
    destination: &Path,
) -> Result<HostedImportReport> {
    let path = path_identity(destination)?;
    check_new_workspace_destination(&path)?;
    let (mut archive, manifest) = Archive::open(paths)?;
    let channels: Channels = archive.json("channels.json")?;
    if channels.server.id != manifest.server_id {
        return Err("The channel index belongs to a different Raft server.".into());
    }
    let actors: Vec<Actor> = archive.json("users.json")?;
    let directory = path
        .parent()
        .ok_or("Choose a filename for the imported workspace.")?;
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    let workspace = Workspace::open(temporary.path())?;
    let tx = workspace.0.unchecked_transaction()?;
    let mut report = HostedImportReport {
        path,
        channels: 0,
        messages: 0,
        attachments: 0,
        missing_attachments: 0,
    };
    import_history(&tx, &mut archive, &manifest, channels, actors, &mut report)?;
    tx.commit()?;
    workspace.0.close().map_err(|(_, error)| error)?;
    temporary.as_file().sync_all()?;
    check_new_workspace_destination(&report.path)?;
    temporary
        .persist_noclobber(&report.path)
        .map_err(|error| error.error)?;
    Ok(report)
}

fn import_history(
    db: &Connection,
    archive: &mut Archive,
    manifest: &Manifest,
    channels: Channels,
    actors: Vec<Actor>,
    report: &mut HostedImportReport,
) -> Result<()> {
    let name = display_name(&channels.server.name, "Imported workspace", 64);
    db.execute(
        "UPDATE workspace_profile SET name = ?1 WHERE id = 1",
        [name],
    )?;
    let actors = import_actors(db, manifest, actors)?;
    if let Some(slug) = &channels.server.slug {
        db.execute(
            "INSERT INTO hosted_import_source(id, slug) VALUES (1, ?1)",
            [slug],
        )?;
    }
    let mut seen_ids = HashSet::new();
    let mut seen_paths = HashSet::new();
    for conversation in &channels.conversations {
        if !conversation.path.starts_with("conversations/")
            || !conversation.path.ends_with('/')
            || conversation.path.matches('/').count() != 2
            || !seen_ids.insert(&conversation.id)
            || !seen_paths.insert(&conversation.path)
        {
            return Err("The Raft export contains an invalid or duplicate conversation.".into());
        }
    }

    let mut local_channels = HashMap::new();
    let mut names = HashSet::new();
    let mut openings = HashMap::new();
    let mut roots = HashMap::new();
    let mut attachments = Vec::new();
    for conversation in &channels.conversations {
        if conversation.kind != ConversationKind::Channel {
            continue;
        }
        let name = unique_channel_name(&conversation.name, &mut names);
        let channel = add_channel(db, &name, conversation.archived)?;
        db.execute(
            "INSERT INTO hosted_import_channels(remote_id, channel_id) VALUES (?1, ?2)",
            params![conversation.id, channel],
        )?;
        local_channels.insert(conversation.id.as_str(), channel);
        report.channels += 1;
        for_each_message(archive, conversation, |message| {
            let id = insert_message(db, channel, None, &message, &actors)?;
            if let Some(thread) = &message.thread_conversation_id {
                openings.insert(thread.clone(), (channel, id));
            }
            roots.insert((channel, message.id.clone()), id);
            attachments.extend(message.attachments.into_iter().map(|file| (id, file)));
            report.messages += 1;
            Ok(())
        })?;
    }
    for conversation in &channels.conversations {
        if conversation.kind == ConversationKind::Channel {
            continue;
        }
        let parent_key = conversation.parent_conversation_id.as_deref().unwrap_or("");
        let known_channel = local_channels
            .get(parent_key)
            .copied()
            .or_else(|| openings.get(&conversation.id).map(|(channel, _)| *channel));
        let channel = match known_channel {
            Some(id) => id,
            None => {
                let name = unique_channel_name("Imported conversations", &mut names);
                let id = add_channel(db, &name, conversation.archived)?;
                if !parent_key.is_empty() {
                    db.execute(
                        "INSERT INTO hosted_import_channels(remote_id, channel_id) VALUES (?1, ?2)",
                        params![parent_key, id],
                    )?;
                }
                local_channels.insert(parent_key, id);
                report.channels += 1;
                id
            }
        };
        let mut root = conversation
            .parent_message_id
            .as_ref()
            .and_then(|message| roots.get(&(channel, message.clone())).copied())
            .or_else(|| {
                openings
                    .get(&conversation.id)
                    .filter(|(id, _)| *id == channel)
                    .map(|(_, root)| *root)
            });
        for_each_message(archive, conversation, |message| {
            let parent = match root {
                Some(id) => id,
                None => {
                    let title = if conversation.kind == ConversationKind::Task {
                        "Imported task discussion"
                    } else {
                        "Thread opening outside the export"
                    };
                    let synthetic = db.query_row(
                        "INSERT INTO messages(channel_id, author_id, created_at, body) VALUES (?1, ?2, ?3, ?4) RETURNING id",
                        params![channel, LOCAL_MEMBER_ID, timestamp(&message.created_at)?, title],
                        |row| row.get(0),
                    )?;
                    if conversation.kind == ConversationKind::Thread
                        && let Some(remote_root) = &conversation.parent_message_id
                    {
                        db.execute(
                            "INSERT OR IGNORE INTO hosted_import_messages(remote_id, message_id, placeholder) VALUES (?1, ?2, 1)",
                            params![remote_root, synthetic],
                        )?;
                    }
                    root = Some(synthetic);
                    synthetic
                }
            };
            let id = insert_message(db, channel, Some(parent), &message, &actors)?;
            attachments.extend(message.attachments.into_iter().map(|file| (id, file)));
            report.messages += 1;
            Ok(())
        })?;
    }
    if !archive.messages.is_empty() {
        return Err(
            "The Raft export includes messages for a conversation missing from channels.json."
                .into(),
        );
    }
    for (id, file) in attachments {
        if import_attachment(db, archive, &manifest.missing_files, id, file)? {
            report.attachments += 1;
        } else {
            report.missing_attachments += 1;
        }
    }
    db.execute(
        "INSERT INTO read_positions(member_id, channel_id, parent_key, last_message_id)
         SELECT ?1, channel_id, coalesce(parent_id, 0), max(id) FROM messages GROUP BY channel_id, parent_id",
        [LOCAL_MEMBER_ID],
    )?;
    Ok(())
}

fn import_actors(
    db: &Connection,
    manifest: &Manifest,
    actors: Vec<Actor>,
) -> Result<HashMap<(ActorKind, String), i64>> {
    let mut local = HashMap::new();
    for actor in actors {
        let name = display_name(
            actor.display_name.as_deref().unwrap_or(""),
            match actor.kind {
                ActorKind::User => "Hosted member",
                ActorKind::Agent => "Hosted agent",
                ActorKind::External => "External sender",
            },
            128,
        );
        let id = if actor.kind == ActorKind::User && actor.id == manifest.requester_user_id {
            db.execute(
                "UPDATE members SET display_name = ?1 WHERE id = ?2",
                params![name, LOCAL_MEMBER_ID],
            )?;
            LOCAL_MEMBER_ID
        } else {
            let next: i64 =
                db.query_row("SELECT max(id) + 1 FROM members", [], |row| row.get(0))?;
            let (kind, handle) = if actor.kind == ActorKind::Agent {
                ("agent", Some(format!("imported-agent-{next}")))
            } else {
                ("human", None)
            };
            db.execute(
                "INSERT INTO members(id, display_name, kind, handle) VALUES (?1, ?2, ?3, ?4)",
                params![next, name, kind, handle],
            )?;
            next
        };
        if local.insert((actor.kind, actor.id), id).is_some() {
            return Err("The Raft export contains duplicate author records.".into());
        }
    }
    Ok(local)
}

fn display_name(name: &str, fallback: &str, max: usize) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn unique_channel_name(name: &str, names: &mut HashSet<String>) -> String {
    let name = display_name(name, "Imported channel", 64);
    let mut candidate = name.clone();
    for number in 2.. {
        if names.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        let suffix = format!("-{number}");
        let prefix: String = name.chars().take(64 - suffix.len()).collect();
        candidate = format!("{prefix}{suffix}");
    }
    unreachable!()
}

fn add_channel(db: &Connection, name: &str, archived: bool) -> rusqlite::Result<i64> {
    let channel = db.query_row(
        "INSERT INTO channels(name, archived_at) VALUES (?1, CASE WHEN ?2 THEN CURRENT_TIMESTAMP END)
         ON CONFLICT(name) DO UPDATE SET name = excluded.name, archived_at = excluded.archived_at RETURNING id",
        params![name, archived],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT OR IGNORE INTO channel_members(channel_id, member_id) VALUES (?1, ?2)",
        params![channel, LOCAL_MEMBER_ID],
    )?;
    Ok(channel)
}

fn for_each_message(
    archive: &mut Archive,
    conversation: &Conversation,
    mut consume: impl FnMut(Message) -> Result<()>,
) -> Result<()> {
    let paths = archive
        .messages
        .remove(&conversation.path)
        .unwrap_or_default();
    for (volume, path) in paths {
        let mut reader = BufReader::new(archive.volumes[volume].by_name(&path)?);
        let mut line = Vec::new();
        let mut number = 0;
        loop {
            line.clear();
            if (&mut reader)
                .take(MESSAGE_LINE_LIMIT + 1)
                .read_until(b'\n', &mut line)?
                == 0
            {
                break;
            }
            number += 1;
            if line.len() as u64 > MESSAGE_LINE_LIMIT {
                return Err(format!("Message line {number} in {path} is too large.").into());
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let mut row: Message = serde_json::from_slice(&line)
                .map_err(|error| format!("Invalid message at {path}:{number}: {error}"))?;
            if row.conversation_id != conversation.id {
                return Err(
                    format!("Message at {path}:{number} belongs to another conversation.").into(),
                );
            }
            if row.retracted {
                row.attachments.clear();
            }
            consume(row)?;
        }
    }
    Ok(())
}

fn timestamp(time: &str) -> Result<String> {
    Ok(DateTime::parse_from_rfc3339(time)
        .map_err(|_| format!("Invalid message timestamp {time}."))?
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string())
}

fn insert_message(
    db: &Connection,
    channel: i64,
    parent: Option<i64>,
    message: &Message,
    actors: &HashMap<(ActorKind, String), i64>,
) -> Result<i64> {
    let author = actors
        .get(&(message.author_type, message.author_id.clone()))
        .ok_or("An exported message's author is missing from users.json.")?;
    let created_at = timestamp(&message.created_at)?;
    let body = if message.retracted {
        "Message deleted".to_owned()
    } else if let Some(content) = message
        .content
        .as_deref()
        .filter(|content| !content.trim().is_empty())
    {
        content.to_owned()
    } else if message.attachments.is_empty() {
        "Empty message".to_owned()
    } else {
        message
            .attachments
            .iter()
            .map(|file| file.filename.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let id = db.query_row(
        "INSERT INTO messages(channel_id, parent_id, author_id, created_at, deleted_at, body)
         VALUES (?1, ?2, ?3, ?4, CASE WHEN ?5 THEN ?4 END, ?6) RETURNING id",
        params![channel, parent, author, created_at, message.retracted, body],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT INTO hosted_import_messages(remote_id, message_id) VALUES (?1, ?2)",
        params![message.id, id],
    )?;
    if !message.retracted {
        let mut insert = db.prepare_cached(
            "INSERT INTO imported_message_reactions(message_id, reaction, tally) VALUES (?1, ?2, ?3)
             ON CONFLICT(message_id, reaction) DO UPDATE SET tally = tally + excluded.tally",
        )?;
        for reaction in &message.reactions {
            if reaction.count > 0 {
                let key = canonical_reaction(&reaction.emoji)?;
                insert.execute(params![id, key, reaction.count])?;
            }
        }
    }
    Ok(id)
}

fn import_attachment(
    db: &Connection,
    archive: &mut Archive,
    missing: &HashSet<String>,
    message: i64,
    file: Attachment,
) -> Result<bool> {
    let Some(path) = file.file else {
        return Ok(false);
    };
    if missing.contains(&path) {
        return Ok(false);
    }
    let volume = archive
        .entries
        .get(&path)
        .filter(|_| path.starts_with("files/"))
        .ok_or_else(|| format!("The Raft export is missing attachment {path}."))?;
    let mut entry = archive.volumes[*volume].by_name(&path)?;
    if entry.size() != file.size_bytes {
        return Err(format!("Attachment {path} does not match its declared size.").into());
    }
    let bytes = i32::try_from(file.size_bytes)?;
    let name = file.filename.rsplit(['/', '\\']).next().unwrap_or("");
    let name = display_name(name, "attachment", 240);
    let id = db.query_row(
        "INSERT INTO attachments(message_id, name, bytes) VALUES (?1, ?2, ?3) RETURNING id",
        params![message, name, ZeroBlob(bytes)],
        |row| row.get(0),
    )?;
    let mut blob = db.blob_open(MAIN_DB, "attachments", "bytes", id, false)?;
    if io::copy(&mut entry, &mut blob)? != file.size_bytes {
        return Err(format!("Attachment {path} is incomplete.").into());
    }
    Ok(true)
}
