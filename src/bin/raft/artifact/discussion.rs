use std::{
    collections::HashSet,
    error::Error,
    io::{self, IsTerminal, Read, Write},
    path::Path,
};

use raft_rune::artifacts::{
    ArtifactDiscussionOutcome, ArtifactFeedback, ArtifactRange, ArtifactRangeKind, ArtifactReview,
    CommentImageUpload, MAX_COMMENT_IMAGES, MAX_REVIEW_COMMENTS, MAX_REVIEW_IMAGE_BYTES,
    MAX_REVIEW_IMAGES,
};
use serde::Deserialize;

use super::{
    Workspace, argument, open_cli_workspace, parse_options, resolve_artifact, resolve_author,
    select_revision, show_changes, take_positional,
};

pub(super) fn run(action: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let (first, args) = take_positional(args);
    let resolution = matches!(action, "resolve" | "reopen");
    let (second, args) = if resolution {
        take_positional(args)
    } else {
        (None, args)
    };
    let allowed = match action {
        "comment" => &[
            "--artifact",
            "--rev",
            "--path",
            "--reply-to",
            "--lines",
            "--rows",
            "--pdf-text",
            "--text",
            "--as-agent",
        ][..],
        "comments" => &[
            "--artifact",
            "--rev",
            "--path",
            "--comment",
            "--review",
            "--all",
            "--cursor",
            "--as-agent",
        ],
        "resolve" => &["--artifact", "--note", "--as-agent"],
        "reopen" => &["--artifact", "--as-agent"],
        "review" => &["--artifact", "--rev", "--as-agent"],
        _ => unreachable!(),
    };
    let (comment_args, image_paths) = if action == "comment" {
        split_comment_images(args)?
    } else {
        (Vec::new(), Vec::new())
    };
    let options = parse_options(
        if action == "comment" {
            &comment_args
        } else {
            args
        },
        allowed,
    )?;
    let option = |flag| options.get(flag).copied();
    let flag_reference = option("--artifact");
    let (artifact, comment) = if resolution && flag_reference.is_some() && second.is_none() {
        (None, first)
    } else {
        (first, second)
    };
    let reference = argument(artifact, flag_reference, "an artifact")?;
    let db = open_cli_workspace()?;
    let member = resolve_author(&db, option("--as-agent"))?;
    let (artifact, linked_revision) = resolve_artifact(&db, member, reference)?;
    let id = artifact.id;
    let revision = select_revision(linked_revision, option("--rev"))?;
    match action {
        "comment" => {
            let lines = match (option("--lines"), option("--rows"), option("--pdf-text")) {
                (Some(lines), None, None) => Some(ArtifactRange::parse(lines)?),
                (None, Some(rows), None) => Some(ArtifactRange::parse_rows(rows)?),
                (None, None, Some(text)) => Some(ArtifactRange::parse_pdf_text(text)?),
                (None, None, None) => None,
                _ => return Err("Choose one of --lines, --rows, or --pdf-text.".into()),
            };
            let mut remaining = MAX_REVIEW_IMAGE_BYTES;
            let images = read_images(&image_paths, &mut remaining)?;
            let body = match option("--text") {
                Some(text) => text.to_owned(),
                None if !images.is_empty() && io::stdin().is_terminal() => String::new(),
                None => read_stdin(4 * raft_rune::artifacts::MAX_COMMENT_CHARS, "comment text")?,
            };
            let feedback = ArtifactFeedback {
                body: &body,
                path: option("--path"),
                reply_to: option("--reply-to").map(comment_id).transpose()?,
                lines,
                images: &images,
            };
            let comment = finish_write(
                &db,
                member,
                db.post_artifact_comment_checked(member, id, revision, feedback)?,
            )?;
            println!("Posted comment={comment} on artifact:{id}");
        }
        "resolve" | "reopen" => {
            let comment = comment_id(comment.ok_or("Specify the thread's first comment.")?)?;
            finish_write(
                &db,
                member,
                db.set_artifact_thread_resolved_checked(
                    member,
                    id,
                    comment,
                    action == "resolve",
                    option("--note"),
                )?,
            )?;
            let result = if action == "resolve" {
                "resolved"
            } else {
                "open"
            };
            println!("comment={comment} status={result}");
        }
        "review" => {
            let json = read_stdin(5 * 1024 * 1024, "review JSON")?;
            let (body, comments, key) = match serde_json::from_str::<ReviewInput>(&json)? {
                ReviewInput::Comments(comments) => (None, comments, None),
                ReviewInput::Full {
                    body,
                    comments,
                    idempotency_key,
                } => (body, comments, idempotency_key),
            };
            if !(1..=MAX_REVIEW_COMMENTS).contains(&comments.len()) {
                return Err("A review must contain 1 to 50 comments.".into());
            }
            if comments
                .iter()
                .map(|comment| comment.images.len())
                .sum::<usize>()
                > MAX_REVIEW_IMAGES
            {
                return Err("A review can attach up to 30 images.".into());
            }
            let mut remaining = MAX_REVIEW_IMAGE_BYTES;
            let images = comments
                .iter()
                .map(|comment| read_images(&comment.images, &mut remaining))
                .collect::<Result<Vec<_>, _>>()?;
            let feedback = comments
                .iter()
                .zip(&images)
                .map(|(comment, images)| comment.feedback(images))
                .collect::<Result<Vec<_>, _>>()?;
            let review = finish_write(
                &db,
                member,
                db.post_artifact_review_checked(
                    member,
                    id,
                    ArtifactReview {
                        revision,
                        summary: body.as_deref(),
                        comments: &feedback,
                        request_key: key.as_deref(),
                    },
                )?,
            )?;
            println!(
                "Posted review={review} on artifact:{id} ({} comments)",
                feedback.len()
            );
        }
        "comments" => {
            let discussion = db.artifact_discussion(member, id)?;
            let review = option("--review")
                .map(|value| positive_id(value, "review="))
                .transpose()?;
            let selected = option("--comment").map(comment_id).transpose()?;
            if selected.is_some() && review.is_some() {
                return Err("Choose --comment or --review.".into());
            }
            let thread = selected
                .map(|id| {
                    discussion
                        .comments
                        .iter()
                        .find(|comment| comment.id == id)
                        .map(|comment| comment.thread)
                        .ok_or("Comment not found in this artifact.")
                })
                .transpose()?;
            let cursor = option("--cursor")
                .map(|value| positive_id(value, "comment="))
                .transpose()?;
            if let Some(review_id) = review {
                let summary = discussion
                    .reviews
                    .iter()
                    .find(|r| r.id == review_id)
                    .ok_or("Review not found in this artifact.")?;
                println!(
                    "review={} v{} by {}",
                    summary.id, summary.revision, summary.author
                );
                if !summary.body.is_empty() {
                    println!("{}", summary.body);
                }
            }
            let resolved: HashSet<_> = discussion
                .comments
                .iter()
                .filter(|comment| comment.resolved_by.is_some())
                .map(|comment| comment.id)
                .collect();
            let path = option("--path");
            let mut comments = discussion.comments.iter().filter(|comment| {
                revision.is_none_or(|rev| comment.revision == rev)
                    && path.is_none_or(|file| comment.path.as_deref() == Some(file))
                    && review.is_none_or(|review| comment.review == Some(review))
                    && thread.is_none_or(|thread| comment.thread == thread)
                    && cursor.is_none_or(|last| comment.id > last)
            });
            let mut last = 0;
            let mut shown = Vec::new();
            for comment in comments.by_ref().take(50) {
                last = comment.id;
                let status = if resolved.contains(&comment.thread) {
                    "resolved"
                } else {
                    "open"
                };
                let target = comment.path.as_deref().unwrap_or("whole artifact");
                let reply = comment
                    .reply_to
                    .map_or_else(String::new, |id| format!(" reply-to={id}"));
                let group = comment
                    .review
                    .map_or_else(String::new, |id| format!(" review={id}"));
                let lines = comment.lines.as_ref().map_or_else(String::new, |anchor| {
                    format!(" {}={}", anchor.range.kind.name(true), anchor.range)
                });
                println!(
                    "comment={} thread={} v{} status={status}{reply}{group}{lines}  {target}  {}",
                    comment.id, comment.thread, comment.revision, comment.author
                );
                if let Some(anchor) = &comment.lines {
                    for line in anchor.quote.lines() {
                        println!("  | {line}");
                    }
                }
                if comment.deleted {
                    println!("Comment deleted");
                } else if !comment.body.is_empty() {
                    println!("{}", comment.body);
                }
                for image in &comment.images {
                    println!("  image={}  {}  {} bytes", image.id, image.name, image.size);
                }
                if !comment.deleted {
                    shown.push(comment.id);
                }
            }
            if comments.next().is_some() {
                println!("More: --cursor {last}");
            }
            io::stdout().flush()?;
            db.mark_artifact_feedback_read(member, id, &shown)?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn finish_write<T>(
    db: &Workspace,
    member: i64,
    outcome: ArtifactDiscussionOutcome<T>,
) -> Result<T, Box<dyn Error>> {
    let hold = match outcome {
        ArtifactDiscussionOutcome::Written(value) => return Ok(value),
        ArtifactDiscussionOutcome::Held(hold) => hold,
    };
    show_changes(db, member, &hold, io::stderr().lock(), None)?;
    Err("UNSEEN_CHANGES. Review the changes shown before retrying.".into())
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ReviewInput {
    Comments(Vec<ReviewComment>),
    #[serde(rename_all = "camelCase")]
    Full {
        body: Option<String>,
        comments: Vec<ReviewComment>,
        idempotency_key: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CommentReference {
    Id(i64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewComment {
    body: Option<String>,
    path: Option<String>,
    reply_to: Option<CommentReference>,
    anchor: Option<ReviewAnchor>,
    #[serde(default)]
    images: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "lowercase")]
enum ReviewAnchor {
    Lines(ArtifactRange),
    #[serde(rename = "csv-rows")]
    Rows(ArtifactRange),
    #[serde(rename = "pdf-text")]
    PdfText {
        page: u32,
        start: u32,
        end: u32,
    },
}

impl ReviewComment {
    fn feedback<'a>(
        &'a self,
        images: &'a [CommentImageUpload],
    ) -> Result<ArtifactFeedback<'a>, Box<dyn Error>> {
        let reply_to = match &self.reply_to {
            None => None,
            Some(CommentReference::Id(id)) if *id > 0 => Some(*id),
            Some(CommentReference::Text(value)) => Some(comment_id(value)?),
            Some(CommentReference::Id(_)) => return Err("Comment IDs must be positive.".into()),
        };
        Ok(ArtifactFeedback {
            body: self.body.as_deref().unwrap_or_default(),
            path: self.path.as_deref(),
            reply_to,
            lines: self.anchor.as_ref().map(|anchor| match anchor {
                ReviewAnchor::Lines(range) => ArtifactRange {
                    kind: ArtifactRangeKind::Lines,
                    ..*range
                },
                ReviewAnchor::Rows(range) => ArtifactRange {
                    kind: ArtifactRangeKind::Rows,
                    ..*range
                },
                ReviewAnchor::PdfText { page, start, end } => ArtifactRange {
                    start: *start,
                    end: *end,
                    kind: ArtifactRangeKind::PdfText { page: *page },
                },
            }),
            images,
        })
    }
}

fn split_comment_images(args: &[String]) -> Result<(Vec<String>, Vec<String>), Box<dyn Error>> {
    let mut options = Vec::with_capacity(args.len());
    let mut images = Vec::new();
    for pair in args.chunks(2) {
        let [flag, value] = pair else {
            return Err(format!("Missing value for {}.", pair[0]).into());
        };
        if flag == "--image" {
            images.push(value.clone());
        } else {
            options.extend_from_slice(pair);
        }
    }
    Ok((options, images))
}

fn read_images(
    paths: &[String],
    remaining: &mut usize,
) -> Result<Vec<CommentImageUpload>, Box<dyn Error>> {
    if paths.len() > MAX_COMMENT_IMAGES {
        return Err("A comment can attach up to four images.".into());
    }
    paths
        .iter()
        .map(|path| {
            let image = CommentImageUpload::read(Path::new(path), *remaining)
                .map_err(|error| io::Error::other(format!("{path}: {error}")))?;
            *remaining -= image.bytes().len();
            Ok(image)
        })
        .collect()
}

fn read_stdin(limit: usize, description: &str) -> Result<String, Box<dyn Error>> {
    let input = io::stdin();
    if input.is_terminal() {
        return Err(format!("Pipe the {description} to standard input.").into());
    }
    let mut bytes = Vec::new();
    input.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(format!("The {description} exceeds its size limit.").into());
    }
    Ok(String::from_utf8(bytes)?)
}

fn comment_id(value: &str) -> Result<i64, Box<dyn Error>> {
    positive_id(value, "comment=")
}

pub(super) fn positive_id(value: &str, prefix: &str) -> Result<i64, Box<dyn Error>> {
    let id: i64 = value.strip_prefix(prefix).unwrap_or(value).parse()?;
    if id <= 0 {
        return Err("IDs must be positive.".into());
    }
    Ok(id)
}
