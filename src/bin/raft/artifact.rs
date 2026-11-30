#[path = "artifact/discussion.rs"]
mod discussion;

use std::{
    error::Error,
    io::{self, Write},
    path::Path,
};

use raft_rune::{
    artifacts::{
        Artifact, ArtifactCheckout, ArtifactDiscussionHold, ArtifactFeedbackHold,
        ArtifactPublication, ArtifactPublishOutcome, ArtifactReference, ArtifactTarget,
        PublishedArtifact, checkout, lock_checkout, read_artifact_dir, read_checkout,
        write_checkout,
    },
    save_attachment_to,
    workspace::{Channel, MentionTarget, Workspace},
};

use super::{open_cli_workspace, parse_options, resolve_author, resolve_target, visible_channels};

pub(super) fn run(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    if action == "push" {
        return push(args);
    }
    if matches!(
        action,
        "comment" | "comments" | "resolve" | "reopen" | "review"
    ) {
        return discussion::run(action, args);
    }
    let (artifact, args) = take_positional(args);
    let (file, args) = if action == "download" {
        take_positional(args)
    } else {
        (None, args)
    };
    let allowed = match action {
        "list" => &["--target", "--query", "--cursor", "--limit", "--as-agent"][..],
        "move" => &["--artifact", "--to", "--rev", "--as-agent"],
        "delete" => &["--artifact", "--rev", "--as-agent"],
        "save" => &["--as-agent"],
        "read" => &["--artifact", "--rev", "--files", "--as-agent"],
        "backlinks" => &["--artifact", "--rev", "--limit", "--as-agent"],
        "follow" | "unfollow" => &["--artifact", "--as-agent"],
        "settle" | "unsettle" => &["--artifact", "--rev", "--as-agent"],
        "download" => &[
            "--artifact",
            "--path",
            "--image",
            "--output",
            "--rev",
            "--as-agent",
        ],
        "pull" => &["--artifact", "--dir", "--rev", "--as-agent"],
        _ => return Err("Unknown artifact command. Run raft --help.".into()),
    };
    let options = parse_options(args, allowed)?;
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, options.get("--as-agent").copied())?;
    let channels = visible_channels(&db, member)?;
    if action == "save" {
        let input = artifact
            .ok_or("Specify the attachment ID from raft message read or raft task read.")?;
        let attachment = super::parse_attachment_id(input.strip_prefix("id:").unwrap_or(input))?;
        let (id, created) = db.save_attachment_as_artifact(member, attachment)?;
        let action = if created { "Saved" } else { "Already saved" };
        print!("{action} as ");
        print_artifact(&db.artifact(member, id)?, &channels);
        return Ok(());
    }
    if action == "list" {
        if artifact.is_some() {
            return Err("Use --query or --target to filter artifacts.".into());
        }
        let channel = options
            .get("--target")
            .map(|target| resolve_target(&channels, target).map(|(channel, _)| channel.id))
            .transpose()?;
        let query = options
            .get("--query")
            .copied()
            .unwrap_or_default()
            .to_lowercase();
        let limit = options
            .get("--limit")
            .map(|limit| limit.parse::<usize>())
            .transpose()?
            .unwrap_or(20);
        if !(1..=50).contains(&limit) {
            return Err("Use an artifact list limit from 1 to 50.".into());
        }
        let offset = options
            .get("--cursor")
            .map(|cursor| cursor.parse::<usize>())
            .transpose()?
            .unwrap_or_default();
        let mut page = db
            .artifacts(member, channel)?
            .into_iter()
            .filter(|artifact| {
                let title = artifact.title.to_lowercase();
                query.split_whitespace().all(|word| title.contains(word))
            })
            .skip(offset);
        for artifact in page.by_ref().take(limit) {
            print_artifact(&artifact, &channels);
        }
        if page.next().is_some() {
            println!("More: --cursor {}", offset + limit);
        }
        return Ok(());
    }
    let reference = argument(artifact, options.get("--artifact").copied(), "an artifact")?;
    let (artifact, linked_revision) = resolve_artifact(&db, member, reference)?;
    let revision = select_revision(linked_revision, options.get("--rev").copied())?;
    let number = revision.unwrap_or(artifact.latest);
    match action {
        "backlinks" => {
            let limit = options
                .get("--limit")
                .map(|limit| limit.parse::<usize>())
                .transpose()?
                .unwrap_or(raft_rune::artifacts::ARTIFACT_BACKLINK_PAGE);
            let links = db.artifact_backlinks(
                member,
                ArtifactReference {
                    id: artifact.id,
                    revision,
                },
                limit,
            )?;
            for document in links.documents {
                let reference = ArtifactReference {
                    id: document.id,
                    revision: Some(document.latest),
                };
                println!("document  {reference}  {}", document.title);
            }
            for message in links.messages {
                let Some(channel) = channels
                    .iter()
                    .find(|channel| channel.id == message.channel)
                else {
                    continue;
                };
                let mut location = channel.reference();
                if let Some(thread) = message.parent {
                    location.push_str(&format!(":{thread}"));
                }
                println!(
                    "message  {location}  message-id={}  {}  {}",
                    message.id, message.author, message.excerpt
                );
            }
            if links.more_documents || links.more_messages {
                println!("More links are available. Increase --limit up to 1000.");
            }
        }
        "move" => {
            if options.get("--to").copied() != Some("server") {
                return Err("Pass --to server to share the artifact with the workspace.".into());
            }
            db.set_artifact_workspace_visibility(member, artifact.id, revision, true)?;
            print_artifact(&db.artifact(member, artifact.id)?, &channels);
        }
        "delete" => {
            db.delete_artifact(member, artifact.id, revision)?;
            println!("Deleted artifact:{}", artifact.id);
        }
        "settle" | "unsettle" => {
            db.set_artifact_settlement(member, artifact.id, revision, action == "settle")?;
            print_artifact(&db.artifact(member, artifact.id)?, &channels);
        }
        "follow" | "unfollow" => {
            db.set_artifact_follow(member, artifact.id, action == "follow")?;
            let status = if action == "follow" {
                "Following"
            } else {
                "Unfollowed"
            };
            println!("{status} artifact:{}", artifact.id);
        }
        "download" => {
            let output = options.get("--output").ok_or("Pass --output FILE.")?;
            if let Some(image) = options.get("--image") {
                if file.is_some() || options.contains_key("--path") || options.contains_key("--rev")
                {
                    return Err("Choose --image or a file path with an optional revision.".into());
                }
                let image = discussion::positive_id(image, "image=")?;
                let bytes = db.artifact_comment_image(member, artifact.id, image)?;
                save_attachment_to(Path::new(output), &bytes)?;
                println!("Saved image={image} from artifact:{}", artifact.id);
            } else {
                let file = argument(file, options.get("--path").copied(), "a file path")?;
                let bytes = db.artifact_file(member, artifact.id, number, file)?;
                save_attachment_to(Path::new(output), &bytes)?;
                println!("Saved {file} from artifact:{} v{number}", artifact.id);
            }
        }
        "pull" => {
            let fallback = format!("artifact-{}", artifact.id);
            let directory = Path::new(options.get("--dir").copied().unwrap_or(&fallback));
            checkout::pull(&db, member, artifact.id, number, directory)?;
            println!(
                "Pulled artifact:{} v{number} to {}",
                artifact.id,
                directory.display()
            );
        }
        "read" => {
            let versions = db.artifact_versions(member, artifact.id)?;
            let selected = versions
                .iter()
                .find(|version| version.number == number)
                .ok_or("Artifact revision not found.")?;
            print_artifact(&artifact, &channels);
            if let Some(settlement) = &artifact.settlement {
                println!(
                    "Settled revision: v{} by {}",
                    settlement.revision, settlement.author
                );
            }
            if !artifact.description.is_empty() {
                println!("{}", artifact.description);
            }
            if let Some((channel, source)) = db.artifact_attachment_source(member, artifact.id)?
                && let Some(channel) = channels.iter().find(|item| item.id == channel)
            {
                let home = channel.reference();
                match source {
                    MentionTarget::Message { id, parent } => {
                        let target = parent.map_or(home.clone(), |root| format!("{home}:{root}"));
                        println!("source={target}  message-id={id}");
                    }
                    MentionTarget::TaskComment { id, task } => {
                        println!("source={home}:#{task}  comment-id={id}")
                    }
                }
            }
            println!(
                "v{number}  entry={}  by {}",
                selected.entry, selected.author
            );
            if !selected.label.is_empty() {
                println!("Label: {}", selected.label);
            }
            if !selected.note.is_empty() {
                println!("Note: {}", selected.note);
            }
            let files = db.artifact_files(member, artifact.id, number)?;
            let limit = if options.contains_key("--files") {
                files.len()
            } else {
                12
            };
            for file in files.iter().take(limit) {
                println!("{}  {} bytes", file.path, file.size);
            }
            if files.len() > limit {
                println!(
                    "{} more files. Use --files to list all.",
                    files.len() - limit
                );
            }
            if number == artifact.latest
                && let Some(changes) = db.unread_artifact_changes(member, artifact.id, number)?
            {
                show_changes(&db, member, &changes, io::stdout().lock(), Some(number))?;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn push(args: &[String]) -> Result<(), Box<dyn Error>> {
    let (dir, mut args) = take_positional(args);
    let allowed = [
        "--dir",
        "--target",
        "--artifact",
        "--base",
        "--title",
        "--description",
        "--entry",
        "--note",
        "--label",
        "--include-hidden",
        "--as-agent",
    ];
    let mut flags = Vec::with_capacity(args.len());
    let mut delete = Vec::new();
    let mut announce = false;
    while let Some((flag, rest)) = args.split_first() {
        if flag == "--announcement" {
            if std::mem::replace(&mut announce, true) {
                return Err("Duplicate option --announcement.".into());
            }
            args = rest;
        } else if flag == "--include-hidden" {
            flags.push(flag.clone());
            args = rest;
        } else {
            if !allowed.contains(&flag.as_str()) && flag != "--delete" {
                return Err(format!("Unknown option {flag}.").into());
            }
            let (value, rest) = rest
                .split_first()
                .ok_or_else(|| format!("Missing value for {flag}."))?;
            if flag == "--delete" {
                delete.push(value.clone());
            } else {
                flags.extend([flag.clone(), value.clone()]);
            }
            args = rest;
        }
    }
    let options = parse_options(&flags, &allowed)?;
    let option = |flag| options.get(flag).copied();
    let directory = Path::new(argument(dir, option("--dir"), "a directory")?);
    let _lease = lock_checkout(directory)?;
    let checkout = read_checkout(directory)?;
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    let workspace = db.artifact_workspace_id()?;
    let target = match (option("--target"), option("--artifact"), option("--base"), checkout.as_ref()) {
        (None, None, None, Some(checkout)) if checkout.workspace == workspace => {
            ArtifactTarget::Revise { id: checkout.artifact, base: checkout.version }
        }
        (_, _, _, Some(_)) => return Err("This directory already has an artifact checkout. Use the original workspace and omit --target, --artifact, and --base.".into()),
        (Some(target), None, None, None) => {
            let channels = visible_channels(&db, member)?;
            let (channel, thread) = resolve_target(&channels, target)?;
            if thread.is_some() {
                return Err("Use a channel or direct conversation for --target.".into());
            }
            ArtifactTarget::Create(channel.id)
        }
        (None, Some(artifact), base, None) => {
            let (artifact, linked_revision) = resolve_artifact(&db, member, artifact)?;
            let base = select_revision(linked_revision, base)?.ok_or("Pass --base or include the base revision in the artifact link.")?;
            ArtifactTarget::Revise { id: artifact.id, base }
        }
        _ => return Err("Pass --target for a new artifact, or --artifact and --base to publish a revision.".into()),
    };
    let known = match target {
        ArtifactTarget::Create(_) => Vec::new(),
        ArtifactTarget::Revise { id, base } => db.artifact_files(member, id, base)?,
    };
    let files = read_artifact_dir(directory, options.contains_key("--include-hidden"), &known)?;
    if delete
        .iter()
        .any(|path| files.iter().any(|file| file.path == *path))
    {
        return Err("Remove the local copy of each --delete file before publishing.".into());
    }
    let publication = ArtifactPublication {
        target,
        title: option("--title"),
        description: option("--description"),
        entry: option("--entry"),
        note: option("--note").unwrap_or_default(),
        label: option("--label").unwrap_or_default(),
        files: &files,
        delete: &delete,
    };
    let PublishedArtifact {
        id: artifact,
        version,
        merged,
    } = if announce {
        let (id, version) = db.publish_announced_artifact(member, publication)?;
        PublishedArtifact {
            id,
            version,
            merged: false,
        }
    } else {
        match db.publish_artifact_with_merge(member, publication)? {
            ArtifactPublishOutcome::Published(result) => result,
            ArtifactPublishOutcome::FeedbackHeld(feedback) => {
                show_feedback(&db, member, &feedback, io::stderr().lock())?;
                return Err(feedback.summary().into());
            }
        }
    };
    println!("Published artifact:{artifact} v{version}");
    if announce {
        println!("Set as the channel announcement.");
    }
    let published = ArtifactCheckout {
        workspace,
        artifact,
        version,
    };
    let refreshed = if merged {
        println!("Merged changes from the newer revision.");
        checkout::refresh_merged_checkout(
            &db,
            member,
            directory,
            checkout.as_ref(),
            &published,
            &files,
        )
    } else {
        write_checkout(directory, &published).map_err(Into::into)
    };
    refreshed.map_err(|error| {
        io::Error::other(format!(
            "Artifact v{version} is in SQLite. Could not update the local checkout: {error}. Pull v{version} into another folder to recover."
        ))
    })?;
    Ok(())
}

fn show_feedback(
    db: &Workspace,
    member: i64,
    feedback: &ArtifactFeedbackHold,
    mut output: impl Write,
) -> Result<(), Box<dyn Error>> {
    if feedback.comments.is_empty() {
        return Ok(());
    }
    writeln!(output, "Unread artifact feedback")?;
    for comment in &feedback.comments {
        writeln!(
            output,
            "comment={} v{}  {}  {}",
            comment.id,
            comment.revision,
            comment.path.as_deref().unwrap_or("whole artifact"),
            comment.author,
        )?;
        if let Some(anchor) = &comment.lines {
            writeln!(
                output,
                "  {}={}",
                anchor.range.kind.name(true),
                anchor.range
            )?;
            for line in anchor.quote.lines() {
                writeln!(output, "  | {line}")?;
            }
        }
        if !comment.body.is_empty() {
            writeln!(output, "{}", comment.body)?;
        }
        for image in &comment.images {
            writeln!(
                output,
                "  image={}  {}  {} bytes",
                image.id, image.name, image.size
            )?;
        }
    }
    if feedback.more {
        writeln!(
            output,
            "More feedback is unread. Run raft artifact comments artifact:{} to see it.",
            feedback.artifact
        )?;
    }
    output.flush()?;
    db.mark_artifact_feedback_read(
        member,
        feedback.artifact,
        &feedback
            .comments
            .iter()
            .map(|comment| comment.id)
            .collect::<Vec<_>>(),
    )?;
    Ok(())
}

fn show_changes(
    db: &Workspace,
    member: i64,
    hold: &ArtifactDiscussionHold,
    mut output: impl Write,
    current_shown: Option<i64>,
) -> Result<(), Box<dyn Error>> {
    show_feedback(db, member, &hold.feedback, &mut output)?;
    let other_versions = hold
        .versions
        .iter()
        .filter(|version| Some(version.number) != current_shown);
    if other_versions.clone().next().is_some() {
        writeln!(output, "Unread artifact versions")?;
    }
    for version in other_versions {
        writeln!(
            output,
            "v{}  entry={}  by {}",
            version.number, version.entry, version.author
        )?;
        if !version.label.is_empty() {
            writeln!(output, "Label: {}", version.label)?;
        }
        if !version.note.is_empty() {
            writeln!(output, "Note: {}", version.note)?;
        }
    }
    if hold.more_versions {
        writeln!(
            output,
            "More versions are unread. Read the artifact again to review them."
        )?;
    }
    output.flush()?;
    let shown: Vec<_> = hold
        .versions
        .iter()
        .map(|version| version.number)
        .chain(current_shown)
        .collect();
    db.mark_artifact_versions_read(member, hold.feedback.artifact, &shown)?;
    Ok(())
}

fn take_positional(args: &[String]) -> (Option<&str>, &[String]) {
    match args.split_first() {
        Some((first, rest)) if !first.starts_with("--") => (Some(first), rest),
        _ => (None, args),
    }
}

fn argument<'a>(
    positional: Option<&'a str>,
    flag: Option<&'a str>,
    name: &str,
) -> Result<&'a str, String> {
    match (positional, flag) {
        (Some(value), None) | (None, Some(value)) => Ok(value),
        (Some(_), Some(_)) => Err(format!("Specify {name} once.")),
        (None, None) => Err(format!("Specify {name}.")),
    }
}

fn parse_version(value: &str) -> Result<i64, Box<dyn Error>> {
    let value: i64 = value.strip_prefix('v').unwrap_or(value).parse()?;
    if value < 1 {
        return Err("Artifact revisions start at 1.".into());
    }
    Ok(value)
}

fn select_revision(linked: Option<i64>, flag: Option<&str>) -> Result<Option<i64>, Box<dyn Error>> {
    let explicit = flag.map(parse_version).transpose()?;
    if let (Some(linked), Some(explicit)) = (linked, explicit)
        && linked != explicit
    {
        return Err("The specified revision differs from the artifact link.".into());
    }
    Ok(explicit.or(linked))
}

pub(super) fn resolve_artifact(
    db: &Workspace,
    member: i64,
    reference: &str,
) -> Result<(Artifact, Option<i64>), Box<dyn Error>> {
    use raft_rune::references::{Reference, WORKSPACE_LINK_PREFIX};

    if reference
        .trim()
        .trim_start_matches('<')
        .starts_with(WORKSPACE_LINK_PREFIX)
    {
        let Some(Reference::Artifact(reference)) =
            db.resolve_pasted_reference(member, reference)?
        else {
            return Err("This artifact link is unavailable in the active workspace.".into());
        };
        return Ok((db.artifact(member, reference.id)?, reference.revision));
    }
    if reference.starts_with("artifact:") {
        let reference = ArtifactReference::parse(reference)
            .ok_or("Use artifact:ID or artifact:ID:vREVISION.")?;
        return Ok((db.artifact(member, reference.id)?, reference.revision));
    }
    if let Ok(id) = reference.parse() {
        return Ok((db.artifact(member, id)?, None));
    }
    let mut artifacts = db
        .artifacts(member, None)?
        .into_iter()
        .filter(|artifact| artifact.title == reference);
    let artifact = artifacts.next().ok_or("Artifact not found.")?;
    if artifacts.next().is_some() {
        return Err("Several artifacts have that title. Use the artifact ID.".into());
    }
    Ok((artifact, None))
}

fn print_artifact(artifact: &Artifact, channels: &[Channel]) {
    let target = if artifact.workspace_wide {
        "Workspace".to_owned()
    } else {
        channels
            .iter()
            .find(|channel| channel.id == artifact.channel)
            .map(Channel::reference)
            .unwrap_or_default()
    };
    println!(
        "artifact:{}  v{}  {target}  {}  {}",
        artifact.id,
        artifact.latest,
        artifact.status(),
        artifact.title
    );
}
