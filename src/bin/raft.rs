#![forbid(unsafe_code)]

#[path = "raft/artifact.rs"]
mod artifact;
#[path = "raft/channel.rs"]
mod channel;
#[path = "raft/extra.rs"]
mod extra;
#[path = "raft/message.rs"]
mod message;
#[path = "raft/server.rs"]
mod server;

use std::{
    collections::HashMap,
    error::Error,
    io::{self, IsTerminal, Read},
    path::Path,
    process::ExitCode,
};

use raft_rune::{
    agent_runtime::{WorkerLease, worker_command},
    open_workspace,
    reminders::{
        self, CalendarRepeat, Reminder, ReminderAnchor, ReminderChange, ReminderTrigger, Repeat,
        TRIGGER_DETAILS_MAX_BYTES, TriggerEntry, TriggerLevel,
    },
    save_attachment_to,
    workspace::{
        ATTACHMENT_LIMIT, Channel, MentionTarget, MessageSearch, PendingAttachment, SearchCursor,
        SearchDates, SearchSort, TASK_STATUSES, Task, TaskAssignment, TaskComment, Workspace,
    },
    workspace_path,
};

const USAGE: &str = "Usage:
  raft server info [--channels] [--agents] [--humans] [--full] [--offset N] [--query TEXT] [--joined] [--archived] [--as-agent HANDLE]
  raft server update [--name NAME] [--avatar-file FILE | --remove-avatar]
  raft server export --out FILE
  raft server import --out FILE ZIP [ZIP ...]
  raft server serve [--bind 127.0.0.1:4080] [--token SECRET]
  raft server token create [--name NAME] [--as-agent HANDLE]
  raft server token list | revoke ID
  raft server connect --url URL [--token TOKEN]
  raft server disconnect | sync [--url URL] [--token TOKEN]
  raft auth whoami [--as-agent HANDLE | --as-user HANDLE]
  raft user list | info [@HANDLE] | switch @HANDLE | archive @HANDLE
  raft user create --handle HANDLE --name NAME [--role member|admin] [--description TEXT]
  raft channel list [--as-agent HANDLE]
  raft channel info '#channel' [--as-agent HANDLE]
  raft channel create --name NAME [--description TEXT] [--private]
  raft channel update --target '#channel' [--name NAME] [--description TEXT] [--announcement ARTIFACT | --no-announcement] [--private | --public]
  raft channel members '#channel' [--as-agent HANDLE]
  raft channel add-member|remove-member --target '#channel' (--agent @HANDLE | --user @HANDLE)
  raft channel join|leave --target '#channel' [--as-agent HANDLE]
  raft channel set-role --target '#channel' (--agent @HANDLE | --user @HANDLE) --role admin|member [--as-agent HANDLE]
  raft channel archive|unarchive|delete '#channel'
  raft channel mute|unmute '#channel' [--as-agent HANDLE]
  raft message read --target TARGET [--limit N] [--before ID | --after ID | --around ID | --unread] [--as-agent HANDLE]
  raft message read --target TARGET --id ID [--as-agent HANDLE]
  raft message resolve ID_OR_LINK [--forwarded 1] [--as-agent HANDLE]
  raft message send --target '#channel[:message-id]' [--text TEXT] [--attachment-id ID]... [--as-agent HANDLE]
  raft message edit --message-id ID [--text TEXT] [--as-agent HANDLE]
  raft message delete --message-id ID [--as-agent HANDLE]
  raft message save|unsave --message-id ID [--as-agent HANDLE]
  raft message forward --message-id ID --target TARGET [--note TEXT] [--as-agent HANDLE]
  raft message check [--as-agent HANDLE]
  raft message react --message-id ID --emoji EMOJI [--remove] [--as-agent HANDLE]
  raft artifact push DIR [--target TARGET | --artifact ID --base REV] [--title TEXT]
                         [--entry PATH] [--description TEXT] [--note TEXT] [--label TEXT]
                         [--delete PATH]... [--include-hidden] [--announcement] [--as-agent HANDLE]
  raft artifact list [--query TEXT] [--target TARGET] [--limit N] [--as-agent HANDLE]
  raft artifact backlinks ARTIFACT [--rev N] [--limit N] [--as-agent HANDLE]
  raft artifact save ATTACHMENT_ID [--as-agent HANDLE]
  raft artifact read ARTIFACT [--rev N] [--as-agent HANDLE]
  raft artifact move ARTIFACT --to server [--rev N] [--as-agent HANDLE]
  raft artifact delete ARTIFACT [--rev N] [--as-agent HANDLE]
  raft artifact settle|unsettle ARTIFACT [--rev N] [--as-agent HANDLE]
  raft artifact follow|unfollow ARTIFACT [--as-agent HANDLE]
  raft artifact comment ARTIFACT [--path FILE [--lines N-M | --rows N-M | --pdf-text PAGE:N-M]] [--rev N] [--reply-to COMMENT] [--text TEXT] [--image FILE]... [--as-agent HANDLE]
  raft artifact comments ARTIFACT [--path FILE] [--rev N] [--review REVIEW | --comment COMMENT] [--as-agent HANDLE]
  raft artifact resolve ARTIFACT COMMENT [--note TEXT] [--as-agent HANDLE]
  raft artifact reopen ARTIFACT COMMENT [--as-agent HANDLE]
  raft artifact review ARTIFACT [--rev N] [--as-agent HANDLE]
  raft artifact download ARTIFACT PATH --output FILE [--rev N] [--as-agent HANDLE]
  raft artifact download ARTIFACT --image IMAGE --output FILE [--as-agent HANDLE]
  raft artifact pull ARTIFACT [--dir DIR] [--rev N] [--as-agent HANDLE]
  raft attachment upload --path FILE --target TARGET [--as-agent HANDLE]
  raft attachment view ID --output FILE [--as-agent HANDLE]
  raft message search [--target '#channel[:message-id]'] [--query TEXT] [--sender HANDLE]
                      [--after DATE] [--before DATE] [--sort relevance|recent] [--limit N]
                      [--offset N | --cursor CURSOR] [--as-agent HANDLE]
  raft inbox check [--view unread|mentions] [--as-agent HANDLE]
  raft inbox dismiss (--target TARGET | --before DATE) [--as-agent HANDLE]
  raft inbox mark-unread --target '#channel[:message-id]' [--id MESSAGE_ID] [--as-agent HANDLE]
  raft inbox read --target '#channel[:message-id]' [--limit N | --id ID] [--as-agent HANDLE]
  raft thread list [--as-agent HANDLE]
  raft thread follow|unfollow --target '#channel:message-id' [--as-agent HANDLE]
  raft task list [--target '#channel'] [--status STATUS] [--mine] [--following] [--as-agent HANDLE]
  raft task create --target '#channel' --title TEXT [--message-id ID] [--as-agent HANDLE]
  raft task convert --target '#channel' --message-id ID [--title TEXT] [--as-agent HANDLE]
  raft task update '#channel:#TASK_ID' --status STATUS [--reason TEXT] [--as-agent HANDLE]
  raft task show|history '#channel:#TASK_ID' [--as-agent HANDLE]
  raft task amend '#channel:#TASK_ID' [--title TEXT] [--description TEXT | --clear-description]
  raft task assign '#channel:#TASK_ID' @HANDLE [--reason TEXT] [--expected-revision N]
  raft task unassign '#channel:#TASK_ID' [--expected-revision N]
  raft task delete '#channel:#TASK_ID' [--expected-revision N] [--as-agent HANDLE]
  raft task claim|unclaim '#channel:#TASK_ID' [--as-agent HANDLE]
  raft task follow|unfollow '#channel:#TASK_ID' [--as-agent HANDLE]
  raft task read '#channel:#TASK_ID' [--id COMMENT_ID] [--as-agent HANDLE]
  raft task search '#channel:#TASK_ID' --query TEXT [--as-agent HANDLE]
  raft task reply '#channel:#TASK_ID' [--text TEXT] [--attachment-id ID]... [--as-agent HANDLE]
    Task references also accept workspace-specific links copied from the desktop.
  raft agent register --handle HANDLE --name NAME [--description TEXT]
  raft agent list
  raft agent runtimes [--installed] [--json]
  raft agent configure --handle HANDLE --runtime PRESET [--program PATH] [--model MODEL] [--cwd DIR] [--args TEXT] [--wake-on LIST]
  raft agent run --handle HANDLE [--cwd DIRECTORY] -- PROGRAM [ARGS...]
  raft context search --query TEXT [--limit N] [--as-agent HANDLE]
  raft context read --target TARGET [--limit N] [--as-agent HANDLE]
  raft knowledge list | get TOPIC | search [--query TEXT]
  raft focus show | set TARGET [--note TEXT] | clear [--as-agent HANDLE]
  raft mention list [--limit N] [--as-agent HANDLE]
  raft profile show [@HANDLE]
  raft profile update [--display-name NAME] [--description TEXT] [--as-agent HANDLE]
  raft reminder schedule --title TEXT [--delay-seconds N | --at TIMESTAMP] [--repeat RULE] [--tz ZONE]
    Repeat rules include every:30m, daily@09:00, and weekly:mon,fri@09:00.
                         [--channel '#channel' --message-id ID] [--as-agent HANDLE]
  raft reminder list [--all | --status STATUS] [--as-agent HANDLE]
  raft reminder show --id ID [--as-agent HANDLE]
  raft reminder update --id ID [--title TEXT] [--in DURATION | --fire-at TIMESTAMP]
                       [--cadence RULE | none] [--tz ZONE] [--revision N] [--as-agent HANDLE]
  raft reminder snooze --id ID --by DURATION [--as-agent HANDLE]
  raft reminder ack --id ID --revision N [--as-agent HANDLE]
  raft reminder cancel --id ID [--as-agent HANDLE]
  raft reminder trigger --key KEY --title TEXT [--details TEXT|-] [--level wake|log]
                        [--merge-window DURATION] [--channel TARGET --message-id ID] [--as-agent HANDLE]
  raft reminder log --id ID [--as-agent HANDLE]
  raft reminder log --key KEY [--limit N] [--as-agent HANDLE]

Use dm:@HANDLE to address a direct conversation.
Send reads standard input when --text is omitted. RAFT_WORKSPACE selects the SQLite file.";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [resource, action, rest @ ..]
            if resource == "agent" && action == "run" && rest != ["--help"] && rest != ["-h"] =>
        {
            run_agent_process(rest)
        }
        _ => run(args).map(|()| ExitCode::SUCCESS),
    };
    match result {
        Ok(status) => status,
        Err(error) => {
            eprintln!("raft: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let [resource, action, rest @ ..] = args.as_slice() else {
        if args.is_empty() || args == ["--help"] || args == ["-h"] {
            println!("{USAGE}");
            return Ok(());
        }
        return Err("Expected a command. Run raft --help.".into());
    };
    if rest == ["--help"] || rest == ["-h"] {
        println!("{USAGE}");
        return Ok(());
    }
    if resource == "auth" {
        return extra::run_auth(action, rest);
    }
    if resource == "user" {
        return extra::run_user(action, rest);
    }
    if resource == "knowledge" {
        return extra::run_knowledge(action, rest);
    }
    if resource == "focus" {
        return extra::run_focus(action, rest);
    }
    if resource == "context" {
        return extra::run_context(action, rest);
    }
    if resource == "mention" {
        return extra::run_mention(action, rest);
    }
    if resource == "task" && action == "convert" {
        return extra::run_task_convert(rest);
    }
    if resource == "task" {
        return run_task(action, rest);
    }
    if resource == "agent" && matches!(action.as_str(), "runtimes" | "configure") {
        return extra::run_agent_extra(action, rest);
    }
    if resource == "agent" {
        return run_agent(action, rest);
    }
    if resource == "message"
        && matches!(
            action.as_str(),
            "edit" | "delete" | "save" | "unsave" | "forward" | "check"
        )
    {
        return extra::run_message_extra(action, rest);
    }
    if resource == "profile" {
        return run_profile(action, rest);
    }
    if resource == "server" {
        return server::run(action, rest);
    }
    if resource == "reminder" {
        return run_reminder(action, rest);
    }
    if resource == "artifact" {
        return artifact::run(action, rest);
    }
    if resource == "attachment" {
        return run_attachment(action, rest);
    }
    if matches!(resource.as_str(), "message" | "inbox") && action == "read" {
        return message::read(rest);
    }
    if resource == "message" && action == "resolve" {
        return message::resolve(rest);
    }
    if resource == "channel" && matches!(action.as_str(), "mute" | "unmute") {
        return run_channel_mute(action == "mute", rest);
    }
    if resource == "channel" && action != "list" {
        return channel::run(action, rest);
    }
    let allowed = match (resource.as_str(), action.as_str()) {
        ("channel", "list") => &["--as-agent"][..],
        ("inbox", "check") => &["--view", "--as-agent"],
        ("inbox", "dismiss") => &["--target", "--before", "--as-agent"],
        ("inbox", "mark-unread") => &["--target", "--id", "--as-agent"],
        ("thread", "list") => &["--as-agent"],
        ("thread", "follow" | "unfollow") => &["--target", "--as-agent"],
        ("message", "send") => &["--target", "--text", "--attachment-id", "--as-agent"],
        ("message", "react") => &["--message-id", "--emoji", "--remove", "--as-agent"],
        ("message", "search") => &[
            "--target",
            "--query",
            "--sender",
            "--after",
            "--before",
            "--sort",
            "--limit",
            "--offset",
            "--cursor",
            "--as-agent",
        ],
        _ => return Err("Unknown command. Run raft --help.".into()),
    };
    let (options, attachment_ids) = parse_options_and_attachments(rest, allowed)?;
    let required = |option| {
        options
            .get(option)
            .copied()
            .ok_or_else(|| format!("Missing {option}."))
    };
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, options.get("--as-agent").copied())?;
    let channels = visible_channels(&db, member)?;
    match (resource.as_str(), action.as_str()) {
        ("inbox", "dismiss") => {
            dismiss_inbox(&db, &channels, member, &options)?;
        }
        ("inbox", "mark-unread") => {
            let target = required("--target")?;
            let (channel, parent) = resolve_target(&channels, target)?;
            let message = options
                .get("--id")
                .map(|id| id.parse::<i64>())
                .transpose()?;
            db.mark_unread_from(member, channel.id, parent, message)?;
            println!("Marked {target} unread.");
        }
        ("channel", "list") => {
            let muted_channels = db.muted_channels(member)?;
            for channel in channels {
                let archived = if channel.archived { " (archived)" } else { "" };
                let private = if channel.private { " (private)" } else { "" };
                let muted = if muted_channels.contains(&channel.id) {
                    " (muted)"
                } else {
                    ""
                };
                let announcement =
                    channel
                        .announcement
                        .as_ref()
                        .map_or_else(String::new, |announcement| {
                            format!(
                                "  announcement=artifact:{} v{}",
                                announcement.artifact, announcement.revision
                            )
                        });
                println!(
                    "{}{private}{archived}{muted}{announcement}",
                    channel.reference()
                );
            }
        }
        ("inbox", "check") => {
            match options.get("--view").copied() {
                None | Some("unread") => (),
                Some("mentions") => return print_inbox_mentions(&db, &channels, member),
                Some(_) => return Err("Choose unread or mentions for --view.".into()),
            }
            print_artifact_notices(&db, member, false)?;
            db.fire_due_reminders(member, reminders::now())?;
            for reminder in db
                .reminders(member, false)?
                .iter()
                .filter(|entry| entry.pending_at.is_some())
            {
                println!(
                    "reminder:{}  {}  revision={}",
                    reminder.id,
                    reminder.title,
                    reminder.pending_revision.unwrap_or(reminder.revision)
                );
            }
            for entry in db.unread_conversations(member)? {
                if entry.in_inbox()
                    && let Some(channel) = channels
                        .iter()
                        .find(|channel| channel.id == entry.channel_id)
                {
                    let thread = entry
                        .parent_id
                        .map_or_else(String::new, |id| format!(":{id}"));
                    let mention = if entry.has_muted_mention {
                        "  mention"
                    } else if entry.manually_unread && entry.activity_count == 0 {
                        "  marked unread"
                    } else {
                        ""
                    };
                    println!(
                        "{}{thread}  {} unread{mention}",
                        channel.reference(),
                        entry.activity_count
                    );
                }
            }
            for task in db
                .followed_tasks(member)?
                .into_iter()
                .filter(|task| task.unread > 0)
            {
                if let Some(channel) = channels
                    .iter()
                    .find(|channel| channel.id == task.channel_id)
                {
                    println!(
                        "{}:#{}  {} unread",
                        channel.reference(),
                        task.task_id,
                        task.unread
                    );
                }
            }
        }
        ("thread", "list") => {
            for follow in db.followed_threads(member)? {
                if let Some(channel) = channels
                    .iter()
                    .find(|channel| channel.id == follow.channel_id)
                {
                    println!(
                        "{}:{}  {}",
                        channel.reference(),
                        follow.root_id,
                        follow.reason
                    );
                }
            }
        }
        ("thread", "follow" | "unfollow") => {
            let (channel, parent) = resolve_target(&channels, required("--target")?)?;
            let root = parent.ok_or("Include the thread's root message ID in --target.")?;
            db.set_thread_followed(member, channel.id, root, action == "follow")?;
            println!("{}:{root}", channel.reference());
        }
        ("message", "send") => {
            let target = required("--target")?;
            let body = read_body(options.get("--text").copied(), !attachment_ids.is_empty())?;
            let (channel, parent) = resolve_writable_target(&db, &channels, target, member)?;
            let id =
                db.post_message_with_uploads(channel, parent, &body, member, &attachment_ids)?;
            println!("{id}");
        }
        ("message", "react") => {
            let id: i64 = required("--message-id")?.parse()?;
            let emoji = required("--emoji")?;
            let selected = !options.contains_key("--remove");
            if !db.set_reaction_as(member, None, id, emoji, selected)? {
                return Err(format!("Message {id} is unavailable for reactions.").into());
            }
            let verb = if selected { "added to" } else { "removed from" };
            println!("Reaction {} {verb} message {id}.", emoji.trim());
        }
        ("message", "search") => {
            let target = options
                .get("--target")
                .map(|target| resolve_target(&channels, target))
                .transpose()?;
            let sender = options
                .get("--sender")
                .map(|handle| {
                    if *handle == "me" {
                        Ok(member)
                    } else {
                        db.agent_member(handle.trim_start_matches('@'))
                            .map(|agent| agent.id)
                    }
                })
                .transpose()?;
            let query = options.get("--query").copied().unwrap_or_default();
            let dates = SearchDates::parse(
                options.get("--after").copied().unwrap_or_default(),
                options.get("--before").copied().unwrap_or_default(),
            )?;
            if query.trim().is_empty() && target.is_none() && sender.is_none() && dates.is_empty() {
                return Err("Enter a query or choose a sender, target, or date range.".into());
            }
            let sort = match options.get("--sort").copied() {
                None | Some("relevance") => SearchSort::Relevant,
                Some("recent") => SearchSort::Recent,
                Some(_) => return Err("Choose relevance or recent for --sort.".into()),
            };
            let limit = options
                .get("--limit")
                .map_or(Ok(100), |limit| limit.parse())?;
            if !(1..=100).contains(&limit) {
                return Err("--limit must be between 1 and 100.".into());
            }
            let offset = options
                .get("--offset")
                .map_or(Ok(0), |offset| offset.parse())?;
            let cursor = options
                .get("--cursor")
                .map(|value| SearchCursor::parse(value))
                .transpose()?;
            if cursor.is_some() && options.contains_key("--offset") {
                return Err("Choose --offset or --cursor.".into());
            }
            if cursor.is_some() && sort != SearchSort::Recent && !query.trim().is_empty() {
                return Err("Use --sort recent with a search cursor.".into());
            }
            let page = db.search_messages_filtered(&MessageSearch {
                member,
                query,
                channel: target.map(|(channel, _)| channel.id),
                thread: target.and_then(|(_, thread)| thread),
                sender,
                sort,
                limit,
                dates: &dates,
                offset,
                cursor: cursor.as_ref(),
            })?;
            for hit in &page.hits {
                if let Some(place) = channels.iter().find(|channel| channel.id == hit.channel_id) {
                    let thread = hit
                        .parent_id
                        .map_or_else(String::new, |id| format!(":{id}"));
                    println!("{}{thread}  {}\n{}", place.reference(), hit.id, hit.body);
                }
            }
            if let Some(cursor) = page.next_cursor {
                println!("nextCursor={cursor}");
            } else if page.has_more {
                println!("nextOffset={}", u64::from(offset) + page.hits.len() as u64);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn open_cli_workspace() -> Result<Workspace, Box<dyn Error>> {
    let path = workspace_path();
    open_workspace(&path)
        .map_err(|error| format!("Could not open {}: {error}", path.display()).into())
}

fn resolve_author(db: &Workspace, agent: Option<&str>) -> Result<i64, Box<dyn Error>> {
    let inherited = std::env::var("RAFT_AGENT");
    let agent = match (agent, &inherited) {
        (Some(handle), _) => Some(handle),
        (None, Ok(handle)) => Some(handle.as_str()),
        (None, Err(std::env::VarError::NotPresent)) => None,
        (None, Err(error)) => return Err(error.clone().into()),
    };
    let member = match agent {
        Some(handle) => {
            let member = db
                .agent_member(handle)
                .map_err(|error| format!("Could not load agent @{handle}: {error}"))?;
            if db.agent_is_archived(member.id)? {
                return Err(format!("Agent @{handle} is archived.").into());
            }
            member
        }
        None => {
            if let Ok(user_handle) = std::env::var("RAFT_USER")
                && !user_handle.trim().is_empty()
            {
                db.human_member(&user_handle)
                    .map_err(|error| format!("Could not load human @{user_handle}: {error}"))?
            } else {
                let active = db.active_human_id()?;
                db.member_by_id(active)?
            }
        }
    };
    Ok(member.id)
}

fn visible_channels(db: &Workspace, member: i64) -> rusqlite::Result<Vec<Channel>> {
    db.channels_as(member)
}

fn print_inbox_mentions(
    db: &Workspace,
    channels: &[Channel],
    member: i64,
) -> Result<(), Box<dyn Error>> {
    for mention in db.inbox_mentions(member, None)? {
        let Some(channel) = channels
            .iter()
            .find(|channel| channel.id == mention.channel_id)
        else {
            continue;
        };
        let mut target = channel.reference();
        let (kind, id) = match mention.target {
            MentionTarget::Message { id, parent } => {
                if let Some(root) = parent {
                    target.push_str(&format!(":{root}"));
                }
                ("message", id)
            }
            MentionTarget::TaskComment { id, task } => {
                target.push_str(&format!(":#{task}"));
                ("comment", id)
            }
        };
        let status = if mention.unread { "unread" } else { "read" };
        println!(
            "{target}  {kind}={id}  {status}  {}\n{}",
            mention.author, mention.body
        );
    }
    print_artifact_notices(db, member, true)
}

fn print_artifact_notices(
    db: &Workspace,
    member: i64,
    mentions_only: bool,
) -> Result<(), Box<dyn Error>> {
    for notice in db.unread_artifact_notices(member)? {
        if mentions_only && notice.reason != "mentioned" {
            continue;
        }
        let context = notice
            .review
            .map(|id| format!("review={id}"))
            .or_else(|| notice.comment.map(|id| format!("comment={id}")))
            .unwrap_or_default();
        println!(
            "artifact-notice:{}  artifact:{} v{}  {} {} {context}  {}  {}",
            notice.id,
            notice.artifact,
            notice.revision,
            notice.kind,
            notice.reason,
            notice.author,
            notice.title
        );
    }
    Ok(())
}

fn dismiss_inbox(
    db: &Workspace,
    channels: &[Channel],
    member: i64,
    options: &Options<'_>,
) -> Result<(), Box<dyn Error>> {
    match (options.get("--target"), options.get("--before")) {
        (Some(target), None) => dismiss_inbox_target(db, channels, member, target),
        (None, Some(before)) => dismiss_older_inbox_activity(db, member, before),
        _ => Err("Pass exactly one of --target or --before.".into()),
    }
}

fn dismiss_inbox_target(
    db: &Workspace,
    channels: &[Channel],
    member: i64,
    target: &str,
) -> Result<(), Box<dyn Error>> {
    if target.starts_with("reminder:") {
        return Err("Use raft reminder ack to acknowledge a reminder.".into());
    }
    let done = if let Some(notice) = target.strip_prefix("artifact-notice:") {
        db.mark_artifact_notice_read(member, notice.parse()?)?
    } else if let Some((target, task)) = target.rsplit_once(":#") {
        let (channel, parent) = resolve_target(channels, target)?;
        let task = task.parse::<i64>()?;
        if parent.is_some() || !db.tasks(channel.id)?.iter().any(|entry| entry.id == task) {
            return Err("The target task does not exist.".into());
        }
        let through = db
            .followed_tasks(member)?
            .into_iter()
            .find(|entry| entry.task_id == task)
            .and_then(|entry| entry.activity_through);
        if let Some(through) = through {
            db.mark_task_comments_read(member, task, through)?;
        }
        through.is_some()
    } else {
        let (channel, parent) = resolve_target(channels, target)?;
        let through = db
            .unread_conversations(member)?
            .into_iter()
            .find(|entry| entry.channel_id == channel.id && entry.parent_id == parent)
            .and_then(|entry| entry.activity_through);
        if let Some(through) = through {
            db.mark_read(member, channel.id, parent, through)?;
        }
        through.is_some()
    };
    if done {
        println!("Dismissed {target}.");
    } else {
        println!("No unread Inbox activity for {target}.");
    }
    Ok(())
}

fn dismiss_older_inbox_activity(
    db: &Workspace,
    member: i64,
    before: &str,
) -> Result<(), Box<dyn Error>> {
    let before = chrono::NaiveDate::parse_from_str(before, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|time| time.and_utc())
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(before)
                .ok()
                .map(|time| time.to_utc())
        })
        .ok_or("Use a UTC date (YYYY-MM-DD) or an RFC 3339 time for --before.")?;
    let cutoff = before.timestamp() + i64::from(before.timestamp_subsec_nanos() != 0);
    if cutoff > reminders::now() - 86_400 {
        return Err("--before must be at least 24 hours ago.".into());
    }
    let conversations = db.unread_conversations(member)?;
    let tasks = db.followed_tasks(member)?;
    let mut dismissed = 0;
    for entry in conversations {
        if let (Some(at), Some(through)) = (entry.activity_at, entry.activity_through)
            && at < cutoff
        {
            db.mark_read(member, entry.channel_id, entry.parent_id, through)?;
            dismissed += 1;
        }
    }
    for task in tasks {
        if let (Some(at), Some(through)) = (task.activity_at, task.activity_through)
            && at < cutoff
        {
            db.mark_task_comments_read(member, task.task_id, through)?;
            dismissed += 1;
        }
    }
    let unit = if dismissed == 1 { "item" } else { "items" };
    println!("Dismissed {dismissed} Inbox {unit}.");
    Ok(())
}

fn run_channel_mute(muted: bool, args: &[String]) -> Result<(), Box<dyn Error>> {
    let (positional, args) = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => (Some(first.as_str()), rest),
        _ => (None, args),
    };
    let options = parse_options(args, &["--target", "--as-agent"])?;
    let flag = options.get("--target").copied();
    if let (Some(positional), Some(flag)) = (positional, flag)
        && positional != flag
    {
        return Err("Choose one channel target.".into());
    }
    let target = positional
        .or(flag)
        .ok_or("Pass a channel such as #general.")?;
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, options.get("--as-agent").copied())?;
    let channels = visible_channels(&db, member)?;
    let (channel, parent) = resolve_target(&channels, target)?;
    if parent.is_some() || channel.direct_handle.is_some() {
        return Err("Pass a channel such as #general.".into());
    }
    db.set_activity_muted(member, channel.id, muted)?;
    let action = if muted { "Muted" } else { "Unmuted" };
    println!("{action} {}.", channel.reference());
    Ok(())
}

fn resolve_writable_target(
    db: &Workspace,
    channels: &[Channel],
    target: &str,
    author: i64,
) -> Result<(i64, Option<i64>), Box<dyn Error>> {
    match resolve_target(channels, target) {
        Ok((channel, _)) if channel.archived => {
            Err(format!("{} is archived.", channel.reference()).into())
        }
        Ok((channel, _)) if !db.member_can_write_channel(author, channel.id)? => Err(format!(
            "Join {} before posting. Run raft channel join --target '{}'.",
            channel.reference(),
            channel.reference()
        )
        .into()),
        Ok((channel, parent)) => Ok((channel.id, parent)),
        Err(error) => {
            let Some(handle) = target
                .strip_prefix("dm:@")
                .filter(|handle| !handle.contains(':'))
            else {
                return Err(error.into());
            };
            let peer = db.agent_member(handle)?;
            if author != peer.id && author != db.local_member()?.id {
                return Err("This agent does not participate in the direct conversation.".into());
            }
            Ok((db.open_direct_conversation(peer.id)?, None))
        }
    }
}

fn run_attachment(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let (reference, args, allowed) = match action {
        "upload" => (
            None,
            args,
            &["--path", "--target", "--channel", "--as-agent"][..],
        ),
        "view" => {
            let (reference, args) = match args.split_first() {
                Some((first, rest)) if !first.starts_with('-') => (Some(first.as_str()), rest),
                _ => (None, args),
            };
            (reference, args, &["--id", "--output", "--as-agent"][..])
        }
        _ => return Err("Unknown attachment command. Run raft --help.".into()),
    };
    let options = parse_options(args, allowed)?;
    let option = |flag| options.get(flag).copied();
    let required = |flag| option(flag).ok_or_else(|| format!("Missing {flag}."));
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    if action == "upload" {
        let target = match (option("--target"), option("--channel")) {
            (Some(_), Some(_)) => return Err("Choose --target or --channel.".into()),
            (Some(target), None) | (None, Some(target)) => target,
            (None, None) => return Err("Missing --target.".into()),
        };
        let file = PendingAttachment::read(Path::new(required("--path")?), ATTACHMENT_LIMIT)?;
        let channels = visible_channels(&db, member)?;
        let (destination, task) = match target.rsplit_once(":#") {
            Some((destination, task)) => (destination, Some(task.parse::<i64>()?)),
            None => (target, None),
        };
        let (channel, parent) = resolve_writable_target(&db, &channels, destination, member)?;
        if let Some(task) = task {
            if parent.is_some() || !db.tasks(channel)?.iter().any(|entry| entry.id == task) {
                return Err("The target task does not exist.".into());
            }
        } else if let Some(parent) = parent {
            match db.message_parent(channel, parent) {
                Ok(None) => (),
                Ok(Some(_)) | Err(rusqlite::Error::QueryReturnedNoRows) => {
                    return Err("The target thread does not exist.".into());
                }
                Err(error) => return Err(error.into()),
            }
        }
        let id = db.stage_attachment(channel, member, &file)?;
        println!("Attachment ID: {id}");
        println!("{}  {} bytes", file.name, file.bytes.len());
    } else {
        let id = match (reference, option("--id")) {
            (Some(_), Some(_)) => return Err("Pass the attachment ID once.".into()),
            (Some(reference), None) | (None, Some(reference)) => parse_attachment_id(reference)?,
            (None, None) => return Err("Pass the attachment ID.".into()),
        };
        let output = required("--output")?;
        let bytes = match db.attachment_for_member(id, member) {
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(format!("Attachment {id} is unavailable.").into());
            }
            result => result?,
        };
        save_attachment_to(Path::new(output), &bytes)?;
        println!("Saved attachment {id} to {output}");
    }
    Ok(())
}

fn run_agent_process(args: &[String]) -> Result<ExitCode, Box<dyn Error>> {
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or("Put the runtime command after --.")?;
    let options = parse_options(&args[..separator], &["--handle", "--cwd"])?;
    let handle = options.get("--handle").ok_or("Missing --handle.")?;
    let (program, arguments) = args[separator + 1..]
        .split_first()
        .ok_or("Enter a runtime command after --.")?;
    let path = std::path::absolute(workspace_path())?;
    let db = open_workspace(&path)?;
    let member = resolve_author(&db, Some(handle))?;
    let _lease = WorkerLease::reserve(&path, member)?;
    resolve_author(&db, Some(handle))?;
    let mut command = worker_command(
        program,
        arguments,
        options.get("--cwd").map(Path::new),
        &path,
        handle,
        &std::env::current_exe()?,
    )?;
    let status = command
        .status()
        .map_err(|error| format!("Could not run {program}: {error}"))?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}

fn run_agent(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let allowed = match action {
        "register" => &["--handle", "--name", "--description"][..],
        "list" => &[],
        _ => return Err("Unknown agent command. Run raft --help.".into()),
    };
    let options = parse_options(args, allowed)?;
    let db = open_cli_workspace()?;
    if action == "register" {
        let handle = options.get("--handle").ok_or("Missing --handle.")?;
        let name = options.get("--name").ok_or("Missing --name.")?;
        let description = options.get("--description").copied().unwrap_or_default();
        let id = db.register_agent_with_description(handle, name, description)?;
        println!("@{handle}  {id}");
    } else {
        for agent in db.agent_identities()? {
            println!("@{}  {}", agent.handle, agent.member.display_name);
        }
    }
    Ok(())
}

fn run_profile(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = open_cli_workspace()?;
    let local = db.local_member()?;
    match action {
        "show" => {
            let agent = match args {
                [] => None,
                [handle] => Some(
                    handle
                        .strip_prefix('@')
                        .ok_or("Use @HANDLE to select an agent.")?,
                ),
                _ => return Err("Expected at most one @HANDLE.".into()),
            };
            let member = match agent {
                Some(handle) => db.agent_member(handle)?.id,
                None => resolve_author(&db, None)?,
            };
            if member == local.id {
                println!("{}", local.display_name);
            } else {
                let profile = db.agent_profile(member)?;
                println!("@{}  {}", profile.handle, profile.member.display_name);
                if !profile.description.is_empty() {
                    println!("{}", profile.description);
                }
            }
        }
        "update" => {
            let options = parse_options(args, &["--display-name", "--description", "--as-agent"])?;
            let name = options.get("--display-name").copied();
            let description = options.get("--description").copied();
            if name.is_none() && description.is_none() {
                return Err("Provide --display-name or --description.".into());
            }
            let member = resolve_author(&db, options.get("--as-agent").copied())?;
            if member == local.id {
                if description.is_some() {
                    return Err("Use a registered agent to update a profile description.".into());
                }
                let name = name.unwrap().trim();
                if name.is_empty() || name.chars().count() > 64 || name.contains(char::is_control) {
                    return Err("Enter a display name between 1 and 64 characters.".into());
                }
                db.rename_local_member(name)?;
            } else {
                db.update_agent_profile(member, name, description)?;
            }
        }
        _ => return Err("Unknown profile command. Run raft --help.".into()),
    }
    Ok(())
}

fn run_reminder(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let allowed = match action {
        "schedule" => &[
            "--title",
            "--delay-seconds",
            "--at",
            "--fire-at",
            "--repeat",
            "--tz",
            "--channel",
            "--message-id",
            "--as-agent",
        ][..],
        "list" => &["--all", "--status", "--as-agent"],
        "trigger" => &[
            "--key",
            "--title",
            "--level",
            "--merge-window",
            "--details",
            "--channel",
            "--message-id",
            "--as-agent",
        ],
        "log" => &["--id", "--key", "--limit", "--as-agent"],
        "show" | "cancel" => &["--id", "--as-agent"],
        "update" => &[
            "--id",
            "--title",
            "--in",
            "--fire-at",
            "--cadence",
            "--tz",
            "--revision",
            "--as-agent",
        ],
        "snooze" => &["--id", "--by", "--as-agent"],
        "ack" => &["--id", "--revision", "--as-agent"],
        _ => return Err("Unknown reminder command. Run raft --help.".into()),
    };
    let options = parse_options(args, allowed)?;
    let option = |flag| options.get(flag).copied();
    let required = |flag| option(flag).ok_or_else(|| format!("Missing {flag}."));
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    let now = reminders::now();
    if !matches!(action, "trigger" | "log") {
        db.fire_due_reminders(member, now)?;
    }
    match action {
        "schedule" => {
            if option("--at").is_some() && option("--fire-at").is_some() {
                return Err("Choose --at or --fire-at.".into());
            }
            let repeat = match option("--repeat").map(str::trim) {
                Some(rule) => Some(parse_reminder_repeat(rule, option("--tz"))?),
                None if option("--tz").is_some() => return Err("--tz requires --repeat.".into()),
                None => None,
            };
            let at = option("--at").or_else(|| option("--fire-at"));
            let due = match (option("--delay-seconds"), at, &repeat) {
                (Some(delay), None, _) => reminders::due_after(delay.parse()?, now)?,
                (None, Some(at), _) => parse_reminder_timestamp(at)?,
                (None, None, Some(repeat)) => repeat
                    .next_after(now)
                    .ok_or("Choose a repeat rule with a future occurrence.")?,
                _ => return Err("Choose a delay, a timestamp, or a repeat rule.".into()),
            };
            if due <= now {
                return Err("Choose a reminder time in the future.".into());
            }
            let anchor =
                resolve_reminder_anchor(&db, member, option("--channel"), option("--message-id"))?;
            let id = db.schedule_reminder(member, required("--title")?, due, repeat, anchor)?;
            print_reminder(&db.reminder(member, id)?);
        }
        "trigger" => {
            let level = match option("--level")
                .unwrap_or("wake")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "wake" => TriggerLevel::Wake,
                "log" => TriggerLevel::Log,
                _ => return Err("Choose wake or log for --level.".into()),
            };
            let key = required("--key")?;
            let title = required("--title")?;
            let merge_seconds = option("--merge-window")
                .map(parse_reminder_delay)
                .transpose()?
                .unwrap_or(600);
            let details = match option("--details") {
                Some("-") => {
                    let stdin = io::stdin();
                    if stdin.is_terminal() {
                        return Err("Pipe details to standard input when using --details -.".into());
                    }
                    let mut bytes = Vec::new();
                    stdin
                        .take(TRIGGER_DETAILS_MAX_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)?;
                    if bytes.len() > TRIGGER_DETAILS_MAX_BYTES {
                        return Err("Trigger details must be at most 4096 bytes.".into());
                    }
                    Some(String::from_utf8(bytes)?)
                }
                Some(text) if text.len() > TRIGGER_DETAILS_MAX_BYTES => {
                    return Err("Trigger details must be at most 4096 bytes.".into());
                }
                Some(text) => Some(text.to_owned()),
                None => None,
            };
            let anchor =
                resolve_reminder_anchor(&db, member, option("--channel"), option("--message-id"))?;
            let now = reminders::now();
            db.fire_due_reminders(member, now)?;
            let entry = db.trigger_reminder(
                member,
                ReminderTrigger {
                    key,
                    title,
                    details: details.as_deref(),
                    level,
                    merge_seconds,
                    anchor,
                },
                now,
            )?;
            print_trigger_entry(key.trim(), &entry);
        }
        "log" => match (option("--id"), option("--key")) {
            (Some(id), None) => {
                if option("--limit").is_some() {
                    return Err("--limit applies only to trigger history by key.".into());
                }
                for event in db.reminder_history(member, parse_reminder_id(id)?)? {
                    let actor = if matches!(event.kind.as_str(), "fired" | "snapshot") {
                        "system"
                    } else {
                        "owner"
                    };
                    let next = event.next_label().unwrap_or_else(|| "none".into());
                    println!(
                        "{}  {} by {actor}  revision={}  status={}  next={next}  {}",
                        event.time_label(),
                        event.kind,
                        event.revision,
                        event.status,
                        event.title
                    );
                }
            }
            (None, Some(key)) => {
                let limit = option("--limit").map(str::parse).transpose()?.unwrap_or(50);
                for entry in db.reminder_trigger_history(member, key, limit, now)? {
                    print_trigger_entry(key.trim(), &entry);
                }
            }
            _ => return Err("Choose exactly one of --id and --key.".into()),
        },
        "list" => {
            let status = option("--status");
            if let Some(status) = status
                && !matches!(status, "scheduled" | "fired" | "acknowledged" | "canceled")
            {
                return Err(
                    "Choose scheduled, fired, acknowledged, or canceled for --status.".into(),
                );
            }
            for reminder in
                db.reminders(member, options.contains_key("--all") || status.is_some())?
            {
                if status.is_none_or(|status| reminder.status == status) {
                    print_reminder(&reminder);
                }
            }
        }
        _ => {
            let id = parse_reminder_id(required("--id")?)?;
            let reminder = db.reminder(member, id)?;
            if action == "show" {
                print_reminder(&reminder);
                if let Some(details) = &reminder.trigger_details {
                    print_trigger_details(details);
                }
                if let Some(anchor) = reminder.anchor
                    && let Some(channel) = visible_channels(&db, member)?
                        .into_iter()
                        .find(|channel| channel.id == anchor.channel)
                {
                    match db.message_parent(anchor.channel, anchor.message) {
                        Ok(parent) => {
                            let mut target = channel.reference();
                            if let Some(parent) = parent {
                                target.push_str(&format!(":{parent}"));
                            }
                            println!("source={target}  message-id={}", anchor.message);
                        }
                        Err(rusqlite::Error::QueryReturnedNoRows) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                return Ok(());
            }
            if action == "update" {
                let title = option("--title");
                let delay = option("--in");
                let timestamp = option("--fire-at");
                let cadence = option("--cadence").map(str::trim);
                let zone = option("--tz");
                if [title, delay, timestamp, cadence, zone]
                    .iter()
                    .all(Option::is_none)
                {
                    return Err("Pass a title, time, cadence, or time zone to update.".into());
                }
                let existing_calendar = match &reminder.repeat {
                    Some(Repeat::Calendar(rule)) => Some(rule),
                    _ => None,
                };
                let repeat = match (cadence, zone) {
                    (Some("none"), None) => None,
                    (Some("none"), Some(_)) => {
                        return Err("--tz requires a calendar cadence.".into());
                    }
                    (Some(rule), zone) => {
                        let repeat = parse_reminder_repeat(
                            rule,
                            zone.or_else(|| existing_calendar.map(CalendarRepeat::zone)),
                        )?;
                        if zone.is_some() && matches!(repeat, Repeat::Interval(_)) {
                            return Err("--tz requires a calendar cadence.".into());
                        }
                        Some(repeat)
                    }
                    (None, Some(zone)) => {
                        let rule = existing_calendar.ok_or("--tz requires a calendar cadence.")?;
                        Some(Repeat::Calendar(CalendarRepeat::parse(
                            &rule.request(),
                            zone,
                        )?))
                    }
                    (None, None) => reminder.repeat.clone(),
                };
                let due = match (delay, timestamp) {
                    (Some(_), Some(_)) => return Err("Choose --in or --fire-at.".into()),
                    (Some(delay), None) => reminders::due_after(parse_reminder_delay(delay)?, now)?,
                    (None, Some(at)) => {
                        let due = parse_reminder_timestamp(at)?;
                        if due <= now {
                            return Err("Choose a reminder time in the future.".into());
                        }
                        due
                    }
                    (None, None) => match &repeat {
                        Some(rule) if repeat != reminder.repeat => rule
                            .next_after(now)
                            .ok_or("Choose a repeat rule with a future occurrence.")?,
                        _ => reminder.due_at,
                    },
                };
                let revision = option("--revision")
                    .map(str::parse)
                    .transpose()?
                    .unwrap_or(reminder.revision);
                if !db.update_reminder(
                    member,
                    id,
                    revision,
                    title.unwrap_or(&reminder.title),
                    due,
                    repeat,
                )? {
                    return Err(
                        "The reminder changed or is no longer scheduled. Run raft reminder show."
                            .into(),
                    );
                }
                print_reminder(&db.reminder(member, id)?);
                return Ok(());
            }
            let (revision, change) = match action {
                "snooze" => (
                    reminder.revision,
                    ReminderChange::Snooze(reminders::due_after(
                        parse_reminder_delay(required("--by")?)?,
                        now,
                    )?),
                ),
                "ack" => (
                    required("--revision")?.parse()?,
                    ReminderChange::Acknowledge,
                ),
                "cancel" => (reminder.revision, ReminderChange::Cancel),
                _ => unreachable!(),
            };
            if !db.change_reminder(member, id, revision, change)? {
                return Err(
                    "The reminder changed or is no longer active. Run raft reminder show.".into(),
                );
            }
            print_reminder(&db.reminder(member, id)?);
        }
    }
    Ok(())
}

fn parse_reminder_id(id: &str) -> Result<i64, std::num::ParseIntError> {
    id.strip_prefix("reminder:").unwrap_or(id).parse()
}

fn resolve_reminder_anchor(
    db: &Workspace,
    member: i64,
    target: Option<&str>,
    message: Option<&str>,
) -> Result<Option<ReminderAnchor>, Box<dyn Error>> {
    match (target, message) {
        (Some(target), Some(message)) => {
            let channels = visible_channels(db, member)?;
            let (channel, thread) = resolve_target(&channels, target)?;
            let message = message.parse()?;
            if let Some(root) = thread
                && root != message
                && db.message_parent(channel.id, message)? != Some(root)
            {
                return Err("The message is outside the named thread.".into());
            }
            Ok(Some(ReminderAnchor {
                channel: channel.id,
                message,
            }))
        }
        (None, None) => Ok(None),
        _ => Err("Pass --channel and --message-id together.".into()),
    }
}

fn print_trigger_entry(key: &str, entry: &TriggerEntry) {
    let reminder = entry
        .reminder
        .map(|id| format!("  reminder:{id}"))
        .unwrap_or_default();
    println!(
        "{}  {}  {key}  {}{reminder}",
        entry.time_label(),
        entry.outcome,
        entry.title
    );
    if let Some(details) = &entry.details {
        print_trigger_details(details);
    }
}

fn print_trigger_details(details: &str) {
    for line in details.replace('\r', "").lines() {
        println!("  {line}");
    }
}

fn parse_reminder_repeat(rule: &str, zone: Option<&str>) -> Result<Repeat, Box<dyn Error>> {
    if let Some(interval) = rule.strip_prefix("every:") {
        return Ok(Repeat::Interval(parse_reminder_delay(interval)?));
    }
    let zone = zone.unwrap_or_else(|| reminders::system_zone());
    Ok(Repeat::Calendar(CalendarRepeat::parse(rule, zone)?))
}

fn parse_reminder_timestamp(at: &str) -> Result<i64, Box<dyn Error>> {
    let time = chrono::DateTime::parse_from_rfc3339(at)
        .map_err(|_| "Use an RFC 3339 timestamp with a time zone.")?;
    Ok(time.timestamp() + i64::from(time.timestamp_subsec_nanos() != 0))
}

fn parse_reminder_delay(value: &str) -> Result<i64, Box<dyn Error>> {
    let (digits, multiplier) = match value.as_bytes().last() {
        Some(b's') => (&value[..value.len() - 1], 1),
        Some(b'm') => (&value[..value.len() - 1], 60),
        Some(b'h') => (&value[..value.len() - 1], 3600),
        Some(b'd') => (&value[..value.len() - 1], 86400),
        _ => (value, 1),
    };
    digits
        .parse::<i64>()?
        .checked_mul(multiplier)
        .ok_or_else(|| "The delay is too large.".into())
}

fn print_reminder(reminder: &Reminder) {
    let cadence = reminder
        .repeat
        .as_ref()
        .map(|repeat| format!("  repeats {}", repeat.label()))
        .unwrap_or_default();
    let pending = reminder
        .pending_label()
        .zip(reminder.pending_revision)
        .map(|(time, revision)| format!("  due occurrence {time}  pending-revision={revision}"))
        .unwrap_or_default();
    println!(
        "{}  {}  {}  revision={}  {}{cadence}{pending}",
        reminder.id,
        reminder.status,
        reminder.due_label(),
        reminder.revision,
        reminder.title
    );
}

fn read_body(text: Option<&str>, allow_empty: bool) -> Result<String, Box<dyn Error>> {
    let mut body = String::new();
    if let Some(text) = text {
        body.push_str(text);
    } else {
        if io::stdin().is_terminal() {
            if allow_empty {
                return Ok(body);
            }
            return Err("Pass --text or pipe a message on standard input.".into());
        }
        io::stdin().read_to_string(&mut body)?;
    }
    if !allow_empty && body.trim().is_empty() {
        return Err("Enter a message.".into());
    }
    Ok(body)
}

fn run_task(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let (reference, args) = if matches!(
        action,
        "update"
            | "claim"
            | "unclaim"
            | "read"
            | "reply"
            | "follow"
            | "unfollow"
            | "search"
            | "assign"
            | "unassign"
            | "amend"
            | "history"
            | "delete"
            | "show"
    ) && let Some((first, rest)) = args.split_first()
        && !first.starts_with('-')
    {
        (Some(first.as_str()), rest)
    } else {
        (None, args)
    };
    let (positional_assignee, args) = if action == "assign"
        && reference.is_some()
        && let Some((first, rest)) = args.split_first()
        && !first.starts_with('-')
    {
        (Some(first.as_str()), rest)
    } else {
        (None, args)
    };
    let allowed = match action {
        "list" => &[
            "--target",
            "--status",
            "--mine",
            "--following",
            "--as-agent",
        ][..],
        "create" => &["--target", "--title", "--message-id", "--as-agent"],
        "update" => &["--target", "--number", "--status", "--reason", "--as-agent"],
        "claim" | "unclaim" | "follow" | "unfollow" => &["--target", "--number", "--as-agent"],
        "show" | "history" => &["--target", "--channel", "--number", "--as-agent"],
        "amend" => &[
            "--target",
            "--channel",
            "--number",
            "--title",
            "--description",
            "--clear-description",
            "--as-agent",
        ],
        "assign" => &[
            "--target",
            "--channel",
            "--number",
            "--assignee",
            "--reason",
            "--expected-revision",
            "--as-agent",
        ],
        "unassign" | "delete" => &[
            "--target",
            "--channel",
            "--number",
            "--expected-revision",
            "--as-agent",
        ],
        "read" => &["--target", "--number", "--id", "--as-agent"],
        "search" => &["--target", "--number", "--query", "--as-agent"],
        "reply" => &[
            "--target",
            "--number",
            "--text",
            "--attachment-id",
            "--as-agent",
        ],
        _ => return Err("Unknown task command. Run raft --help.".into()),
    };
    let (options, attachment_ids) = parse_options_and_attachments(args, allowed)?;
    let option = |flag| options.get(flag).copied();
    let required = |flag| option(flag).ok_or_else(|| format!("Missing {flag}."));
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    let channels = visible_channels(&db, member)?;
    let channel_named = |target| -> Result<&Channel, Box<dyn Error>> {
        let (channel, parent) = resolve_target(&channels, target)?;
        if parent.is_some() {
            return Err("Expected a channel name.".into());
        }
        Ok(channel)
    };
    if action == "list" {
        let tasks = match option("--target") {
            Some(target) => db.tasks_as(member, Some(channel_named(target)?.id))?,
            None => db.tasks_as(member, None)?,
        };
        let status = option("--status");
        if let Some(value) = status
            && value != "all"
            && value != "in_review"
            && !TASK_STATUSES.iter().any(|(key, _)| *key == value)
        {
            return Err(format!("Unknown task status {value}.").into());
        }
        let mine = options.contains_key("--mine");
        let following = options
            .contains_key("--following")
            .then(|| db.followed_tasks(member))
            .transpose()?;
        for task in tasks {
            let unread = if let Some(following) = &following {
                let Some(follow) = following.iter().find(|follow| follow.task_id == task.id) else {
                    continue;
                };
                Some(follow.unread)
            } else {
                None
            };
            if mine
                && !task
                    .assignee
                    .as_ref()
                    .is_some_and(|assignee| assignee.id == member)
            {
                continue;
            }
            if !status.map_or_else(
                || !mine || !matches!(task.status.as_str(), "backlog" | "done" | "closed"),
                |status| status == "all" || task.status == status,
            ) {
                continue;
            }
            if let Some(channel) = channels
                .iter()
                .find(|channel| channel.id == task.channel_id)
            {
                print_task(channel, &task, unread);
            }
        }
        return Ok(());
    }
    if action == "create" {
        let channel = channel_named(required("--target")?)?;
        let title = required("--title")?;
        if title.trim().is_empty() {
            return Err("Enter a task title.".into());
        }
        let id = match option("--message-id") {
            Some(source) => {
                db.create_task_from_message_as(channel.id, source.parse()?, title, member)?
            }
            None => db.create_task_as(channel.id, title, member)?,
        };
        println!("{}:#{id}", channel.reference());
        return Ok(());
    }
    let (channel, id) = match reference {
        Some(reference) => {
            if option("--target").is_some()
                || option("--channel").is_some()
                || option("--number").is_some()
            {
                return Err("Choose a task reference or --target and --number.".into());
            }
            if reference
                .trim()
                .trim_start_matches('<')
                .starts_with(raft_rune::references::WORKSPACE_LINK_PREFIX)
            {
                let Some(raft_rune::references::Reference::Task(channel, id)) =
                    db.resolve_pasted_reference(member, reference)?
                else {
                    return Err("That task link is unavailable in the active workspace.".into());
                };
                let channel = channels
                    .iter()
                    .find(|place| place.id == channel)
                    .ok_or("That channel is unavailable.")?;
                (channel, id)
            } else {
                let (target, id) = reference
                    .rsplit_once(":#")
                    .ok_or("Expected a copied task link or a reference such as #general:#1.")?;
                (channel_named(target)?, id.parse::<i64>()?)
            }
        }
        None => {
            let target = match (option("--target"), option("--channel")) {
                (Some(_), Some(_)) => return Err("Choose --target or --channel.".into()),
                (Some(target), None) | (None, Some(target)) => target,
                (None, None) => return Err("Missing --target.".into()),
            };
            (
                channel_named(target)?,
                required("--number")?.parse::<i64>()?,
            )
        }
    };
    let task = find_task(&db, member, channel, id)?;
    match action {
        "delete" => {
            if member != task.created_by && member != db.local_member()?.id {
                return Err("The task creator or the local workspace owner can delete it.".into());
            }
            let revision = option("--expected-revision")
                .map(|value| value.parse::<i64>())
                .transpose()?
                .unwrap_or(task.revision);
            if !db.delete_task(channel.id, id, member, revision)? {
                return Err(
                    "The task changed or is archived. Run raft task show before retrying.".into(),
                );
            }
            println!("Deleted {}:#{id}.", channel.reference());
        }
        "follow" | "unfollow" => {
            db.set_task_followed(member, channel.id, id, action == "follow")?;
            println!("{}:#{id}", channel.reference());
        }
        "claim" | "unclaim" => {
            if action == "claim" && matches!(task.status.as_str(), "done" | "closed") {
                return Err("Reopen the task before claiming it.".into());
            }
            if !db.set_task_claim(channel.id, id, member, action == "claim")? {
                return Err(
                    "The claim could not change. Check the current assignee and task status."
                        .into(),
                );
            }
            println!("{}:#{id}", channel.reference());
        }
        "update" => {
            let status = required("--status")?;
            if !TASK_STATUSES.iter().any(|(key, _)| *key == status) {
                return Err(format!("Unknown task status {status}.").into());
            }
            db.set_task_status_as(member, channel.id, id, status, option("--reason"))?;
            println!("{}:#{id}  {status}", channel.reference());
        }
        "show" => print_task_details(channel, &task),
        "history" => {
            print_task(channel, &task, None);
            for revision in db.task_revision_history_as(member, channel.id, id)? {
                let assignee = revision.assignee.as_deref().unwrap_or("unassigned");
                println!(
                    "revision={}  {}  {}  {assignee}  {}",
                    revision.revision, revision.time, revision.status, revision.title
                );
                if !revision.description.is_empty() {
                    println!("  {}", revision.description);
                }
                if let Some(reason) = revision.assignment_reason {
                    println!("  Handoff  {reason}");
                }
            }
            for change in db.task_status_history_as(member, channel.id, id)? {
                if let Some(reason) = change.reason {
                    println!("{}  {}  {reason}", change.time, change.status);
                }
            }
        }
        "amend" => {
            let clear = options.contains_key("--clear-description");
            let description = option("--description");
            let title = option("--title");
            if clear && description.is_some() {
                return Err("Choose --description or --clear-description.".into());
            }
            if title.is_none() && description.is_none() && !clear {
                return Err("Enter a new title or description.".into());
            }
            let title = title.unwrap_or(&task.title);
            if title.trim().is_empty() {
                return Err("Enter a task title.".into());
            }
            let next_description = if clear {
                ""
            } else {
                description.unwrap_or(&task.description)
            };
            if !db.update_task_details_as(
                member,
                channel.id,
                id,
                (&task.title, &task.description),
                (title, next_description),
            )? {
                return Err("The task changed or is archived. Run raft task show.".into());
            }
            print_task_details(channel, &find_task(&db, member, channel, id)?);
        }
        "assign" | "unassign" => {
            let expected_revision = option("--expected-revision")
                .map(|value| value.parse::<i64>())
                .transpose()?;
            let reason = option("--reason")
                .map(str::trim)
                .filter(|reason| !reason.is_empty());
            let assignee = if action == "assign" {
                let handle = match (positional_assignee, option("--assignee")) {
                    (Some(_), Some(_)) => return Err("Pass the assignee once.".into()),
                    (Some(handle), None) | (None, Some(handle)) => handle,
                    (None, None) => return Err("Pass an assignee such as @reviewer.".into()),
                };
                let assignee = resolve_task_assignee(&db, member, handle)?;
                if assignee != member && member != db.local_member()?.id && reason.is_none() {
                    return Err("Pass --reason when handing a task to someone else.".into());
                }
                Some(assignee)
            } else {
                None
            };
            let assignment = TaskAssignment {
                expected_assignee: task.assignee.as_ref().map(|member| member.id),
                expected_revision,
                assignee,
                reason,
            };
            if !db.update_task_assignment_as(member, channel.id, id, assignment)? {
                return Err("The assignment could not change. Check the task revision and conversation participants.".into());
            }
            print_task_details(channel, &find_task(&db, member, channel, id)?);
        }
        "read" => {
            let comments = db.task_comments_as(member, channel.id, id)?;
            let shown = if let Some(comment_id) = option("--id") {
                let comment_id = comment_id.parse::<i64>()?;
                let comment = comments
                    .iter()
                    .find(|comment| comment.id == comment_id)
                    .ok_or_else(|| format!("Comment {comment_id} does not exist in this task."))?;
                std::slice::from_ref(comment)
            } else {
                &comments[..]
            };
            print_task_details(channel, &task);
            for comment in shown {
                print_task_comment(comment);
            }
            if let Some(comment) = shown.last() {
                db.mark_task_comments_read(member, id, comment.id)?;
            }
        }
        "search" => {
            for comment in
                db.search_task_comments_as(member, channel.id, id, required("--query")?)?
            {
                print_task_comment(&comment);
            }
        }
        "reply" => {
            let body = read_body(option("--text"), !attachment_ids.is_empty())?;
            println!(
                "{}",
                db.post_task_comment_with_uploads(channel.id, id, &body, member, &attachment_ids)?
            );
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn print_task_comment(comment: &TaskComment) {
    println!(
        "{}  {}  {}\n{}",
        comment.id, comment.time, comment.author, comment.body
    );
    for file in &comment.attachments {
        println!("  Attachment {}  {}", file.id, file.name);
    }
}

fn find_task(
    db: &Workspace,
    member: i64,
    channel: &Channel,
    id: i64,
) -> Result<Task, Box<dyn Error>> {
    db.tasks_as(member, Some(channel.id))?
        .into_iter()
        .find(|task| task.id == id)
        .ok_or_else(|| format!("Task #{id} does not exist in {}.", channel.reference()).into())
}

fn resolve_task_assignee(db: &Workspace, member: i64, handle: &str) -> Result<i64, Box<dyn Error>> {
    if handle == "me" {
        return Ok(member);
    }
    let handle = handle.strip_prefix('@').unwrap_or(handle);
    match db.agent_member(handle) {
        Ok(agent) => Ok(agent.id),
        Err(rusqlite::Error::QueryReturnedNoRows) if handle.eq_ignore_ascii_case("you") => {
            Ok(db.local_member()?.id)
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            Err(format!("Unknown assignee @{handle}.").into())
        }
        Err(error) => Err(error.into()),
    }
}

fn print_task_details(channel: &Channel, task: &Task) {
    print_task(channel, task, None);
    if !task.description.is_empty() {
        println!("{}", task.description);
    }
    if let Some(reason) = &task.assignment_reason {
        println!("Handoff  {reason}");
    }
}

fn print_task(channel: &Channel, task: &Task, unread: Option<i64>) {
    let assignee = task
        .assignee
        .as_ref()
        .map_or("unassigned", |member| member.display_name.as_str());
    println!(
        "{}:#{}  {}  {}  {}  revision={}{}",
        channel.reference(),
        task.id,
        task.status,
        assignee,
        task.title,
        task.revision,
        unread.map_or_else(String::new, |count| format!("  {count} unread"))
    );
}

type Options<'a> = HashMap<&'a str, &'a str>;

fn parse_options<'a>(args: &'a [String], allowed: &[&str]) -> Result<Options<'a>, String> {
    parse_options_and_attachments(args, allowed).map(|(options, _)| options)
}

fn parse_attachment_id(value: &str) -> Result<i64, String> {
    value
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| format!("Invalid attachment ID {value:?}."))
}

fn parse_options_and_attachments<'a>(
    args: &'a [String],
    allowed: &[&str],
) -> Result<(Options<'a>, Vec<i64>), String> {
    let mut options = HashMap::new();
    let mut attachments = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(flag) = args.next() {
        if !allowed.contains(&flag) {
            return Err(format!("Unknown option {flag}."));
        }
        let value = if matches!(
            flag,
            "--mine"
                | "--following"
                | "--all"
                | "--clear-description"
                | "--include-hidden"
                | "--files"
                | "--no-announcement"
                | "--unread"
                | "--remove"
                | "--private"
                | "--public"
                | "--channels"
                | "--agents"
                | "--humans"
                | "--full"
                | "--joined"
                | "--archived"
                | "--remove-avatar"
                | "--installed"
                | "--json"
        ) {
            ""
        } else {
            args.next()
                .ok_or_else(|| format!("Missing value for {flag}."))?
        };
        if flag == "--attachment-id" {
            let start = attachments.len();
            for id in value
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|id| !id.is_empty())
            {
                attachments.push(parse_attachment_id(id)?);
            }
            if start == attachments.len() {
                return Err("Pass at least one ID with --attachment-id.".into());
            }
        } else if options.insert(flag, value).is_some() {
            return Err(format!("Duplicate option {flag}."));
        }
    }
    Ok((options, attachments))
}

fn resolve_target<'a>(
    channels: &'a [Channel],
    target: &str,
) -> Result<(&'a Channel, Option<i64>), String> {
    raft_rune::references::conversation_target(channels, target)
        .ok_or_else(|| format!("Unknown target {target}. Run raft channel list."))
}
