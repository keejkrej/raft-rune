use std::{
    error::Error,
    path::{Path, PathBuf},
    time::Duration,
};

use raft_rune::server_interop::{RaftHttpServer, sync_pull};
use raft_rune::workspace::{WorkspaceAvatar, WorkspaceAvatarChange, import_hosted_workspace};
use raft_rune::workspace_directory::export_workspace;

use super::{open_cli_workspace, parse_options, resolve_author};

const PAGE_SIZE: usize = 50;

pub(super) fn run(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    if action == "serve" {
        let options = parse_options(args, &["--bind", "--token"])?;
        let bind = options.get("--bind").copied().unwrap_or("127.0.0.1:4080");
        let static_token = options.get("--token").copied().map(str::to_owned);
        let path = raft_rune::workspace_path();
        let _ = raft_rune::open_workspace(&path)?;
        let server = RaftHttpServer::start(path.clone(), bind, static_token)?;
        println!("Serving {} on {}", path.display(), server.base_url());
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    if action == "token" {
        let Some((sub, rest)) = args.split_first() else {
            return Err("Use: raft server token create|list|revoke".into());
        };
        let db = open_cli_workspace()?;
        match sub.as_str() {
            "create" => {
                let options = parse_options(rest, &["--name", "--as-agent"])?;
                let name = options.get("--name").copied().unwrap_or("default");
                let member = resolve_author(&db, options.get("--as-agent").copied())?;
                let (id, raw) = db.create_api_token(member, name)?;
                println!("Created token {id} ({name}):\n{raw}");
                return Ok(());
            }
            "list" => {
                for tok in db.list_api_tokens()? {
                    let status = if tok.revoked { "revoked" } else { "active" };
                    println!(
                        "{}  {}  {}  {}  {}",
                        tok.id, tok.name, tok.member_name, status, tok.created_at
                    );
                }
                return Ok(());
            }
            "revoke" => {
                let id: i64 = rest.first().ok_or("Pass a token ID to revoke.")?.parse()?;
                if db.revoke_api_token(id)? {
                    println!("Revoked token {id}.");
                } else {
                    return Err(format!("Active token {id} was not found.").into());
                }
                return Ok(());
            }
            _ => return Err("Use: raft server token create|list|revoke".into()),
        }
    }
    if action == "connect" {
        let options = parse_options(args, &["--url", "--token"])?;
        let url = options.get("--url").copied().ok_or("Pass --url URL.")?;
        let token = options.get("--token").copied().unwrap_or_default();
        let db = open_cli_workspace()?;
        db.save_remote_server(url, token)?;
        println!("Saved remote Raft server {url}.");
        return Ok(());
    }
    if action == "disconnect" {
        let db = open_cli_workspace()?;
        db.clear_remote_server()?;
        println!("Cleared remote Raft server connection.");
        return Ok(());
    }
    if action == "sync" {
        let options = parse_options(args, &["--url", "--token"])?;
        let db = open_cli_workspace()?;
        let saved = db.remote_server()?;
        let url = options
            .get("--url")
            .copied()
            .map(str::to_owned)
            .or_else(|| saved.as_ref().map(|cfg| cfg.url.clone()))
            .ok_or("Pass --url URL or configure one with `raft server connect`.")?;
        let token = options
            .get("--token")
            .copied()
            .map(str::to_owned)
            .or_else(|| saved.as_ref().map(|cfg| cfg.token.clone()))
            .filter(|t| !t.is_empty());
        let report = sync_pull(&db, &url, token.as_deref())?;
        println!(
            "Synced from {url}: {} channels created, {} messages imported, {} tasks imported.",
            report.channels_created, report.messages_imported, report.tasks_imported
        );
        return Ok(());
    }
    if action == "import" {
        let [flag, output, volumes @ ..] = args else {
            return Err("Use raft server import --out FILE ZIP [ZIP ...].".into());
        };
        if flag != "--out" || volumes.is_empty() {
            return Err("Use raft server import --out FILE ZIP [ZIP ...].".into());
        }
        if std::env::var_os("RAFT_AGENT").is_some() {
            return Err("Only the local workspace owner can import an archive.".into());
        }
        let volumes: Vec<_> = volumes.iter().map(PathBuf::from).collect();
        let report = import_hosted_workspace(&volumes, Path::new(output))?;
        println!(
            "Imported {} channels, {} messages, and {} attachments into {}.",
            report.channels,
            report.messages,
            report.attachments,
            report.path.display()
        );
        if report.missing_attachments > 0 {
            println!(
                "Attachment files unavailable in the export: {}.",
                report.missing_attachments
            );
        }
        return Ok(());
    }
    let allowed = match action {
        "info" => &[
            "--channels",
            "--agents",
            "--humans",
            "--full",
            "--offset",
            "--query",
            "--joined",
            "--archived",
            "--as-agent",
        ][..],
        "update" => &["--name", "--avatar-file", "--remove-avatar", "--as-agent"],
        "export" => &["--out", "--as-agent"],
        _ => return Err("Unknown server command. Run raft --help.".into()),
    };
    let options = parse_options(args, allowed)?;
    if action == "export" {
        if options.contains_key("--as-agent") || std::env::var_os("RAFT_AGENT").is_some() {
            return Err("Only the local workspace owner can export it.".into());
        }
        let destination = options
            .get("--out")
            .ok_or("Pass --out with a new SQLite filename.")?;
        let path = export_workspace(&raft_rune::workspace_path(), Path::new(destination))?;
        println!("Export saved to {}", path.display());
        return Ok(());
    }
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, options.get("--as-agent").copied())?;
    let local = db.local_member()?;
    if action == "update" {
        if member != local.id {
            return Err("Only the local workspace owner can update its profile.".into());
        }
        let name = options.get("--name").copied();
        let path = options.get("--avatar-file");
        let remove = options.contains_key("--remove-avatar");
        if path.is_some() && remove {
            return Err("Choose --avatar-file or --remove-avatar.".into());
        }
        if name.is_none() && path.is_none() && !remove {
            return Err("Provide --name, --avatar-file, or --remove-avatar.".into());
        }
        let avatar = path
            .map(|path| WorkspaceAvatar::read(Path::new(path)))
            .transpose()?;
        let change = match &avatar {
            Some(avatar) => WorkspaceAvatarChange::Replace(avatar),
            None if remove => WorkspaceAvatarChange::Remove,
            None => WorkspaceAvatarChange::Keep,
        };
        db.update_workspace_profile(member, name, change)?;
        println!("Updated workspace profile.");
        return Ok(());
    }

    let full = options.contains_key("--full");
    let offset = options
        .get("--offset")
        .map_or(Ok(0), |offset| offset.parse::<usize>())?;
    let profile = db.workspace_profile()?;
    let channels: Vec<_> = db
        .channels_as(member)?
        .into_iter()
        .filter(|channel| channel.direct_handle.is_none())
        .collect();
    let agents = db.agent_identities()?;
    let humans = db.human_accounts()?;
    let archived = channels.iter().filter(|channel| channel.archived).count();
    println!("{}", profile.name);
    println!("id={}", db.artifact_workspace_id()?);
    println!(
        "channels={} archived={archived} agents={} humans={} avatar={}",
        channels.len() - archived,
        agents.len(),
        humans.len(),
        if profile.avatar.is_some() {
            "yes"
        } else {
            "no"
        }
    );

    let query = options
        .get("--query")
        .copied()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let matches_query = |name: &str| name.to_lowercase().contains(&query);
    if full
        || options.contains_key("--channels")
        || options.contains_key("--joined")
        || options.contains_key("--archived")
    {
        let mut names = Vec::new();
        let archived_only = options.contains_key("--archived");
        for channel in channels {
            if (archived_only && !channel.archived || !archived_only && !full && channel.archived)
                || !matches_query(&channel.name)
                || options.contains_key("--joined")
                    && !db.member_can_write_channel(member, channel.id)?
            {
                continue;
            }
            let archived = if channel.archived { " archived" } else { "" };
            let private = if channel.private { " private" } else { "" };
            names.push(format!("{}{}{}", channel.reference(), archived, private));
        }
        print_list("Channels", names, full, offset);
    }
    if full || options.contains_key("--agents") {
        let agents = agents
            .into_iter()
            .filter(|agent| {
                agent
                    .handle
                    .contains(query.strip_prefix('@').unwrap_or(&query))
                    || matches_query(&agent.member.display_name)
            })
            .map(|agent| format!("@{}  {}", agent.handle, agent.member.display_name))
            .collect();
        print_list("Agents", agents, full, offset);
    }
    if full || options.contains_key("--humans") {
        let humans = humans
            .into_iter()
            .filter(|human| {
                matches_query(&human.member.display_name)
                    || human
                        .handle
                        .as_deref()
                        .is_some_and(|h| h.contains(query.strip_prefix('@').unwrap_or(&query)))
            })
            .map(|human| match human.handle {
                Some(handle) => format!("@{handle}  {}", human.member.display_name),
                None => human.member.display_name,
            })
            .collect();
        print_list("Humans", humans, full, offset);
    }
    Ok(())
}

fn print_list(heading: &str, entries: Vec<String>, full: bool, offset: usize) {
    println!("{heading}");
    let size = if full { entries.len() } else { PAGE_SIZE };
    let mut entries = entries.into_iter().skip(offset);
    for entry in entries.by_ref().take(size) {
        println!("{entry}");
    }
    if entries.next().is_some() {
        println!("More: --offset {}", offset + size);
    }
}
