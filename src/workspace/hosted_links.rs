use std::borrow::Cow;

use percent_encoding::percent_decode_str;
use rusqlite::{Connection, OptionalExtension, Result, params};

use super::{VISIBLE_HISTORY_MESSAGE, Workspace};
use crate::references::{self, Reference, WorkspaceTarget};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS hosted_import_source (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        slug TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS hosted_import_channels (
        remote_id TEXT PRIMARY KEY,
        channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS hosted_import_messages (
        remote_id TEXT PRIMARY KEY,
        message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
        placeholder INTEGER NOT NULL DEFAULT 0 CHECK(placeholder IN (0, 1))
    ) WITHOUT ROWID;";

struct HostedLink<'a> {
    slug: Cow<'a, str>,
    channel: Cow<'a, str>,
    message: Option<Cow<'a, str>>,
    root: Option<Cow<'a, str>>,
}

fn parse(url: &str) -> Option<HostedLink<'_>> {
    let path = match url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        Some(absolute) => {
            let (host, path) = absolute.split_once('/')?;
            if host.is_empty() || host.contains(['?', '#', '@', '\\']) {
                return None;
            }
            path
        }
        None => url.strip_prefix('/')?,
    };
    let path = path.split('#').next()?;
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let (slug, channel) = path.strip_prefix("s/")?.split_once("/channel/")?;
    let channel = channel.strip_suffix('/').unwrap_or(channel);
    if slug.is_empty() || channel.is_empty() || slug.contains('/') || channel.contains('/') {
        return None;
    }
    let slug = percent_decode_str(slug).decode_utf8().ok()?;
    let channel = percent_decode_str(channel).decode_utf8().ok()?;
    let mut message = None;
    let mut root = None;
    for argument in query.split('&') {
        let (key, value) = argument.split_once('=').unwrap_or((argument, ""));
        match key {
            "msg" if message.is_none() && !value.is_empty() => {
                message = Some(percent_decode_str(value).decode_utf8().ok()?);
            }
            "thread" if root.is_none() => {
                // Raft encodes the colon between the channel ID and opening message ID.
                let value = percent_decode_str(value).decode_utf8().ok()?;
                let (parent_channel, parent) = value.split_once(':')?;
                if parent_channel != channel || parent.is_empty() {
                    return None;
                }
                root = Some(Cow::Owned(parent.to_owned()));
            }
            "msg" | "thread" => return None,
            _ => {}
        }
    }
    Some(HostedLink {
        slug,
        channel,
        message,
        root,
    })
}

impl Workspace {
    pub fn resolve_pasted_reference(&self, member: i64, input: &str) -> Result<Option<Reference>> {
        let input = input.trim();
        let input = input
            .strip_prefix('<')
            .and_then(|text| text.strip_suffix('>'))
            .unwrap_or(input);
        if input.starts_with(references::WORKSPACE_LINK_PREFIX) {
            let Some((workspace, target)) = references::workspace_link_parts(input) else {
                return Ok(None);
            };
            if !workspace.eq_ignore_ascii_case(&self.artifact_workspace_id()?)
                || !target.is_available(&self.0, member)?
            {
                return Ok(None);
            }
            return Ok(Some(target.into()));
        }
        if let Some(reference) = Reference::from_url(input) {
            return Ok(Some(reference));
        }
        if !input.starts_with('#') && !input.starts_with("dm:@") {
            return self.resolve_hosted_link(member, input);
        }
        let channels = self.channels_as(member)?;
        if let Some((scope, id)) = input.rsplit_once(" msg=") {
            let (Some((channel, thread)), Some(id)) = (
                references::conversation_target(&channels, scope),
                references::message_id(id),
            ) else {
                return Ok(None);
            };
            let actual_parent = self.message_parent(channel.id, id).optional()?;
            return Ok(actual_parent
                .filter(|parent| thread.is_none_or(|root| *parent == Some(root)))
                .map(|_| Reference::Message(channel.id, id)));
        }
        if let Some((scope, id)) = input.rsplit_once(":#")
            && let (Some((channel, None)), Some(id)) = (
                references::conversation_target(&channels, scope),
                references::message_id(id),
            )
        {
            return Ok(Some(Reference::Task(channel.id, id)));
        }
        Ok(references::conversation_target(&channels, input)
            .map(|(channel, root)| Reference::Channel(channel.id, root)))
    }

    /// Resolve a hosted permalink only if this database imported the named destination.
    pub fn resolve_hosted_link(&self, member: i64, url: &str) -> Result<Option<Reference>> {
        let Some(link) = parse(url) else {
            return Ok(None);
        };
        let tx = self.0.unchecked_transaction()?;
        let channel: Option<i64> = tx.query_row(
            "SELECT remote.channel_id
             FROM hosted_import_channels remote CROSS JOIN hosted_import_source source
             WHERE source.slug = ?1 AND remote.remote_id = ?2
               AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = remote.channel_id AND member_id = ?3)",
            params![link.slug.as_ref(), link.channel.as_ref(), member], |row| row.get(0),
        ).optional()?;
        let Some(channel) = channel else {
            return Ok(None);
        };
        let target = if let Some(message) = &link.message {
            tx.query_row(
                "SELECT m.id FROM hosted_import_messages imported JOIN messages m ON m.id = imported.message_id
                 WHERE imported.remote_id = ?1 AND NOT imported.placeholder AND m.channel_id = ?2 AND m.deleted_at IS NULL
                   AND (?3 IS NULL OR EXISTS (SELECT 1 FROM hosted_import_messages root
                       WHERE root.remote_id = ?3 AND root.message_id = coalesce(m.parent_id, m.id)))",
                params![message.as_ref(), channel, link.root.as_deref()], |row| row.get(0),
            ).optional()?.map(|id| Reference::Message(channel, id))
        } else if let Some(root) = &link.root {
            tx.query_row(
                &format!("SELECT m.id FROM hosted_import_messages imported JOIN messages m ON m.id = imported.message_id
                   WHERE imported.remote_id = ?1 AND m.channel_id = ?2 AND m.parent_id IS NULL AND {VISIBLE_HISTORY_MESSAGE}"),
                params![root.as_ref(), channel], |row| row.get(0),
            ).optional()?.map(|id| Reference::Channel(channel, Some(id)))
        } else {
            Some(Reference::Channel(channel, None))
        };
        tx.commit()?;
        Ok(target)
    }
}

impl WorkspaceTarget {
    pub(crate) fn is_available(self, db: &Connection, member: i64) -> Result<bool> {
        let (source, condition, channel, id) = match self {
            Self::Message { channel, id } => {
                ("messages", "AND entry.deleted_at IS NULL", channel, id)
            }
            Self::Task { channel, id } => ("tasks", "", channel, id),
            Self::Artifact(reference) => {
                return db.query_row(
                    "SELECT EXISTS (
                        SELECT 1 FROM artifacts a WHERE a.id = ?1 AND a.deleted_at IS NULL
                        AND (a.workspace_wide OR EXISTS (
                            SELECT 1 FROM channel_readers WHERE channel_id = a.channel_id AND member_id = ?3
                        ))
                        AND (?2 IS NULL OR EXISTS (
                            SELECT 1 FROM artifact_versions WHERE artifact_id = a.id AND number = ?2
                        ))
                    )",
                    params![reference.id, reference.revision, member],
                    |row| row.get(0),
                );
            }
        };
        db.query_row(
            &format!("SELECT EXISTS (
                SELECT 1 FROM {source} entry WHERE entry.id = ?1 AND entry.channel_id = ?2 {condition}
                AND EXISTS (SELECT 1 FROM channel_readers WHERE channel_id = ?2 AND member_id = ?3)
            )"),
            params![id, channel, member],
            |row| row.get(0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::LOCAL_MEMBER_ID;

    #[test]
    fn copied_message_links_survive_renames_but_reject_workspace_collisions() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.sqlite3");
        let snapshot = directory.path().join("snapshot.sqlite3");
        let db = Workspace::open(&original).unwrap();
        let other = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let another_channel = other.channels().unwrap()[0].id;
        let id = db.post_message(channel, None, "Original").unwrap();
        assert_eq!(
            other
                .post_message(another_channel, None, "Collision")
                .unwrap(),
            id
        );
        assert_eq!(channel, another_channel);
        let workspace = db.artifact_workspace_id().unwrap();
        let link = references::workspace_message_link(&workspace, channel, id);
        let renamed = db.create_channel("Release").unwrap();
        let renamed_id = db.post_message(renamed, None, "Release notes").unwrap();
        let renamed_link = references::workspace_message_link(&workspace, renamed, renamed_id);
        db.update_channel(renamed, "Delivery", "").unwrap();
        assert!(
            matches!(db.resolve_pasted_reference(LOCAL_MEMBER_ID, &renamed_link).unwrap(),
            Some(Reference::Message(place, message)) if place == renamed && message == renamed_id)
        );
        assert!(
            other
                .resolve_pasted_reference(LOCAL_MEMBER_ID, &link)
                .unwrap()
                .is_none()
        );
        crate::workspace_directory::export_workspace(&original, &snapshot).unwrap();
        let exported = Workspace::open(&snapshot).unwrap();
        assert!(
            matches!(exported.resolve_pasted_reference(LOCAL_MEMBER_ID, &link).unwrap(),
            Some(Reference::Message(place, message)) if place == channel && message == id)
        );
        let linked = references::linkify(&format!("See {link}."), channel, &[], &[]).into_owned();
        assert_eq!(linked, format!("See [{link}]({link})."));
    }

    #[test]
    fn pasted_links_resolve_local_dm_threads_and_hosted_imports() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let root = db.post_message(channel, None, "Thread starter").unwrap();
        let reply = db.post_message(channel, Some(root), "A reply").unwrap();
        let other = db.post_message(channel, None, "Another thread").unwrap();
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let dm = db.open_direct_conversation(agent).unwrap();
        let direct = db.post_message(dm, None, "Direct message").unwrap();
        let read = |text: &str| db.resolve_pasted_reference(LOCAL_MEMBER_ID, text).unwrap();
        assert!(matches!(read(&format!(" #general:{root} msg={reply} ")),
            Some(Reference::Message(place, id)) if place == channel && id == reply));
        assert!(read(&format!("#general:{other} msg={reply}")).is_none());
        assert!(read(&format!("#general msg={reply} trailing words")).is_none());
        assert!(read(&format!("#general msg={direct}")).is_none());
        assert!(matches!(read(&format!("<dm:@REVIEWER msg={direct}>")),
            Some(Reference::Message(place, id)) if place == dm && id == direct));
        let linked = references::linkify(
            &format!("See dm:@reviewer msg={direct}. 👋@reviewer"),
            channel,
            &db.agent_identities().unwrap(),
            &db.channels().unwrap(),
        )
        .into_owned();
        assert!(linked.contains(&format!("](raft-local:message/{dm}/{direct})")));
        db.0.execute(
            "INSERT INTO hosted_import_source(id, slug) VALUES (1, 'example')",
            [],
        )
        .unwrap();
        db.0.execute(
            "INSERT INTO hosted_import_channels(remote_id, channel_id) VALUES ('public', ?1)",
            [channel],
        )
        .unwrap();
        db.0.execute(
            "INSERT INTO hosted_import_messages(remote_id, message_id) VALUES ('reply', ?1)",
            [reply],
        )
        .unwrap();
        assert!(
            matches!(read("https://raft.example/s/example/channel/public?msg=reply"),
            Some(Reference::Message(place, id)) if place == channel && id == reply)
        );
        assert!(read("https://external.example/contact").is_none());
        db.delete_message(dm, direct).unwrap();
        assert!(read(&format!("dm:@reviewer msg={direct}")).is_none());
    }
}
