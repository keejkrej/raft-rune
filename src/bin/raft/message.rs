use std::error::Error;

use raft_rune::{
    references::Reference,
    workspace::{HistorySlice, Message},
};

use super::{open_cli_workspace, parse_options, resolve_author, resolve_target};

pub(super) fn resolve(args: &[String]) -> Result<(), Box<dyn Error>> {
    let Some((reference, args)) = args.split_first() else {
        return Err("Pass a message ID or a copied message reference.".into());
    };
    let options = parse_options(args, &["--as-agent", "--forwarded"])?;
    let reference = reference.trim();
    let forwarded = options
        .get("--forwarded")
        .map(|number| parse_id(number))
        .transpose()?;
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, options.get("--as-agent").copied())?;
    let id = match parse_id(reference) {
        Ok(id) => id,
        Err(_) => {
            let Some(Reference::Message(_, id)) = db.resolve_pasted_reference(member, reference)?
            else {
                return Err(
                    "That message reference is unavailable in the active workspace.".into(),
                );
            };
            id
        }
    };
    let channels = db.channels_as(member)?;
    let missing = || format!("Message {id} was not found.");
    let (channel, parent, message) = db.resolve_message(member, id)?.ok_or_else(missing)?;
    let current = channels
        .iter()
        .find(|row| row.id == channel)
        .ok_or_else(missing)?;
    let target = parent.map_or_else(
        || current.reference(),
        |root| format!("{}:{root}", current.reference()),
    );
    let content = match forwarded {
        Some(1) => message
            .forwarded_snapshot
            .as_deref()
            .ok_or("This message has no stored forwarded snapshot.")?,
        Some(_) => {
            return Err(
                "A local forward has at most one forwarded message. Use --forwarded 1.".into(),
            );
        }
        None => &message.body,
    };
    println!("{target} msg={id}");
    print_message(&message, content);
    Ok(())
}

pub(super) fn read(args: &[String]) -> Result<(), Box<dyn Error>> {
    let options = parse_options(
        args,
        &[
            "--target",
            "--channel",
            "--limit",
            "--id",
            "--before",
            "--after",
            "--around",
            "--unread",
            "--as-agent",
        ],
    )?;
    let option = |key| options.get(key).copied();
    let target = match (option("--target"), option("--channel")) {
        (Some(target), None) | (None, Some(target)) => target,
        (Some(_), Some(_)) => return Err("Choose --target or --channel.".into()),
        (None, None) => {
            return Err("Pass --target with a channel, thread, or direct conversation.".into());
        }
    };
    let modes = ["--id", "--before", "--after", "--around", "--unread"];
    if modes
        .iter()
        .filter(|flag| options.contains_key(**flag))
        .count()
        > 1
    {
        return Err("Choose one of --id, --before, --after, --around, or --unread.".into());
    }
    if options.contains_key("--id") && options.contains_key("--limit") {
        return Err("Choose --id or --limit.".into());
    }
    let limit = option("--limit").map_or(Ok(30), str::parse::<i64>)?;
    if limit < 1 {
        return Err("--limit must be positive.".into());
    }

    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    let channels = db.channels_as(member)?;
    let (channel, parent) = resolve_target(&channels, target)?;
    if let Some(root) = parent
        && db
            .read_history_as(member, channel.id, None, HistorySlice::Exact(root), 1)?
            .is_empty()
    {
        return Err(format!("Thread {root} does not exist in {}.", channel.reference()).into());
    }

    if let Some(id) = option("--around") {
        let id = parse_id(id)?;
        for message in db
            .read_around_message(member, channel.id, parent, id, limit)
            .map_err(|error| {
                if matches!(error, rusqlite::Error::QueryReturnedNoRows) {
                    format!("Message {id} does not exist in this conversation.").into()
                } else {
                    Box::<dyn Error>::from(error)
                }
            })?
        {
            print_message(&message, &message.body);
        }
        return Ok(());
    }
    let slice = if let Some(id) = option("--id") {
        HistorySlice::Exact(parse_id(id)?)
    } else if let Some(id) = option("--before") {
        HistorySlice::Before(parse_id(id)?)
    } else if let Some(id) = option("--after") {
        let id = id.trim().parse::<i64>()?;
        if id < 0 {
            return Err("--after requires a message ID or 0.".into());
        }
        HistorySlice::After(id)
    } else if options.contains_key("--unread") {
        HistorySlice::UnreadAfter(db.read_position(member, channel.id, parent)?)
    } else {
        HistorySlice::Latest
    };
    let paged = matches!(
        slice,
        HistorySlice::Before(_) | HistorySlice::After(_) | HistorySlice::UnreadAfter(_)
    );
    let fetch = if paged {
        limit.saturating_add(1)
    } else {
        limit
    };
    let mut shown = db.read_history_as(member, channel.id, parent, slice, fetch)?;
    let more = i64::try_from(shown.len()).unwrap_or(i64::MAX) > limit;
    if more {
        if matches!(slice, HistorySlice::Before(_)) {
            shown.remove(0);
        } else {
            shown.pop();
        }
    }
    if let HistorySlice::Exact(id) = slice
        && shown.first().is_none_or(|message| message.deleted)
    {
        return Err(format!("Message {id} does not exist in this conversation.").into());
    }
    if matches!(
        slice,
        HistorySlice::Latest | HistorySlice::Exact(_) | HistorySlice::UnreadAfter(_)
    ) {
        db.mark_read(
            member,
            channel.id,
            parent,
            shown.last().map_or(0, |message| message.id),
        )?;
    }
    for message in &shown {
        print_message(message, &message.body);
    }
    if more {
        if matches!(slice, HistorySlice::Before(_)) {
            println!("Older: --before {}", shown[0].id);
        } else if matches!(slice, HistorySlice::UnreadAfter(_)) {
            println!("Newer: --unread");
        } else {
            println!("Newer: --after {}", shown.last().unwrap().id);
        }
    }
    Ok(())
}

fn parse_id(id: &str) -> Result<i64, Box<dyn Error>> {
    id.trim()
        .parse::<i64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("Invalid message ID {id:?}.").into())
}

fn print_message(message: &Message, content: &str) {
    println!(
        "{}  {}  {}\n{content}",
        message.id, message.time, message.author.display_name
    );
    for file in &message.attachments {
        println!("  Attachment {}  {}", file.id, file.name);
    }
    for reaction in &message.reactions {
        let (emoji, _) = reaction.display();
        let names = reaction.attribution();
        println!("  {emoji}  {names}");
    }
}
