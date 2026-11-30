use std::{borrow::Cow, collections::HashSet, ops::Range};

use pulldown_cmark::{Event, Parser, Tag};

use crate::{
    artifacts::ArtifactReference,
    mentions::{handle_at, prose_ranges, query_character, valid_start, word_character},
    workspace::{AgentIdentity, Channel},
};

pub const PREFIX: &str = "raft-local:";
pub const WORKSPACE_LINK_PREFIX: &str = "raft-local:workspace/";

pub fn workspace_message_link(workspace: &str, channel: i64, message: i64) -> String {
    format!("{WORKSPACE_LINK_PREFIX}{workspace}/message/{channel}/{message}")
}

pub fn workspace_task_link(workspace: &str, channel: i64, task: i64) -> String {
    format!("{WORKSPACE_LINK_PREFIX}{workspace}/task/{channel}/{task}")
}

pub fn workspace_artifact_link(workspace: &str, reference: ArtifactReference) -> String {
    let mut link = format!(
        "{WORKSPACE_LINK_PREFIX}{workspace}/artifact/{}",
        reference.id
    );
    if let Some(revision) = reference.revision {
        link.push('/');
        link.push_str(&revision.to_string());
    }
    link
}

#[derive(Clone, Copy)]
pub enum WorkspaceTarget {
    Message { channel: i64, id: i64 },
    Task { channel: i64, id: i64 },
    Artifact(ArtifactReference),
}

impl From<WorkspaceTarget> for Reference {
    fn from(target: WorkspaceTarget) -> Self {
        match target {
            WorkspaceTarget::Message { channel, id } => Self::Message(channel, id),
            WorkspaceTarget::Task { channel, id } => Self::Task(channel, id),
            WorkspaceTarget::Artifact(reference) => Self::Artifact(reference),
        }
    }
}

pub fn workspace_link_parts(link: &str) -> Option<(&str, WorkspaceTarget)> {
    let link = link.trim();
    let link = link
        .strip_prefix('<')
        .and_then(|text| text.strip_suffix('>'))
        .unwrap_or(link);
    let tail = link.strip_prefix(WORKSPACE_LINK_PREFIX)?;
    let (workspace, target) = tail.split_once('/')?;
    if workspace.len() != 32 || !workspace.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let (kind, target) = target.split_once('/')?;
    if kind == "artifact" {
        return Some((workspace, WorkspaceTarget::Artifact(artifact_path(target)?)));
    }
    let (channel, id) = target.split_once('/')?;
    let (channel, id) = (message_id(channel)?, message_id(id)?);
    let target = match kind {
        "message" => WorkspaceTarget::Message { channel, id },
        "task" => WorkspaceTarget::Task { channel, id },
        _ => return None,
    };
    Some((workspace, target))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    Agent,
    Channel,
    Task,
    Artifact,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ReferenceQuery {
    pub kind: QueryKind,
    pub range: Range<usize>,
    pub prefix: String,
}

pub fn query_at(body: &str, caret: usize) -> Option<ReferenceQuery> {
    let before = body.get(..caret)?;
    let start = before
        .trim_end_matches(query_character)
        .len()
        .checked_sub(1)?;
    let marker = body.as_bytes()[start];
    let mut replacement_start = start;
    let kind = match marker {
        b'@' => QueryKind::Agent,
        b'#' if !body[..start].ends_with(['#', ':', '/']) => {
            if let Some(artifact) = hash_prefix(body, start, 0, "artifact ") {
                replacement_start = artifact;
                QueryKind::Artifact
            } else if hash_prefix(body, start, 0, "task ").is_some() {
                QueryKind::Task
            } else {
                QueryKind::Channel
            }
        }
        _ => return None,
    };
    let mut prose = prose_ranges(body).find(|range| range.contains(&start) && caret <= range.end);
    if prose.is_none() && marker == b'#' && caret == start + 1 {
        // CommonMark parses a lone # on an otherwise empty line as a heading.
        let mut probe = body.to_owned();
        probe.insert(caret, 'x');
        prose = prose_ranges(&probe)
            .find(|range| range.contains(&start) && caret < range.end)
            .map(|range| range.start..range.end - 1);
    }
    let prose = prose?;
    if replacement_start < prose.start || !valid_start(body, start, prose.start) {
        return None;
    }
    let rest = &body[caret..prose.end];
    let end = prose.end - rest.trim_start_matches(query_character).len();
    Some(ReferenceQuery {
        kind,
        range: replacement_start..end,
        prefix: before[start + 1..].to_lowercase(),
    })
}

fn hash_prefix(body: &str, hash: usize, min: usize, prefix: &str) -> Option<usize> {
    let start = hash.checked_sub(prefix.len())?;
    (start >= min
        && body
            .get(start..hash)
            .is_some_and(|text| text.eq_ignore_ascii_case(prefix))
        && valid_start(body, start, min))
    .then_some(start)
}

pub enum Reference {
    Agent(i64),
    Channel(i64, Option<i64>),
    Task(i64, i64),
    Message(i64, i64),
    Artifact(ArtifactReference),
}

impl Reference {
    pub fn from_url(url: &str) -> Option<Self> {
        if let Some(artifact) = ArtifactReference::parse(url) {
            return Some(Self::Artifact(artifact));
        }
        let (kind, target) = url.strip_prefix(PREFIX)?.split_once('/')?;
        match kind {
            "agent" => Some(Self::Agent(positive_id(target)?)),
            "channel" => match target.split_once('/') {
                Some((channel, root)) => Some(Self::Channel(
                    positive_id(channel)?,
                    Some(positive_id(root)?),
                )),
                None => Some(Self::Channel(positive_id(target)?, None)),
            },
            "artifact" => Some(Self::Artifact(artifact_path(target)?)),
            "task" | "message" => {
                let (channel, id) = target.split_once('/')?;
                let (channel, id) = (positive_id(channel)?, positive_id(id)?);
                Some(if kind == "task" {
                    Self::Task(channel, id)
                } else {
                    Self::Message(channel, id)
                })
            }
            _ => None,
        }
    }
}

fn artifact_path(target: &str) -> Option<ArtifactReference> {
    let (id, revision) = match target.split_once('/') {
        Some((id, revision)) => (message_id(id)?, Some(message_id(revision)?)),
        None => (message_id(target)?, None),
    };
    Some(ArtifactReference { id, revision })
}

pub fn conversation_target<'a>(
    channels: &'a [Channel],
    target: &str,
) -> Option<(&'a Channel, Option<i64>)> {
    let name = target.strip_prefix('#').unwrap_or(target);
    let find = |name: &str| {
        channels.iter().find(|channel| {
            if let Some(handle) = name.strip_prefix("dm:@") {
                channel
                    .direct_handle
                    .as_deref()
                    .is_some_and(|peer| peer.eq_ignore_ascii_case(handle))
            } else {
                channel.direct_handle.is_none() && channel.name.eq_ignore_ascii_case(name)
            }
        })
    };
    if let Some(channel) = find(name) {
        return Some((channel, None));
    }
    let (name, root) = name.rsplit_once(':')?;
    Some((find(name)?, Some(positive_id(root)?)))
}

pub(crate) fn message_id(value: &str) -> Option<i64> {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then_some(value)
        .and_then(positive_id)
}

pub fn linkify<'a>(
    body: &'a str,
    source_channel: i64,
    agents: &[AgentIdentity],
    channels: &[Channel],
) -> Cow<'a, str> {
    let has_artifact = body.contains("artifact:");
    let has_workspace_link = body.contains(WORKSPACE_LINK_PREFIX);
    if !has_artifact && !has_workspace_link && !body.contains(['@', '#']) {
        return Cow::Borrowed(body);
    }
    let markers: &[_] = match (has_artifact, has_workspace_link) {
        (true, true) => &['@', '#', 'a', 'r'],
        (true, false) => &['@', '#', 'a'],
        (false, true) => &['@', '#', 'r'],
        (false, false) => &['@', '#'],
    };
    let mut linked = String::new();
    let mut cursor = 0;
    for prose in prose_ranges(body) {
        for (offset, marker) in body[prose.clone()].match_indices(markers) {
            let mut start = prose.start + offset;
            if start < cursor {
                continue;
            }
            let (end, url) = if marker == "r" {
                let tail = &body[start..prose.end];
                if !tail.starts_with(WORKSPACE_LINK_PREFIX)
                    || !valid_start(body, start, prose.start)
                    || body[..start].ends_with('/')
                {
                    continue;
                }
                let len = tail
                    .bytes()
                    .take_while(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'/' | b'-' | b'_')
                    })
                    .count();
                let url = &tail[..len];
                if workspace_link_parts(url).is_none() {
                    continue;
                }
                (start + len, url.to_owned())
            } else if marker == "a" {
                if !valid_start(body, start, prose.start) {
                    continue;
                }
                let Some((len, artifact)) = artifact_target(&body[start..prose.end]) else {
                    continue;
                };
                let url = match artifact.revision {
                    Some(revision) => format!("{PREFIX}artifact/{}/{revision}", artifact.id),
                    None => format!("{PREFIX}artifact/{}", artifact.id),
                };
                (start + len, url)
            } else if marker == "@"
                && let Some(dm_start) = start.checked_sub(3)
                && dm_start >= prose.start.max(cursor)
                && body.get(dm_start..start) == Some("dm:")
                && valid_start(body, dm_start, prose.start)
                && let Some((len, url)) = direct_target(&body[start + 1..prose.end], channels)
            {
                let end = start + 1 + len;
                start = dm_start;
                (end, url)
            } else if marker == "@" {
                let Some(handle) = handle_at(body, &prose, start) else {
                    continue;
                };
                let Some(agent) = agents
                    .iter()
                    .find(|agent| agent.handle.eq_ignore_ascii_case(handle))
                else {
                    continue;
                };
                (
                    start + 1 + handle.len(),
                    format!("{PREFIX}agent/{}", agent.member.id),
                )
            } else {
                if !valid_start(body, start, prose.start) || body[..start].ends_with(['#', '/']) {
                    continue;
                }
                let tail = &body[start + 1..prose.end];
                let relative_task = (source_channel > 0)
                    .then(|| hash_prefix(body, start, prose.start.max(cursor), "task "))
                    .flatten()
                    .and_then(|task_start| {
                        number_prefix(tail).map(|(len, id)| (task_start, len, id))
                    });
                if let Some((task_start, len, id)) = relative_task {
                    let end = start + 1 + len;
                    start = task_start;
                    (end, format!("{PREFIX}task/{source_channel}/{id}"))
                } else {
                    let Some((len, url)) = channel_target(tail, channels) else {
                        continue;
                    };
                    (start + 1 + len, url)
                }
            };
            linked.push_str(&body[cursor..start]);
            linked.push('[');
            for ch in body[start..end].chars() {
                if matches!(ch, '\\' | '[' | ']' | '*' | '_' | '~' | '`' | '<' | '>') {
                    linked.push('\\');
                }
                linked.push(ch);
            }
            linked.push_str("](");
            linked.push_str(&url);
            linked.push(')');
            cursor = end;
        }
    }
    if cursor == 0 {
        Cow::Borrowed(body)
    } else {
        linked.push_str(&body[cursor..]);
        Cow::Owned(linked)
    }
}

pub(crate) fn artifact_references(body: &str, identity: Option<&str>) -> HashSet<(i64, i64)> {
    if !body.contains("artifact:")
        && !body.contains("raft-local:artifact/")
        && !(identity.is_some() && body.contains(WORKSPACE_LINK_PREFIX))
    {
        return HashSet::new();
    }
    let linked = linkify(body, 0, &[], &[]);
    Parser::new(&linked)
        .filter_map(|event| {
            let Event::Start(Tag::Link { dest_url, .. }) = event else {
                return None;
            };
            let reference = match workspace_link_parts(&dest_url) {
                Some((workspace, WorkspaceTarget::Artifact(reference)))
                    if identity.is_some_and(|id| workspace.eq_ignore_ascii_case(id)) =>
                {
                    reference
                }
                _ => match Reference::from_url(&dest_url)? {
                    Reference::Artifact(reference) => reference,
                    _ => return None,
                },
            };
            Some((reference.id, reference.revision.unwrap_or_default()))
        })
        .collect()
}

fn artifact_target(text: &str) -> Option<(usize, ArtifactReference)> {
    let prefix = "artifact:";
    let tail = text.strip_prefix(prefix)?;
    let (id_len, _) = number_prefix(tail)?;
    let suffix = &tail[id_len..];
    let len = if let Some(revision) = suffix.strip_prefix(":v") {
        let (len, _) = number_prefix(revision)?;
        prefix.len() + id_len + 2 + len
    } else {
        prefix.len() + id_len
    };
    // Keep path and query suffixes from producing a link to a different target.
    if text[len..].starts_with(['/', '?', '#']) {
        return None;
    }
    Some((len, ArtifactReference::parse(&text[..len])?))
}

fn channel_target(tail: &str, channels: &[Channel]) -> Option<(usize, String)> {
    let channel = channels
        .iter()
        .filter(|channel| {
            channel.direct_handle.is_none()
                && tail.get(..channel.name.len()).is_some_and(|name| {
                    name.eq_ignore_ascii_case(&channel.name)
                        && !tail[name.len()..]
                            .chars()
                            .next()
                            .is_some_and(word_character)
                })
        })
        .max_by_key(|channel| channel.name.len())?;
    let name_len = channel.name.len();
    let suffix = &tail[name_len..];
    for (prefix, kind) in [(":#", "task"), (" msg=", "message"), (":", "channel")] {
        if let Some((len, id)) = suffix.strip_prefix(prefix).and_then(number_prefix) {
            return Some((
                name_len + prefix.len() + len,
                format!("{PREFIX}{kind}/{}/{id}", channel.id),
            ));
        }
    }
    Some((name_len, format!("{PREFIX}channel/{}", channel.id)))
}

fn direct_target(tail: &str, channels: &[Channel]) -> Option<(usize, String)> {
    let (channel, handle) = channels
        .iter()
        .filter_map(|channel| {
            let handle = channel.direct_handle.as_deref()?;
            tail.get(..handle.len())?
                .eq_ignore_ascii_case(handle)
                .then_some((channel, handle))
        })
        .max_by_key(|(_, handle)| handle.len())?;
    let message = tail[handle.len()..].strip_prefix(" msg=")?;
    let (len, id) = number_prefix(message)?;
    Some((
        handle.len() + " msg=".len() + len,
        format!("{PREFIX}message/{}/{id}", channel.id),
    ))
}

fn number_prefix(digits: &str) -> Option<(usize, i64)> {
    let len = digits.bytes().take_while(u8::is_ascii_digit).count();
    if digits[len..].chars().next().is_some_and(word_character) {
        return None;
    }
    Some((len, positive_id(&digits[..len])?))
}

fn positive_id(value: &str) -> Option<i64> {
    value.parse().ok().filter(|id| *id > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_links_keep_revision_and_exclude_code_and_urls() {
        let source = "See artifact:4 and artifact:4:v2. `artifact:3` https://example.org/artifact:5 artifact:8:vbad artifact:7/else";
        assert_eq!(
            linkify(source, 1, &[], &[]),
            "See [artifact:4](raft-local:artifact/4) and [artifact:4:v2](raft-local:artifact/4/2). `artifact:3` https://example.org/artifact:5 artifact:8:vbad artifact:7/else"
        );
        assert!(matches!(
            Reference::from_url("artifact:4:v2"),
            Some(Reference::Artifact(ArtifactReference {
                id: 4,
                revision: Some(2)
            }))
        ));
        for invalid in [
            "artifact:0",
            "artifact:1:v0",
            "artifact:1:v2/3",
            "artifact:1:v2:v3",
        ] {
            assert!(ArtifactReference::parse(invalid).is_none());
        }
        let query = query_at("Compare artifact #rep", 21).unwrap();
        assert!(query.kind == QueryKind::Artifact);
        assert_eq!(query.range, 8..21);
        assert_eq!(query.prefix, "rep");
    }
}
