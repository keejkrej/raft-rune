use std::error::Error;

use super::{
    artifact, open_cli_workspace, parse_options, resolve_author, resolve_target, visible_channels,
};

pub(super) fn run(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let allowed: &[&str] = match action {
        "create" => &["--name", "--description", "--private", "--as-agent"],
        "info" | "archive" | "unarchive" | "delete" | "members" | "join" | "leave" => {
            &["--target", "--as-agent"]
        }
        "add-member" | "remove-member" => {
            &["--target", "--agent", "--user", "--member", "--as-agent"]
        }
        "set-role" => &[
            "--target",
            "--agent",
            "--user",
            "--member",
            "--role",
            "--as-agent",
        ],
        "update" => &[
            "--target",
            "--name",
            "--description",
            "--announcement",
            "--no-announcement",
            "--private",
            "--public",
            "--as-agent",
        ],
        _ => return Err("Unknown channel command. Run raft --help.".into()),
    };
    let (positional, args) = match args.split_first() {
        Some((target, rest)) if action != "create" && !target.starts_with('-') => {
            (Some(target.as_str()), rest)
        }
        _ => (None, args),
    };
    let options = parse_options(args, allowed)?;
    let option = |key| options.get(key).copied();
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    if action == "create" {
        let name = option("--name").ok_or("Pass --name NAME.")?;
        db.create_channel_with_visibility(
            member,
            name,
            option("--description").unwrap_or_default(),
            options.contains_key("--private"),
        )?;
        println!("Created #{}.", name.trim());
        return Ok(());
    }

    let target = match (positional, option("--target")) {
        (Some(target), None) | (None, Some(target)) => target,
        (Some(_), Some(_)) => return Err("Pass the channel once.".into()),
        (None, None) => return Err("Pass a channel such as '#general'.".into()),
    };
    let channels = visible_channels(&db, member)?;
    let (channel, thread) = resolve_target(&channels, target)?;
    if thread.is_some() || (channel.direct_handle.is_some() && action != "members") {
        return Err("Choose a channel for this command.".into());
    }
    match action {
        "info" => {
            println!("{}", channel.reference());
            let membership = if db.member_can_write_channel(member, channel.id)? {
                "joined"
            } else {
                "not joined"
            };
            println!("Membership: {membership}");
            println!(
                "Visibility: {}",
                if channel.private { "private" } else { "public" }
            );
            println!(
                "Status: {}",
                if channel.archived {
                    "archived"
                } else {
                    "active"
                }
            );
            if !channel.description.is_empty() {
                println!("Description: {}", channel.description);
            }
            if let Some(announcement) = &channel.announcement {
                println!(
                    "Announcement: artifact:{} v{}  {}",
                    announcement.artifact, announcement.revision, announcement.title
                );
            }
        }
        "members" => {
            for participant in db
                .channel_members(member, channel.id)?
                .into_iter()
                .filter(|row| row.joined)
            {
                if let Some(handle) = participant.handle {
                    let role = if participant.admin {
                        "  channel role=admin"
                    } else {
                        ""
                    };
                    println!("@{handle}  {}{role}", participant.name);
                } else {
                    println!("{}", participant.name);
                }
            }
        }
        "join" => {
            db.join_public_channel(channel.id, member)?;
            println!("Joined {}.", channel.reference());
        }
        "leave" => {
            db.set_channel_member(member, channel.id, member, false)?;
            println!("Left {}.", channel.reference());
        }
        "set-role" => {
            let handle = option("--agent")
                .or_else(|| option("--user"))
                .or_else(|| option("--member"))
                .ok_or("Pass --agent @HANDLE or --user @HANDLE.")?
                .trim_start_matches('@');
            let role = option("--role").ok_or("Pass --role admin or --role member.")?;
            let admin = match role {
                "admin" => true,
                "member" => false,
                _ => return Err("Choose role admin or member.".into()),
            };
            let participant = db.member_summary_by_handle(handle)?.member;
            db.set_channel_role(member, channel.id, participant.id, admin)?;
            println!("Set @{handle} to {role} in {}.", channel.reference());
        }
        "add-member" | "remove-member" => {
            let handle = option("--agent")
                .or_else(|| option("--user"))
                .or_else(|| option("--member"))
                .ok_or("Pass --agent @HANDLE or --user @HANDLE.")?
                .trim_start_matches('@');
            let participant = db.member_summary_by_handle(handle)?.member;
            let joined = action == "add-member";
            db.set_channel_member(member, channel.id, participant.id, joined)?;
            let action = if joined { "Added" } else { "Removed" };
            println!(
                "{action} @{handle} {} {}.",
                if joined { "to" } else { "from" },
                channel.reference()
            );
        }
        "delete" => {
            db.delete_channel(member, channel.id)?;
            println!("Deleted {}.", channel.reference());
        }
        "archive" | "unarchive" => {
            let archived = action == "archive";
            db.set_channel_archived_as(member, channel.id, archived)?;
            let verb = if archived { "Archived" } else { "Unarchived" };
            println!("{verb} {}.", channel.reference());
        }
        "update" => {
            let announcement = match (
                option("--announcement"),
                options.contains_key("--no-announcement"),
            ) {
                (Some(reference), false) => {
                    Some(Some(artifact::resolve_artifact(&db, member, reference)?.0))
                }
                (None, true) => Some(None),
                (None, false) => None,
                (Some(_), true) => {
                    return Err("Pass only one of --announcement or --no-announcement.".into());
                }
            };
            let name = option("--name");
            let description = option("--description");
            let private = match (
                options.contains_key("--private"),
                options.contains_key("--public"),
            ) {
                (true, false) => Some(true),
                (false, true) => Some(false),
                (false, false) => None,
                (true, true) => return Err("Choose --private or --public.".into()),
            };
            if name.is_none()
                && description.is_none()
                && announcement.is_none()
                && private.is_none()
            {
                return Err("Pass a channel field to update.".into());
            }
            db.update_channel_settings(
                member,
                channel.id,
                name,
                description,
                announcement
                    .as_ref()
                    .map(|change| change.as_ref().map(|artifact| artifact.id)),
                private,
            )?;
            let name = name.map_or(channel.name.as_str(), str::trim);
            match announcement {
                Some(Some(artifact)) => println!(
                    "#{name} announcement: artifact:{} v{}  {}",
                    artifact.id, artifact.latest, artifact.title
                ),
                Some(None) => println!("Cleared the announcement for #{name}."),
                None => println!("Updated #{name}."),
            }
        }
        _ => unreachable!("validated channel action"),
    }
    Ok(())
}
