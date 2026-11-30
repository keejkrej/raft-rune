use std::path::{Path, PathBuf};

use raft_rune::artifacts::{
    Artifact, ArtifactComment, ArtifactFeedback, ArtifactRange, ArtifactRangeKind,
    ArtifactReviewDraft, CommentImageUpload, MAX_COMMENT_IMAGE_BYTES, MAX_COMMENT_IMAGES,
};

use super::{
    ArtifactPanel, Color, Detail, El, ImageLimits, State, SurfaceFit, TextEdit, Tx, button,
    button_face, col, el, ink, label, line, muted, row, save_attachment_to, text_input, type_,
};
use crate::{
    ComposerField, composer_format::Format, composer_link_form, formatting_tools, markdown_body,
    rich_composer,
};

pub(super) struct CommentDraft {
    body: TextEdit,
    editing: Option<(i64, String)>,
    saved: Option<i64>,
    path: Option<String>,
    reply_to: Option<i64>,
    lines: Option<TextEdit>,
    range_kind: ArtifactRangeKind,
    images: Vec<CommentImageUpload>,
}

pub(super) struct ReviewDraftPanel {
    draft: ArtifactReviewDraft,
    summary: TextEdit,
    confirming_discard: bool,
}

impl ReviewDraftPanel {
    pub(super) fn new(draft: ArtifactReviewDraft) -> Self {
        Self {
            summary: TextEdit::new(&draft.summary),
            draft,
            confirming_discard: false,
        }
    }

    pub(super) fn has_unsaved_summary(&self) -> bool {
        rich_composer::markdown(&self.summary)
            .map_or(true, |body| body.trim() != self.draft.summary.trim())
    }
}

impl State {
    pub(crate) fn artifact_comment_body_mut(&mut self, id: i64) -> Option<&mut TextEdit> {
        let detail = self.artifacts_page.as_mut()?.detail.as_mut()?;
        if detail.id != id {
            return None;
        }
        Some(&mut detail.comment.as_mut()?.body)
    }

    fn begin_artifact_comment(&mut self, path: Option<String>, reply_to: Option<i64>, tx: &mut Tx) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let target_kind = detail.preview.as_ref().and_then(|(file, view)| {
            if reply_to.is_some() || path.as_ref() != Some(file) {
                return None;
            }
            match view {
                super::ArtifactPreview::Csv(table) if !table.showing_source => {
                    Some(ArtifactRangeKind::Rows)
                }
                super::ArtifactPreview::Csv(_)
                | super::ArtifactPreview::Text(_)
                | super::ArtifactPreview::Document(_) => Some(ArtifactRangeKind::Lines),
                _ => None,
            }
        });
        let lines = target_kind.map(|kind| {
            detail
                .preview_range
                .filter(|range| range.kind == kind)
                .map_or_else(TextEdit::default, |range| TextEdit::new(range.to_string()))
        });
        detail.panel = ArtifactPanel::Discussion;
        detail.comment = Some(CommentDraft {
            body: TextEdit::default(),
            editing: None,
            saved: None,
            path,
            reply_to,
            lines,
            range_kind: target_kind.unwrap_or_default(),
            images: Vec::new(),
        });
        detail.delete_comment = None;
        self.composer_link = None;
        self.error = None;
        tx.focus_when_shown("artifact-comment-body", true);
    }

    pub(super) fn comment_on_csv_row(&mut self, path: &str, row: u32, tx: &mut Tx) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        if !matches!(&detail.preview, Some((file, super::ArtifactPreview::Csv(table)))
            if file == path && !table.showing_source)
        {
            return;
        }
        detail.preview_range = Some(ArtifactRange {
            start: row,
            end: row,
            kind: ArtifactRangeKind::Rows,
        });
        self.begin_artifact_comment(Some(path.into()), None, tx);
    }

    pub(super) fn comment_on_pdf_text(&mut self, path: &str, range: ArtifactRange, tx: &mut Tx) {
        self.begin_artifact_comment(Some(path.into()), None, tx);
        if let Some(draft) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.comment.as_mut())
        {
            draft.range_kind = range.kind;
            draft.lines = Some(TextEdit::new(range.to_string()));
        }
    }

    fn begin_artifact_comment_edit(&mut self, comment: i64, tx: &mut Tx) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let Some(current) = detail.discussion.comments.iter().find(|item| {
            item.id == comment && !item.deleted && item.author_id == self.local_member.id
        }) else {
            return;
        };
        detail.comment = Some(CommentDraft {
            body: TextEdit::new(&current.body),
            editing: Some((comment, current.body.clone())),
            saved: None,
            path: None,
            reply_to: None,
            lines: None,
            range_kind: ArtifactRangeKind::Lines,
            images: Vec::new(),
        });
        detail.delete_comment = None;
        self.composer_link = None;
        self.error = None;
        tx.focus_when_shown("artifact-comment-body", true);
        tx.scroll_into_view("artifact-comment-body");
    }

    fn confirm_artifact_comment_delete(&mut self, comment: i64) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        if detail.delete_comment != Some(comment) {
            return;
        }
        match self
            .db
            .delete_artifact_comment(self.local_member.id, detail.id, comment)
        {
            Ok(()) => {
                detail.delete_comment = None;
                detail.comment_image_preview = None;
                self.error = self
                    .refresh_artifacts()
                    .err()
                    .map(|error| error.to_string());
            }
            Err(error) => self.error = Some(format!("Could not delete comment. {error}")),
        }
    }

    fn cancel_artifact_comment(&mut self) {
        if let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        {
            detail.comment = None;
            self.composer_link = None;
            self.error = None;
        }
    }

    fn send_artifact_comment(&mut self) {
        self.finish_artifact_comment(false);
    }

    fn finish_artifact_comment(&mut self, save: bool) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let Some(draft) = &detail.comment else { return };
        let body = match rich_composer::markdown(&draft.body) {
            Ok(body) => body,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        let lines = match draft
            .lines
            .as_ref()
            .map(|lines| lines.text.trim())
            .filter(|lines| !lines.is_empty())
            .map(|range| match draft.range_kind {
                ArtifactRangeKind::Lines => ArtifactRange::parse(range),
                ArtifactRangeKind::Rows => ArtifactRange::parse_rows(range),
                ArtifactRangeKind::PdfText { .. } => ArtifactRange::parse_pdf_text(range),
            })
            .transpose()
        {
            Ok(lines) => lines,
            Err(error) => {
                self.error = Some(error.into());
                return;
            }
        };
        let revision = draft.reply_to.is_none().then_some(detail.revision);
        let member = self.local_member.id;
        let result = if save {
            self.db
                .save_artifact_review_comment(
                    member,
                    detail.id,
                    detail.revision,
                    draft.saved,
                    ArtifactFeedback {
                        body: &body,
                        path: draft.path.as_deref(),
                        reply_to: draft.reply_to,
                        lines,
                        images: &draft.images,
                    },
                )
                .map(|()| true)
        } else if let Some((comment, original)) = &draft.editing {
            self.db
                .edit_artifact_comment(member, detail.id, *comment, original, &body)
        } else {
            self.db
                .post_artifact_comment(
                    member,
                    detail.id,
                    revision,
                    ArtifactFeedback {
                        body: &body,
                        path: draft.path.as_deref(),
                        reply_to: draft.reply_to,
                        lines,
                        images: &draft.images,
                    },
                )
                .map(|_| true)
        };
        match result {
            Ok(true) => {
                detail.comment = None;
                self.composer_link = None;
                self.error = (if save { self.reload_artifact_review_draft() } else { self.refresh_artifacts() })
                    .err()
                    .map(|error| error.to_string());
            }
            Ok(false) => self.error = Some("The comment changed while you were editing it. Reopen the editor to load the latest text.".into()),
            Err(error) => self.error = Some(format!("Could not save comment. {error}")),
        }
    }

    fn reload_artifact_review_draft(&mut self) -> rusqlite::Result<()> {
        if let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        {
            let draft =
                self.db
                    .artifact_review_draft(self.local_member.id, detail.id, detail.revision)?;
            detail.review_draft = draft.map(|draft| match detail.review_draft.take() {
                Some(mut existing) if existing.draft.summary == draft.summary => {
                    existing.draft = draft;
                    existing.confirming_discard = false;
                    existing
                }
                _ => ReviewDraftPanel::new(draft),
            });
        }
        Ok(())
    }

    fn edit_saved_artifact_comment(&mut self, comment: i64, tx: &mut Tx) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let Some(saved) = detail
            .review_draft
            .as_ref()
            .and_then(|panel| panel.draft.comments.iter().find(|item| item.id == comment))
        else {
            return;
        };
        detail.comment = Some(CommentDraft {
            body: TextEdit::new(&saved.body),
            editing: None,
            saved: Some(comment),
            path: saved.path.clone(),
            reply_to: saved.reply_to,
            lines: saved
                .lines
                .map(|range| TextEdit::new(range.to_string()))
                .or_else(|| {
                    (saved.reply_to.is_none() && saved.path.is_some()).then(TextEdit::default)
                }),
            range_kind: saved.lines.map_or_else(
                || {
                    if saved
                        .path
                        .as_deref()
                        .is_some_and(raft_rune::artifacts::is_csv_path)
                    {
                        ArtifactRangeKind::Rows
                    } else {
                        ArtifactRangeKind::Lines
                    }
                },
                |range| range.kind,
            ),
            images: saved.images.clone(),
        });
        self.composer_link = None;
        self.error = None;
        tx.focus_when_shown("artifact-comment-body", true);
        tx.scroll_into_view("artifact-comment-body");
    }

    pub(crate) fn artifact_review_summary_mut(
        &mut self,
        id: i64,
        revision: i64,
    ) -> Option<&mut TextEdit> {
        let detail = self.artifacts_page.as_mut()?.detail.as_mut()?;
        (detail.id == id && detail.revision == revision).then_some(())?;
        Some(&mut detail.review_draft.as_mut()?.summary)
    }

    pub(crate) fn persist_artifact_review_summary(&mut self, id: i64, revision: i64) {
        let Some(panel) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .filter(|d| d.id == id && d.revision == revision)
            .and_then(|d| d.review_draft.as_mut())
        else {
            return;
        };
        let summary = match rich_composer::markdown(&panel.summary) {
            Ok(summary) => summary,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        match self.db.set_artifact_review_draft_summary(
            self.local_member.id,
            id,
            panel.draft.token(),
            &summary,
        ) {
            Ok(generation) => {
                panel.draft.generation = generation;
                panel.draft.summary = summary.into_owned();
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn send_artifact_review(&mut self) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let Some(panel) = &mut detail.review_draft else {
            return;
        };
        let summary = match rich_composer::markdown(&panel.summary) {
            Ok(summary) => summary,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        if summary != panel.draft.summary {
            match self.db.set_artifact_review_draft_summary(
                self.local_member.id,
                detail.id,
                panel.draft.token(),
                &summary,
            ) {
                Ok(generation) => {
                    panel.draft.generation = generation;
                    panel.draft.summary = summary.into_owned();
                }
                Err(error) => {
                    self.error = Some(error.to_string());
                    return;
                }
            }
        }
        let key = panel.draft.token();
        match self.db.submit_artifact_review_draft(
            self.local_member.id,
            detail.id,
            detail.revision,
            key,
        ) {
            Ok(_) => {
                detail.review_draft = None;
                self.composer_link = None;
                self.error = self
                    .refresh_artifacts()
                    .err()
                    .map(|error| error.to_string());
            }
            Err(error) => self.error = Some(format!("Could not send review. {error}")),
        }
    }

    fn discard_artifact_review(&mut self, comment: Option<i64>) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let Some(panel) = &detail.review_draft else {
            return;
        };
        if comment.is_none() && !panel.confirming_discard {
            return;
        }
        let result = self.db.discard_artifact_review_draft(
            self.local_member.id,
            detail.id,
            panel.draft.token(),
            comment,
        );
        if result.is_ok() {
            self.composer_link = None;
        }
        self.error = result
            .and_then(|()| self.reload_artifact_review_draft())
            .err()
            .map(|error| error.to_string());
    }

    fn confirm_artifact_review_discard(&mut self, confirming: bool) {
        if let Some(panel) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.review_draft.as_mut())
        {
            panel.confirming_discard = confirming;
        }
    }

    fn choose_artifact_comment_images(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .set_title("Attach comment images")
            .add_filter("Images", &["png", "jpeg", "jpg", "webp", "gif"])
            .pick_files()
        {
            self.attach_artifact_comment_images(&paths);
        }
    }

    pub(super) fn attach_artifact_comment_images(&mut self, paths: &[PathBuf]) {
        let Some(draft) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.comment.as_mut())
        else {
            return;
        };
        if paths.len() > MAX_COMMENT_IMAGES - draft.images.len() {
            self.error = Some("A comment can attach up to four images.".into());
            return;
        }
        let images = paths
            .iter()
            .map(|path| CommentImageUpload::read(path, MAX_COMMENT_IMAGE_BYTES))
            .collect::<std::io::Result<Vec<_>>>();
        match images {
            Ok(images) => {
                draft.images.extend(images);
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not attach images. {error}")),
        }
    }

    fn remove_artifact_comment_image(&mut self, index: usize) {
        if let Some(draft) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.comment.as_mut())
            && index < draft.images.len()
        {
            draft.images.remove(index);
            self.error = None;
        }
    }

    fn preview_artifact_comment_image(&mut self, image: i64) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        if detail
            .comment_image_preview
            .as_ref()
            .is_some_and(|(id, _)| *id == image)
        {
            detail.comment_image_preview = None;
            return;
        }
        match self
            .db
            .artifact_comment_image(self.local_member.id, detail.id, image)
        {
            Ok(bytes) => {
                let picture = self.images.load_scaled_with_limits(
                    bytes,
                    420.0,
                    2.0,
                    ImageLimits::new()
                        .with_max_pixels(20_000_000)
                        .with_max_alloc(160_000_000),
                );
                detail.comment_image_preview = Some((image, picture));
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub(super) fn save_artifact_comment_image(&mut self, artifact: i64, image: i64, name: &str) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Save comment image")
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        self.error = self
            .export_artifact_comment_image(artifact, image, &path)
            .err()
            .map(|error| format!("Could not save comment image. {error}"));
    }

    pub(super) fn export_artifact_comment_image(
        &self,
        artifact: i64,
        image: i64,
        path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = self
            .db
            .artifact_comment_image(self.local_member.id, artifact, image)?;
        Ok(save_attachment_to(path, &bytes)?)
    }

    fn change_artifact_resolution(&mut self, id: i64, thread: i64, resolved: bool) {
        self.error = self
            .db
            .set_artifact_thread_resolved(self.local_member.id, id, thread, resolved, None)
            .and_then(|()| self.refresh_artifacts())
            .err()
            .map(|error| error.to_string());
    }
}

pub(super) fn view(s: &State, artifact: &Artifact, detail: &Detail) -> El {
    let editable = artifact.workspace_wide || !s.channel_archived(artifact.channel);
    let mut panel = col()
        .key("artifact-discussion")
        .gap(8.0)
        .child(label(format!("Discussion · v{}", detail.revision), ink()));
    if editable && detail.comment.is_none() {
        let mut actions = row().gap(8.0).flex_wrap().child(
            button_face("start-artifact-comment", "Add comment")
                .on_press_tx(|s: &mut State, tx| s.begin_artifact_comment(None, None, tx)),
        );
        if let Some((path, _)) = &detail.preview {
            actions = actions.child(comment_on_file(path));
        }
        panel = panel.child(actions);
    }
    if let Some(draft) = &detail.review_draft {
        panel = panel.child(review_editor(s, artifact.channel, detail, draft, editable));
    }
    for review in detail
        .discussion
        .reviews
        .iter()
        .filter(|review| review.revision == detail.revision)
    {
        panel = panel.child(
            col()
                .key(format!("artifact-review-{}", review.id))
                .gap(4.0)
                .padding(8.0)
                .border(1.0, line())
                .radius(6.0)
                .child(label(format!("Review by {}", review.author), muted()))
                .child(markdown_body(s, artifact.channel, &review.body)),
        );
    }
    if let Some(draft) = &detail.comment
        && draft.reply_to.is_none()
        && draft.editing.is_none()
        && draft.saved.is_none()
    {
        panel = panel.child(comment_editor(s, detail.id, draft));
    }
    let mut has_comments = false;
    let mut replies_by_thread = std::collections::HashMap::<_, Vec<&ArtifactComment>>::new();
    for reply in detail
        .discussion
        .comments
        .iter()
        .filter(|comment| comment.reply_to.is_some())
    {
        replies_by_thread
            .entry(reply.thread)
            .or_default()
            .push(reply);
    }
    for root in detail
        .discussion
        .comments
        .iter()
        .filter(|comment| comment.reply_to.is_none() && comment.revision == detail.revision)
    {
        has_comments = true;
        let thread = root.id;
        let id = artifact.id;
        let resolved = root.resolved_by.is_some();
        let mut card = col()
            .key(format!("artifact-thread-{thread}"))
            .gap(8.0)
            .padding(10.0)
            .border(1.0, line())
            .radius(6.0)
            .child(comment_row(s, artifact, root, detail, editable));
        if let Some(name) = &root.resolved_by {
            card = card.child(label(format!("Resolved by {name}"), muted()));
        }
        if let Some(replies) = replies_by_thread.remove(&thread) {
            for reply in replies {
                card = card.child(
                    col()
                        .px(16.0)
                        .child(comment_row(s, artifact, reply, detail, editable)),
                );
            }
        }
        if editable && !root.deleted {
            card = card.child(button(
                format!("resolve-artifact-{thread}"),
                if resolved { "Reopen" } else { "Resolve" },
                move |s| s.change_artifact_resolution(id, thread, !resolved),
            ));
        }
        panel = panel.child(card);
    }
    if !has_comments && detail.comment.is_none() {
        panel = panel.child(label("No comments on this revision.", muted()));
    }
    panel
}

fn review_editor(
    s: &State,
    channel: i64,
    detail: &Detail,
    panel: &ReviewDraftPanel,
    editable: bool,
) -> El {
    let (id, revision) = (detail.id, detail.revision);
    let field = ComposerField::ArtifactReviewSummary(id, revision);
    let mut editor = col()
        .key("artifact-review-draft")
        .gap(8.0)
        .padding(10.0)
        .border(1.0, line())
        .radius(6.0)
        .child(label(format!("Review draft · v{revision}"), ink()));
    if editable {
        editor = editor
            .child(formatting_tools(
                "artifact-review-summary",
                "artifact-review-summary".into(),
                field,
                &panel.summary,
            ))
            .child(
                text_input(&panel.summary, type_::BODY)
                    .key("artifact-review-summary")
                    .label("Review summary")
                    .placeholder("Review summary (optional)", muted())
                    .color(ink())
                    .min_h(36.0)
                    .max_h(120.0)
                    .padding(8.0)
                    .border(1.0, line())
                    .radius(6.0)
                    .on_edit(move |s: &mut State| {
                        s.artifact_review_summary_mut(id, revision).unwrap()
                    })
                    .on_input_change(move |s: &mut State, _| {
                        s.persist_artifact_review_summary(id, revision)
                    })
                    .on_input_key(move |s: &mut State, event, tx| {
                        let Some(format) = Format::shortcut(event) else {
                            return false;
                        };
                        s.apply_composer_format(field, format, "artifact-review-summary", tx);
                        true
                    }),
            );
        if let Some(link) = &s.composer_link
            && link.field == field
        {
            editor = editor.child(composer_link_form(link));
        }
    } else if !panel.draft.summary.is_empty() {
        editor = editor.child(markdown_body(s, channel, &panel.draft.summary));
    }
    let can_act = detail.comment.is_none();
    for comment in &panel.draft.comments {
        let comment_id = comment.id;
        let location = match (&comment.path, comment.reply_to, comment.lines) {
            (_, Some(reply), _) => format!("Reply to comment {reply}"),
            (Some(path), _, Some(range)) => format!("{path} · {}", range.location()),
            (Some(path), _, _) => path.clone(),
            _ => "Whole artifact".to_owned(),
        };
        let mut card = col()
            .gap(4.0)
            .padding(8.0)
            .border(1.0, line())
            .radius(6.0)
            .child(label(location, muted()));
        if !comment.body.is_empty() {
            card = card.child(markdown_body(s, channel, &comment.body));
        }
        if !comment.images.is_empty() {
            card = card.child(label(
                comment
                    .images
                    .iter()
                    .map(|image| image.name())
                    .collect::<Vec<_>>()
                    .join(", "),
                muted(),
            ));
        }
        if let Some(draft) = &detail.comment
            && draft.saved == Some(comment_id)
        {
            card = card.child(comment_editor(s, id, draft));
        } else if can_act && !panel.confirming_discard {
            let mut actions = row().gap(4.0);
            if editable {
                actions = actions.child(
                    button_face(format!("edit-review-draft-{comment_id}"), "Edit draft")
                        .on_press_tx(move |s: &mut State, tx| {
                            s.edit_saved_artifact_comment(comment_id, tx)
                        }),
                );
            }
            card = card.child(actions.child(button(
                format!("remove-review-draft-{comment_id}"),
                "Remove draft",
                move |s| s.discard_artifact_review(Some(comment_id)),
            )));
        }
        editor = editor.child(card);
    }
    if can_act && panel.confirming_discard {
        return editor
            .child(label(
                "Discard the review summary and all its draft comments?",
                ink(),
            ))
            .child(
                row()
                    .gap(8.0)
                    .child(button("cancel-discard-artifact-review", "Cancel", |s| {
                        s.confirm_artifact_review_discard(false)
                    }))
                    .child(button(
                        "confirm-discard-artifact-review",
                        "Discard all",
                        |s| s.discard_artifact_review(None),
                    )),
            );
    }
    editor.child(
        row()
            .gap(8.0)
            .child(
                button(
                    "send-artifact-review",
                    &format!("Send {}", panel.draft.comments.len()),
                    State::send_artifact_review,
                )
                .disabled(!editable || !can_act || panel.draft.comments.is_empty()),
            )
            .child(
                button("discard-artifact-review", "Discard all", |s| {
                    s.confirm_artifact_review_discard(true)
                })
                .disabled(!can_act),
            ),
    )
}

pub(super) fn comment_on_file(path: &str) -> El {
    let name = path.to_owned();
    button_face("comment-on-artifact-file", &format!("Comment on {path}")).on_press_tx(
        move |s: &mut State, tx| s.begin_artifact_comment(Some(name.clone()), None, tx),
    )
}

fn comment_row(
    s: &State,
    artifact: &Artifact,
    comment: &ArtifactComment,
    detail: &Detail,
    editable: bool,
) -> El {
    let id = comment.id;
    let mut heading = comment.author.clone();
    if comment.revision != detail.revision {
        heading.push_str(&format!(" · v{}", comment.revision));
    }
    if let Some(path) = &comment.path {
        heading.push_str(&format!(" · {path}"));
    }
    if comment.edited && !comment.deleted {
        heading.push_str(" · edited");
    }
    let mut card = col()
        .key(format!("artifact-comment-{}", comment.id))
        .gap(4.0)
        .child(label(heading, muted()));
    if comment.deleted {
        return card.child(label("Comment deleted", muted()));
    }
    if let Some(anchor) = &comment.lines
        && let Some(path) = &comment.path
    {
        let id = detail.id;
        let revision = comment.revision;
        let path = path.clone();
        let anchor = anchor.clone();
        let range = anchor.range;
        card = card.child(
            button_face(
                format!(
                    "open-artifact-comment-{}-{}",
                    range.kind.name(true),
                    comment.id
                ),
                &format!("View {}", range.location()),
            )
            .on_press_tx(move |s: &mut State, tx| {
                s.open_artifact_anchor(id, revision, &path, &anchor, tx)
            }),
        );
    }
    if !comment.body.is_empty() {
        card = card.child(markdown_body(s, artifact.channel, &comment.body));
    }
    for image in &comment.images {
        let id = image.id;
        let artifact = detail.id;
        let name = image.name.clone();
        let preview = detail
            .comment_image_preview
            .as_ref()
            .filter(|(selected, _)| *selected == id);
        card = card.child(
            row()
                .gap(6.0)
                .child(
                    button(
                        format!("preview-comment-image-{id}"),
                        &image.name,
                        move |s| s.preview_artifact_comment_image(id),
                    )
                    .fill(if preview.is_some() {
                        line()
                    } else {
                        Color::TRANSPARENT
                    }),
                )
                .child(button(
                    format!("save-comment-image-{id}"),
                    "Save",
                    move |s| s.save_artifact_comment_image(artifact, id, &name),
                )),
        );
        if let Some((_, image)) = preview {
            card = card.child(if image.error().is_none() {
                el().key("comment-image-preview")
                    .w_full()
                    .h(220.0)
                    .role("img")
                    .label(format!("Comment image {id}"))
                    .pixels_fit(image.pixels(), SurfaceFit::Fit)
            } else {
                label("Preview unavailable. Save the image to open it.", muted())
            });
        }
    }
    if comment.unread {
        let (artifact, id) = (artifact.id, comment.id);
        card = card.child(row().child(button(
            format!("mark-artifact-comment-read-{id}"),
            "Mark read",
            move |s| {
                s.error =
                    s.db.mark_artifact_feedback_read(s.local_member.id, artifact, &[id])
                        .and_then(|()| s.refresh_artifacts())
                        .err()
                        .map(|error| format!("Could not mark feedback read. {error}"));
            },
        )));
    }
    if let Some(draft) = &detail.comment
        && draft.saved.is_none()
        && (draft.reply_to == Some(id)
            || draft
                .editing
                .as_ref()
                .is_some_and(|(editing, _)| *editing == id))
    {
        return card.child(comment_editor(s, detail.id, draft));
    }
    if editable && detail.comment.is_none() {
        let mut actions = row().gap(4.0).flex_wrap();
        if detail.delete_comment == Some(id) {
            return card
                .child(label("Delete this comment and its images?", ink()))
                .child(
                    actions
                        .child(button("cancel-delete-artifact-comment", "Cancel", |s| {
                            if let Some(detail) = s
                                .artifacts_page
                                .as_mut()
                                .and_then(|page| page.detail.as_mut())
                            {
                                detail.delete_comment = None;
                            }
                        }))
                        .child(button(
                            "confirm-delete-artifact-comment",
                            "Delete",
                            move |s| s.confirm_artifact_comment_delete(id),
                        )),
                );
        }
        actions = actions.child(
            button_face(format!("reply-artifact-{id}"), "Reply")
                .on_press_tx(move |s: &mut State, tx| s.begin_artifact_comment(None, Some(id), tx)),
        );
        if comment.author_id == s.local_member.id {
            actions = actions
                .child(
                    button_face(format!("edit-artifact-comment-{id}"), "Edit").on_press_tx(
                        move |s: &mut State, tx| s.begin_artifact_comment_edit(id, tx),
                    ),
                )
                .child(
                    button_face(format!("delete-artifact-comment-{id}"), "Delete").on_press_tx(
                        move |s: &mut State, tx| {
                            if let Some(detail) = s
                                .artifacts_page
                                .as_mut()
                                .and_then(|page| page.detail.as_mut())
                            {
                                detail.delete_comment = Some(id);
                            }
                            tx.scroll_into_view("confirm-delete-artifact-comment");
                        },
                    ),
                );
        }
        card = card.child(actions);
    }
    card
}

fn comment_editor(s: &State, id: i64, draft: &CommentDraft) -> El {
    let field = ComposerField::ArtifactComment(id);
    let title = if draft.editing.is_some() {
        "Edit comment"
    } else if draft.reply_to.is_some() {
        "Reply"
    } else {
        "Comment"
    };
    let title = draft
        .path
        .as_ref()
        .map_or_else(|| title.to_owned(), |path| format!("{title} on {path}"));
    let mut editor = col()
        .gap(6.0)
        .child(label(title.clone(), ink()))
        .child(formatting_tools(
            "artifact-comment",
            "artifact-comment-body".into(),
            field,
            &draft.body,
        ))
        .child(
            text_input(&draft.body, type_::BODY)
                .key("artifact-comment-body")
                .label(title)
                .min_h(64.0)
                .max_h(180.0)
                .padding(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| {
                    &mut s
                        .artifacts_page
                        .as_mut()
                        .unwrap()
                        .detail
                        .as_mut()
                        .unwrap()
                        .comment
                        .as_mut()
                        .unwrap()
                        .body
                })
                .on_input_key(move |s: &mut State, event, tx| {
                    let Some(format) = Format::shortcut(event) else {
                        return false;
                    };
                    s.apply_composer_format(field, format, "artifact-comment-body", tx);
                    true
                }),
        );
    if let Some(link) = &s.composer_link
        && link.field == field
    {
        editor = editor.child(composer_link_form(link));
    }
    if let Some(lines) = &draft.lines {
        let (key, title, input_label, example) = match draft.range_kind {
            ArtifactRangeKind::Lines => (
                "artifact-comment-lines",
                "Lines (optional)",
                "Line number or range",
                "5 or 5-8",
            ),
            ArtifactRangeKind::Rows => (
                "artifact-comment-rows",
                "Rows (optional)",
                "Row number or range",
                "5 or 5-8",
            ),
            ArtifactRangeKind::PdfText { .. } => (
                "artifact-comment-pdf-text",
                "PDF text location",
                "PDF page and character range",
                "2:5-12",
            ),
        };
        editor = editor.child(label(title, muted())).child(
            text_input(lines, type_::BODY)
                .key(key)
                .label(input_label)
                .placeholder(example, muted())
                .single_line()
                .h(34.0)
                .px(8.0)
                .color(ink())
                .border(1.0, line())
                .radius(6.0)
                .on_edit(|s: &mut State| {
                    s.artifacts_page
                        .as_mut()
                        .unwrap()
                        .detail
                        .as_mut()
                        .unwrap()
                        .comment
                        .as_mut()
                        .unwrap()
                        .lines
                        .as_mut()
                        .unwrap()
                }),
        );
    }
    for (index, image) in draft.images.iter().enumerate() {
        editor = editor.child(
            row()
                .gap(6.0)
                .items_center()
                .child(label(image.name(), muted()))
                .child(button(
                    format!("remove-comment-image-{index}"),
                    "Remove",
                    move |s| s.remove_artifact_comment_image(index),
                )),
        );
    }
    let mut actions = row().gap(8.0);
    if draft.editing.is_none() {
        actions = actions.child(button(
            "attach-comment-images",
            "Attach images",
            State::choose_artifact_comment_images,
        ));
    }
    if draft.editing.is_none() {
        actions = actions.child(button("save-artifact-comment-draft", "Save draft", |s| {
            s.finish_artifact_comment(true)
        }));
    }
    if draft.saved.is_none() {
        actions = actions.child(button(
            "post-artifact-comment",
            if draft.editing.is_some() {
                "Save"
            } else {
                "Post"
            },
            State::send_artifact_comment,
        ));
    }
    editor.child(actions.child(button(
        "cancel-artifact-comment",
        "Cancel",
        State::cancel_artifact_comment,
    )))
}
