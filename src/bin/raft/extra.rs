use std::{
    error::Error,
    io::{self, IsTerminal, Read},
};

use raft_rune::{
    artifacts::ArtifactReference,
    knowledge, oar,
    workspace::{HistorySlice, MessageSearch, SearchDates, SearchSort},
};

use super::{open_cli_workspace, parse_options, resolve_author, resolve_target, visible_channels};

fn read_text(option: Option<&str>) -> Result<String, Box<dyn Error>> {
    if let Some(text) = option {
        return Ok(text.to_owned());
    }
    if io::stdin().is_terminal() {
        return Err("Pass --text TEXT or pipe content on standard input.".into());
    }
    let mut buffer = String::new();
    io::stdin().read_to_string(&mut buffer)?;
    Ok(buffer)
}

pub(super) fn run_auth(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    if action != "whoami" {
        return Err("Unknown auth command. Use: raft auth whoami".into());
    }
    let options = parse_options(args, &["--as-agent", "--as-user"])?;
    let db = open_cli_workspace()?;
    let member = resolve_identity(
        &db,
        options.get("--as-agent").copied(),
        options.get("--as-user").copied(),
    )?;
    let summary = db.member_summary(member)?;
    let profile = db.workspace_profile()?;
    let workspace_id = db.artifact_workspace_id()?;
    println!("Workspace: {} ({workspace_id})", profile.name);
    println!("ID: {}", summary.member.id);
    println!("Name: {}", summary.member.display_name);
    println!("Kind: {}", summary.kind);
    println!("Role: {}", summary.role);
    if let Some(handle) = summary.handle {
        println!("Handle: @{handle}");
    }
    Ok(())
}

pub(super) fn run_user(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = open_cli_workspace()?;
    match action {
        "list" => {
            let active = db.active_human_id()?;
            for human in db.human_accounts()? {
                let handle = human
                    .handle
                    .as_deref()
                    .map_or_else(|| "@you".to_owned(), |h| format!("@{h}"));
                let marker = if human.member.id == active {
                    " (active)"
                } else {
                    ""
                };
                println!(
                    "{}  {}  {}  role={}{marker}",
                    human.member.id, handle, human.member.display_name, human.role
                );
            }
            Ok(())
        }
        "info" => {
            let target = args.first().map(String::as_str);
            let summary = match target {
                Some(handle) if !handle.starts_with('-') => db.member_summary_by_handle(handle)?,
                _ => {
                    let id = db.active_human_id()?;
                    db.member_summary(id)?
                }
            };
            println!("ID: {}", summary.member.id);
            println!("Name: {}", summary.member.display_name);
            println!("Kind: {}", summary.kind);
            println!("Role: {}", summary.role);
            if let Some(handle) = summary.handle {
                println!("Handle: @{handle}");
            }
            if !summary.description.is_empty() {
                println!("Description: {}", summary.description);
            }
            if summary.archived {
                println!("Status: archived");
            }
            Ok(())
        }
        "create" => {
            let options = parse_options(args, &["--handle", "--name", "--role", "--description"])?;
            let handle = options
                .get("--handle")
                .copied()
                .ok_or("Pass --handle HANDLE.")?;
            let name = options.get("--name").copied().ok_or("Pass --name NAME.")?;
            let role = options.get("--role").copied().unwrap_or("member");
            let description = options.get("--description").copied().unwrap_or_default();
            let id = db.register_human(handle, name, description, role)?;
            println!(
                "Created human account {id} (@{}, {}, role={role}).",
                handle.trim_start_matches('@'),
                name.trim()
            );
            Ok(())
        }
        "switch" => {
            let handle = args
                .first()
                .map(String::as_str)
                .ok_or("Pass a human @HANDLE to switch to.")?;
            let member = db.human_member(handle)?;
            db.set_active_human(member.id)?;
            println!(
                "Switched active human account to {} (id={}).",
                member.display_name, member.id
            );
            Ok(())
        }
        "archive" => {
            let handle = args
                .first()
                .map(String::as_str)
                .ok_or("Pass a human @HANDLE to archive.")?;
            let target = db.human_member(handle)?;
            let actor = db.active_human_id()?;
            db.archive_human(actor, target.id)?;
            println!("Archived human account {}.", target.display_name);
            Ok(())
        }
        _ => Err("Unknown user command. Use: raft user list|info|create|switch|archive".into()),
    }
}

pub(super) fn run_knowledge(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    match action {
        "list" => {
            for topic in knowledge::list_topics() {
                println!("{}  {} — {}", topic.slug, topic.title, topic.summary);
            }
            Ok(())
        }
        "get" => {
            let slug = args
                .first()
                .ok_or("Pass a topic slug (run `raft knowledge list`).")?;
            let topic = knowledge::get_topic(slug).ok_or_else(|| {
                format!("Unknown knowledge topic {slug:?}. Run `raft knowledge list`.")
            })?;
            println!("# {}\n\n{}", topic.title, topic.body);
            Ok(())
        }
        "search" => {
            let (positional, rest) = match args.split_first() {
                Some((first, rest)) if !first.starts_with('-') => (Some(first.as_str()), rest),
                _ => (None, args),
            };
            let options = parse_options(rest, &["--query"])?;
            let query = positional
                .or_else(|| options.get("--query").copied())
                .unwrap_or_default();
            let hits = knowledge::search_topics(query);
            if hits.is_empty() {
                println!("No matching knowledge topics.");
                return Ok(());
            }
            for topic in hits {
                println!("{}  {} — {}", topic.slug, topic.title, topic.summary);
            }
            Ok(())
        }
        _ => Err("Unknown knowledge command. Use: raft knowledge list|get|search".into()),
    }
}

pub(super) fn run_focus(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = open_cli_workspace()?;
    match action {
        "show" => {
            let options = parse_options(args, &["--as-agent", "--as-user"])?;
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            match db.focus_target(member)? {
                Some((target, note, updated)) => {
                    println!("Focus: {target} (updated {updated})");
                    if !note.is_empty() {
                        println!("Note: {note}");
                    }
                }
                None => println!("No active focus."),
            }
            Ok(())
        }
        "set" => {
            let (positional, rest) = match args.split_first() {
                Some((first, rest)) if !first.starts_with('-') => (Some(first.as_str()), rest),
                _ => (None, args),
            };
            let options = parse_options(rest, &["--target", "--note", "--as-agent", "--as-user"])?;
            let target = positional
                .or_else(|| options.get("--target").copied())
                .ok_or("Pass a focus target such as '#general' or '#general:#1'.")?;
            let note = options.get("--note").copied().unwrap_or_default();
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            db.set_focus_target(member, target, note)?;
            println!("Focus set to {target}.");
            Ok(())
        }
        "clear" => {
            let options = parse_options(args, &["--as-agent", "--as-user"])?;
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            db.clear_focus_target(member)?;
            println!("Cleared focus.");
            Ok(())
        }
        _ => Err("Unknown focus command. Use: raft focus show|set|clear".into()),
    }
}

pub(super) fn run_mention(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    if action != "list" {
        return Err("Unknown mention command. Use: raft mention list".into());
    }
    let options = parse_options(args, &["--limit", "--as-agent", "--as-user"])?;
    let limit = options
        .get("--limit")
        .map(|v| v.parse::<u32>())
        .transpose()?
        .unwrap_or(30);
    let db = open_cli_workspace()?;
    let member = resolve_identity(
        &db,
        options.get("--as-agent").copied(),
        options.get("--as-user").copied(),
    )?;
    let mentions = db.inbox_mentions(member, Some(limit))?;
    if mentions.is_empty() {
        println!("No mentions.");
        return Ok(());
    }
    for m in mentions {
        let marker = if m.unread { "[unread]" } else { "[read]" };
        println!(
            "{marker}  {}  {}\n  {}",
            m.author,
            m.channel_id,
            m.body.lines().next().unwrap_or_default()
        );
    }
    Ok(())
}

pub(super) fn run_context(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = open_cli_workspace()?;
    match action {
        "search" => {
            let options = parse_options(args, &["--query", "--limit", "--as-agent", "--as-user"])?;
            let query = options
                .get("--query")
                .copied()
                .ok_or("Pass --query TEXT.")?;
            let limit = options
                .get("--limit")
                .map(|v| v.parse::<u32>())
                .transpose()?
                .unwrap_or(20);
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            let dates = SearchDates::default();
            let msg_page = db.search_messages_filtered(&MessageSearch {
                member,
                query,
                channel: None,
                thread: None,
                sender: None,
                sort: SearchSort::Relevant,
                limit,
                dates: &dates,
                offset: 0,
                cursor: None,
            })?;
            println!("Messages ({})", msg_page.hits.len());
            for hit in msg_page.hits {
                println!(
                    "  msg={}  channel={}  {}",
                    hit.id,
                    hit.channel_id,
                    hit.body.lines().next().unwrap_or_default()
                );
            }
            let needle = query.to_ascii_lowercase();
            let tasks: Vec<_> = db
                .tasks_as(member, None)?
                .into_iter()
                .filter(|t| {
                    t.title.to_ascii_lowercase().contains(&needle)
                        || t.description.to_ascii_lowercase().contains(&needle)
                })
                .take(limit as usize)
                .collect();
            println!("Tasks ({})", tasks.len());
            for task in tasks {
                println!("  #{} [{}] {}", task.id, task.status, task.title);
            }
            let artifacts: Vec<_> = db
                .artifacts(member, None)?
                .into_iter()
                .filter(|a| {
                    a.title.to_ascii_lowercase().contains(&needle)
                        || a.description.to_ascii_lowercase().contains(&needle)
                })
                .take(limit as usize)
                .collect();
            println!("Artifacts ({})", artifacts.len());
            for art in artifacts {
                println!("  artifact:{} v{}  {}", art.id, art.latest, art.title);
            }
            Ok(())
        }
        "read" => {
            let options = parse_options(args, &["--target", "--limit", "--as-agent", "--as-user"])?;
            let target = options
                .get("--target")
                .copied()
                .ok_or("Pass --target TARGET.")?;
            let limit = options
                .get("--limit")
                .map(|v| v.parse::<i64>())
                .transpose()?
                .unwrap_or(20);
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            if let Some(reference) = ArtifactReference::parse(target) {
                let art = db.artifact(member, reference.id)?;
                let rev = reference.revision.unwrap_or(art.latest);
                let files = db.artifact_files(member, art.id, rev)?;
                println!("artifact:{} v{}  {}", art.id, rev, art.title);
                for file in files {
                    println!("  {} ({} bytes)", file.path, file.size);
                }
                return Ok(());
            }
            let channels = visible_channels(&db, member)?;
            if let Some((scope, task_id_str)) = target.rsplit_once(":#") {
                let (channel, _) = resolve_target(&channels, scope)?;
                let task_id: i64 = task_id_str.parse()?;
                let task = db
                    .tasks_as(member, Some(channel.id))?
                    .into_iter()
                    .find(|t| t.id == task_id)
                    .ok_or("Task not found.")?;
                println!(
                    "{}:#{}  [{}]  {}",
                    channel.reference(),
                    task.id,
                    task.status,
                    task.title
                );
                if !task.description.is_empty() {
                    println!("{}", task.description);
                }
                for comment in db.task_comments(channel.id, task.id)? {
                    println!(
                        "  comment {}  {}: {}",
                        comment.id, comment.author, comment.body
                    );
                }
                return Ok(());
            }
            let (channel, parent) = resolve_target(&channels, target)?;
            let messages =
                db.read_history_as(member, channel.id, parent, HistorySlice::Latest, limit)?;
            for msg in messages {
                println!(
                    "{}  {}  {}\n{}",
                    msg.id, msg.time, msg.author.display_name, msg.body
                );
            }
            Ok(())
        }
        _ => Err("Unknown context command. Use: raft context search|read".into()),
    }
}

pub(super) fn run_message_extra(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = open_cli_workspace()?;
    match action {
        "edit" => {
            let options =
                parse_options(args, &["--message-id", "--text", "--as-agent", "--as-user"])?;
            let id: i64 = options
                .get("--message-id")
                .copied()
                .ok_or("Pass --message-id ID.")?
                .parse()?;
            let body = read_text(options.get("--text").copied())?;
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            let (channel, _, message) = db
                .resolve_message(member, id)?
                .ok_or("Message not found.")?;
            if !db.edit_message_as(member, channel, id, &message.body, &body)? {
                return Err(
                    "Could not edit that message (check authorship or channel status).".into(),
                );
            }
            println!("Edited message {id}.");
            Ok(())
        }
        "delete" => {
            let options = parse_options(args, &["--message-id", "--as-agent", "--as-user"])?;
            let id: i64 = options
                .get("--message-id")
                .copied()
                .ok_or("Pass --message-id ID.")?
                .parse()?;
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            let (channel, _, _) = db
                .resolve_message(member, id)?
                .ok_or("Message not found.")?;
            if !db.delete_message_as(member, channel, id)? {
                return Err("Could not delete that message.".into());
            }
            println!("Deleted message {id}.");
            Ok(())
        }
        "save" | "unsave" => {
            let options = parse_options(args, &["--message-id", "--as-agent"])?;
            let id: i64 = options
                .get("--message-id")
                .copied()
                .ok_or("Pass --message-id ID.")?
                .parse()?;
            let saved = action == "save";
            db.set_message_saved(id, saved)?;
            println!("{} message {id}.", if saved { "Saved" } else { "Unsaved" });
            Ok(())
        }
        "forward" => {
            let options =
                parse_options(args, &["--message-id", "--target", "--note", "--as-agent"])?;
            let id: i64 = options
                .get("--message-id")
                .copied()
                .ok_or("Pass --message-id ID.")?
                .parse()?;
            let target = options
                .get("--target")
                .copied()
                .ok_or("Pass --target TARGET.")?;
            let note = options.get("--note").copied().unwrap_or_default();
            let member = resolve_author(&db, options.get("--as-agent").copied())?;
            let channels = visible_channels(&db, member)?;
            let (dest, _) = resolve_target(&channels, target)?;
            let (src_channel, _, _) = db
                .resolve_message(member, id)?
                .ok_or("Source message not found.")?;
            let forwarded = db.forward_message(src_channel, id, dest.id, note)?;
            println!(
                "Forwarded message {id} to {} as msg={forwarded}.",
                dest.reference()
            );
            Ok(())
        }
        "check" => {
            let options = parse_options(args, &["--as-agent", "--as-user"])?;
            let member = resolve_identity(
                &db,
                options.get("--as-agent").copied(),
                options.get("--as-user").copied(),
            )?;
            let unread = db.unread_conversations(member)?;
            if unread.is_empty() {
                println!("No unread messages.");
                return Ok(());
            }
            let channels = visible_channels(&db, member)?;
            for item in unread {
                let Some(ch) = channels.iter().find(|c| c.id == item.channel_id) else {
                    continue;
                };
                let label = match item.parent_id {
                    Some(root) => format!("{}:{root}", ch.reference()),
                    None => ch.reference(),
                };
                let after = db.read_position(member, item.channel_id, item.parent_id)?;
                let msgs = db.read_history_as(
                    member,
                    item.channel_id,
                    item.parent_id,
                    HistorySlice::UnreadAfter(after),
                    20,
                )?;
                println!("== {label} ({} unread) ==", msgs.len());
                for msg in &msgs {
                    println!("  {}  {}: {}", msg.id, msg.author.display_name, msg.body);
                }
                if let Some(last) = msgs.last() {
                    db.mark_read(member, item.channel_id, item.parent_id, last.id)?;
                }
            }
            Ok(())
        }
        _ => Err("Unknown message command.".into()),
    }
}

pub(super) fn run_task_convert(args: &[String]) -> Result<(), Box<dyn Error>> {
    let options = parse_options(
        args,
        &[
            "--target",
            "--message-id",
            "--title",
            "--as-agent",
            "--as-user",
        ],
    )?;
    let target = options
        .get("--target")
        .copied()
        .ok_or("Pass --target '#channel'.")?;
    let message_id: i64 = options
        .get("--message-id")
        .copied()
        .ok_or("Pass --message-id ID.")?
        .parse()?;
    let db = open_cli_workspace()?;
    let member = resolve_identity(
        &db,
        options.get("--as-agent").copied(),
        options.get("--as-user").copied(),
    )?;
    let channels = visible_channels(&db, member)?;
    let (channel, parent) = resolve_target(&channels, target)?;
    if parent.is_some() {
        return Err("Convert tasks from a channel message, not a thread.".into());
    }
    let (_, _, message) = db
        .resolve_message(member, message_id)?
        .ok_or("Source message not found.")?;
    let title = options
        .get("--title")
        .copied()
        .unwrap_or_else(|| message.body.lines().next().unwrap_or("Task"));
    let task_id = db.create_task_from_message_as(channel.id, message_id, title, member)?;
    println!(
        "Converted msg={message_id} into {}:#{task_id}.",
        channel.reference()
    );
    Ok(())
}

pub(super) fn run_agent_extra(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    match action {
        "runtimes" => {
            let options = parse_options(args, &["--installed", "--json"])?;
            let installed_only = options.contains_key("--installed");
            let mut items = oar::discover_installations();
            if installed_only {
                items.retain(|i| i.installed);
            }
            if options.contains_key("--json") {
                println!("{}", serde_json::to_string_pretty(&items)?);
                return Ok(());
            }
            for item in items {
                let status = item.executable.as_deref().unwrap_or("not detected");
                println!("{:<12}  {:<18}  {}", item.id, item.display_name, status);
            }
            Ok(())
        }
        "configure" => {
            let options = parse_options(
                args,
                &[
                    "--handle",
                    "--runtime",
                    "--program",
                    "--model",
                    "--cwd",
                    "--args",
                    "--wake-on",
                ],
            )?;
            let handle = options
                .get("--handle")
                .copied()
                .ok_or("Pass --handle HANDLE.")?
                .trim_start_matches('@');
            let runtime_kind = options.get("--runtime").copied().unwrap_or("custom");
            if oar::lookup(runtime_kind).is_none() {
                return Err(format!(
                    "Unknown OAR runtime preset {runtime_kind:?}. Run `raft agent runtimes`."
                )
                .into());
            }
            let program = match options.get("--program").copied() {
                Some(path) => path.to_owned(),
                None => oar::discover_installations()
                    .into_iter()
                    .find(|i| i.id == runtime_kind)
                    .and_then(|i| i.executable)
                    .or_else(|| {
                        oar::lookup(runtime_kind)
                            .and_then(|s| s.executables.first().copied())
                            .map(str::to_owned)
                    })
                    .ok_or("Pass --program PATH for a custom runtime.")?,
            };
            let db = open_cli_workspace()?;
            let agent = db.agent_member(handle)?;
            let mut config = db.agent_runtime_config(agent.id)?.unwrap_or_default();
            config.runtime_kind = runtime_kind.to_owned();
            config.program = program;
            if let Some(model) = options.get("--model").copied() {
                config.model = model.to_owned();
            }
            if let Some(cwd) = options.get("--cwd").copied() {
                config.directory = cwd.to_owned();
            }
            if let Some(extra) = options.get("--args").copied() {
                config.arguments = extra.replace("\\n", "\n");
            }
            if let Some(wakes) = options.get("--wake-on").copied() {
                let list: Vec<_> = wakes
                    .split(',')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect();
                config.wake_on_direct = list.iter().any(|s| s == "direct" || s == "all");
                config.wake_on_mention = list.iter().any(|s| s == "mention" || s == "all");
                config.wake_on_assignment = list.iter().any(|s| s == "assignment" || s == "all");
                config.wake_on_thread_reply = list.iter().any(|s| s == "thread" || s == "all");
                config.wake_on_task_comment =
                    list.iter().any(|s| s == "task_comment" || s == "all");
                config.wake_on_reminder = list.iter().any(|s| s == "reminder" || s == "all");
                config.wake_on_artifact = list.iter().any(|s| s == "artifact" || s == "all");
            }
            db.save_agent_runtime(agent.id, &config)?;
            println!(
                "Configured @{} with OAR runtime '{}' (program={}).",
                handle, config.runtime_kind, config.program
            );
            Ok(())
        }
        _ => Err("Unknown agent command.".into()),
    }
}

pub(super) fn resolve_identity(
    db: &raft_rune::workspace::Workspace,
    as_agent: Option<&str>,
    as_user: Option<&str>,
) -> Result<i64, Box<dyn Error>> {
    if as_agent.is_some() && as_user.is_some() {
        return Err("Pass --as-agent or --as-user, not both.".into());
    }
    if let Some(user) = as_user {
        return Ok(db.human_member(user)?.id);
    }
    if as_agent.is_some() || std::env::var_os("RAFT_AGENT").is_some() {
        return resolve_author(db, as_agent);
    }
    if let Ok(user_env) = std::env::var("RAFT_USER")
        && !user_env.trim().is_empty()
    {
        return Ok(db.human_member(&user_env)?.id);
    }
    Ok(db.active_human_id()?)
}
