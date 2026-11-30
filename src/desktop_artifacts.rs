pub(super) mod csv_preview;
mod discussion;
mod document;
pub(super) mod pdf;

use raft_rune::artifacts::{
    ARTIFACT_BACKLINK_PAGE, Artifact, ArtifactAnchor, ArtifactBacklinks, ArtifactCheckout,
    ArtifactDiscussion, ArtifactFeedbackHold, ArtifactFile, ArtifactNotice, ArtifactPublication,
    ArtifactPublishOutcome, ArtifactRange, ArtifactRangeKind, ArtifactReference, ArtifactTarget,
    ArtifactVersion, checkout::refresh_merged_checkout, is_csv_path, lock_checkout,
    read_artifact_dir, read_checkout, write_checkout,
};

use super::{
    Color, El, ImageLimits, MentionTarget, ScrollSpec, State, SurfaceFit, TextEdit, Tx, button,
    button_face, col, el, ink, is_preview_image, label, line, muted, paper, row,
    save_attachment_to, sidebar, text, text_input, type_,
};
use std::path::{Path, PathBuf};

pub(super) struct ArtifactsPage {
    items: Vec<Artifact>,
    detail: Option<Detail>,
    draft: Option<Draft>,
}

impl ArtifactsPage {
    pub(super) fn history_revision(&self) -> Option<(i64, i64)> {
        self.detail
            .as_ref()
            .map(|detail| (detail.id, detail.revision))
    }
}

struct Detail {
    id: i64,
    revision: i64,
    versions: Vec<ArtifactVersion>,
    files: Vec<ArtifactFile>,
    preview: Option<(String, ArtifactPreview)>,
    preview_range: Option<ArtifactRange>,
    discussion: ArtifactDiscussion,
    panel: ArtifactPanel,
    manage_action: Option<(ManageAction, i64)>,
    backlinks: Option<ArtifactBacklinks>,
    backlink_limit: usize,
    followed: bool,
    attachment_source: Option<(i64, MentionTarget)>,
    comment: Option<discussion::CommentDraft>,
    review_draft: Option<discussion::ReviewDraftPanel>,
    delete_comment: Option<i64>,
    comment_image_preview: Option<(i64, rune::Image)>,
}

enum ArtifactPreview {
    Text(String),
    Document(document::Page),
    Csv(csv_preview::Table),
    Pdf(Box<pdf::Page>),
    Image(rune::Image),
    Unavailable,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ArtifactPanel {
    #[default]
    Files,
    Discussion,
    LinkedFrom,
    Manage,
}

#[derive(Clone, Copy)]
enum ManageAction {
    Share,
    Return,
    Delete,
}

struct Draft {
    target: ArtifactTarget,
    original_title: String,
    folder: PathBuf,
    title: TextEdit,
    entry: TextEdit,
    note: TextEdit,
    feedback_hold: Option<ArtifactFeedbackHold>,
}

impl State {
    pub(super) fn has_unsaved_artifact_edit(&self) -> bool {
        self.artifacts_page.as_ref().is_some_and(|page| {
            page.draft.is_some()
                || page.detail.as_ref().is_some_and(|detail| {
                    detail.comment.is_some()
                        || detail
                            .review_draft
                            .as_ref()
                            .is_some_and(discussion::ReviewDraftPanel::has_unsaved_summary)
                })
        })
    }

    pub(super) fn show_artifacts(&mut self) {
        match self.db.artifacts(self.local_member.id, None) {
            Ok(items) => {
                self.artifacts_page = Some(ArtifactsPage {
                    items,
                    detail: None,
                    draft: None,
                });
                self.profile_edit = None;
                self.members_page = None;
                self.computer_page = None;
                self.draft_list = None;
                self.saved_list = None;
                self.showing_inbox = false;
                self.workspace_tasks = None;
                self.search = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub(super) fn refresh_artifacts(&mut self) -> rusqlite::Result<()> {
        if let Some(page) = &mut self.artifacts_page {
            page.items = self.db.artifacts(self.local_member.id, None)?;
            if let Some(detail) = &mut page.detail {
                if page.items.iter().any(|item| item.id == detail.id) {
                    detail.versions = self.db.artifact_versions(self.local_member.id, detail.id)?;
                    detail.discussion = self
                        .db
                        .artifact_discussion(self.local_member.id, detail.id)?;
                    detail.followed = self.db.follows_artifact(self.local_member.id, detail.id)?;
                    detail.attachment_source = self
                        .db
                        .artifact_attachment_source(self.local_member.id, detail.id)?;
                    if detail.panel == ArtifactPanel::LinkedFrom {
                        detail.backlinks = Some(self.db.artifact_backlinks(
                            self.local_member.id,
                            ArtifactReference {
                                id: detail.id,
                                revision: None,
                            },
                            detail.backlink_limit,
                        )?);
                    }
                } else {
                    page.detail = None;
                }
            }
        }
        Ok(())
    }

    fn save_attachment_artifact(&mut self, attachment: i64) {
        match self
            .db
            .save_attachment_as_artifact(self.local_member.id, attachment)
        {
            Ok((id, _)) => {
                self.attachment_artifacts.insert(attachment, id);
                self.open_artifact_reference(ArtifactReference { id, revision: None });
            }
            Err(error) => {
                self.error = Some(format!("Could not save attachment as artifact. {error}"))
            }
        }
    }

    pub(super) fn open_artifact_reference(&mut self, reference: ArtifactReference) {
        let result = self
            .db
            .artifact(self.local_member.id, reference.id)
            .and_then(|artifact| {
                let revision = reference.revision.unwrap_or(artifact.latest);
                self.db
                    .artifact_files(self.local_member.id, artifact.id, revision)?;
                Ok(revision)
            });
        match result {
            Ok(revision) => {
                self.show_artifacts();
                if self.error.is_none() {
                    self.open_artifact(reference.id, revision);
                }
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.error = Some("That artifact or revision is no longer available.".into());
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn open_artifact(&mut self, id: i64, revision: i64) {
        let Some(page) = &mut self.artifacts_page else {
            return;
        };
        let (panel, backlink_limit) = page
            .detail
            .as_ref()
            .filter(|detail| detail.id == id)
            .map_or((ArtifactPanel::Files, ARTIFACT_BACKLINK_PAGE), |detail| {
                (detail.panel, detail.backlink_limit)
            });
        let member = self.local_member.id;
        let result = self.db.artifact_versions(member, id).and_then(|versions| {
            let files = self.db.artifact_files(member, id, revision)?;
            Ok(Detail {
                id,
                revision,
                versions,
                files,
                preview: None,
                preview_range: None,
                discussion: self.db.artifact_discussion(member, id)?,
                panel,
                manage_action: None,
                backlinks: (panel == ArtifactPanel::LinkedFrom)
                    .then(|| {
                        self.db.artifact_backlinks(
                            member,
                            ArtifactReference { id, revision: None },
                            backlink_limit,
                        )
                    })
                    .transpose()?,
                backlink_limit,
                followed: self.db.follows_artifact(member, id)?,
                attachment_source: self.db.artifact_attachment_source(member, id)?,
                comment: None,
                review_draft: self
                    .db
                    .artifact_review_draft(member, id, revision)?
                    .map(discussion::ReviewDraftPanel::new),
                delete_comment: None,
                comment_image_preview: None,
            })
        });
        match result {
            Ok(detail) => {
                page.detail = Some(detail);
                page.draft = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn select_artifact_panel(&mut self, panel: ArtifactPanel) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        detail.panel = panel;
        detail.manage_action = None;
        if panel == ArtifactPanel::LinkedFrom {
            self.load_artifact_backlinks(0);
        }
    }

    fn load_artifact_backlinks(&mut self, increment: usize) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        let limit = (detail.backlink_limit + increment).min(1000);
        match self.db.artifact_backlinks(
            self.local_member.id,
            ArtifactReference {
                id: detail.id,
                revision: None,
            },
            limit,
        ) {
            Ok(backlinks) => {
                detail.backlinks = Some(backlinks);
                detail.backlink_limit = limit;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn manage_artifact(&mut self, action: ManageAction) {
        let Some(page) = &mut self.artifacts_page else {
            return;
        };
        let Some(detail) = &mut page.detail else {
            return;
        };
        if let Some(artifact) = page.items.iter().find(|artifact| artifact.id == detail.id) {
            detail.manage_action = Some((action, artifact.latest));
            self.error = None;
        }
    }

    fn apply_artifact_management(&mut self, id: i64, revision: i64, action: ManageAction) {
        let member = self.local_member.id;
        let result = match action {
            ManageAction::Delete => self.db.delete_artifact(member, id, Some(revision)),
            ManageAction::Share | ManageAction::Return => self
                .db
                .set_artifact_workspace_visibility(
                    member,
                    id,
                    Some(revision),
                    matches!(action, ManageAction::Share),
                )
                .map(|_| ()),
        };
        let result = result.and_then(|()| {
            self.channels = self.db.channels()?;
            Ok(())
        });
        match result {
            Ok(()) if matches!(action, ManageAction::Delete) => {
                match self.db.attachment_artifacts(member) {
                    Ok(attachments) => {
                        self.attachment_artifacts = attachments;
                        self.show_artifacts();
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Ok(()) => {
                if let Some(detail) = self
                    .artifacts_page
                    .as_mut()
                    .and_then(|page| page.detail.as_mut())
                {
                    detail.manage_action = None;
                }
                self.error = self
                    .refresh_artifacts()
                    .err()
                    .map(|error| error.to_string());
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn set_artifact_settlement(&mut self, id: i64, revision: i64, settled: bool) {
        self.error = self
            .db
            .set_artifact_settlement(self.local_member.id, id, Some(revision), settled)
            .and_then(|_| self.refresh_artifacts())
            .err()
            .map(|error| error.to_string());
    }

    fn toggle_artifact_follow(&mut self, id: i64, follows: bool) {
        self.error = self
            .db
            .set_artifact_follow(self.local_member.id, id, follows)
            .and_then(|()| self.refresh_artifacts())
            .err()
            .map(|error| error.to_string());
    }

    fn open_artifact_notice(
        &mut self,
        notice: i64,
        artifact: i64,
        revision: i64,
        comment: Option<i64>,
        discussion: bool,
    ) {
        self.show_artifacts();
        self.open_artifact(artifact, revision);
        let Some(detail) = self
            .artifacts_page
            .as_ref()
            .and_then(|page| page.detail.as_ref())
        else {
            return;
        };
        let thread_version = comment.and_then(|comment| {
            let current = detail
                .discussion
                .comments
                .iter()
                .find(|item| item.id == comment)?;
            detail
                .discussion
                .comments
                .iter()
                .find(|root| root.id == current.thread)
                .map(|root| root.revision)
        });
        if let Some(thread_version) = thread_version
            && thread_version != revision
        {
            self.open_artifact(artifact, thread_version);
        }
        if let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        {
            if discussion {
                detail.panel = ArtifactPanel::Discussion;
            }
            self.dismiss_artifact_notice(notice);
        }
    }

    fn dismiss_artifact_notice(&mut self, notice: i64) {
        match self
            .db
            .mark_artifact_notice_read(self.local_member.id, notice)
        {
            Ok(_) => {
                self.artifact_notices.retain(|item| item.id != notice);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn choose_artifact_folder(&mut self, target: ArtifactTarget, tx: &mut Tx) {
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose artifact folder")
            .pick_folder()
        {
            self.begin_artifact_publish(target, folder, tx);
        }
    }

    fn begin_artifact_publish(&mut self, target: ArtifactTarget, folder: PathBuf, tx: &mut Tx) {
        let Some(page) = &mut self.artifacts_page else {
            return;
        };
        let title = match target {
            ArtifactTarget::Create(_) => folder
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
            ArtifactTarget::Revise { id, .. } => page
                .items
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.title.as_str())
                .unwrap_or_default(),
        };
        page.draft = Some(Draft {
            target,
            original_title: title.to_owned(),
            title: TextEdit::new(title),
            folder,
            entry: TextEdit::default(),
            note: TextEdit::default(),
            feedback_hold: None,
        });
        self.error = None;
        tx.focus_when_shown("artifact-title", true);
    }

    fn publish_artifact_folder(&mut self, tx: &mut Tx) {
        let Some(draft) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.draft.as_mut())
        else {
            return;
        };
        draft.feedback_hold = None;
        let member = self.local_member.id;
        let result = (|| -> Result<_, Box<dyn std::error::Error>> {
            let _lease = lock_checkout(&draft.folder)?;
            let checkout = read_checkout(&draft.folder)?;
            let workspace = self.db.artifact_workspace_id()?;
            let target = match (draft.target, &checkout) {
                (ArtifactTarget::Revise { id, .. }, Some(checkout))
                    if checkout.artifact == id && checkout.workspace == workspace =>
                {
                    ArtifactTarget::Revise {
                        id,
                        base: checkout.version,
                    }
                }
                (_, Some(_)) => {
                    return Err(
                        "This folder's checkout belongs to another artifact or workspace.".into(),
                    );
                }
                (target, None) => target,
            };
            let known = match target {
                ArtifactTarget::Create(_) => Vec::new(),
                ArtifactTarget::Revise { id, base } => self.db.artifact_files(member, id, base)?,
            };
            let files = read_artifact_dir(&draft.folder, false, &known)?;
            let entry = draft.entry.text.trim();
            let title_changed = matches!(target, ArtifactTarget::Create(_))
                || draft.title.text != draft.original_title;
            let outcome = self.db.publish_artifact_with_merge(
                member,
                ArtifactPublication {
                    target,
                    title: title_changed.then_some(draft.title.text.as_str()),
                    description: None,
                    entry: (!entry.is_empty()).then_some(entry),
                    note: &draft.note.text,
                    label: "",
                    files: &files,
                    delete: &[],
                },
            )?;
            let ArtifactPublishOutcome::Published(published) = &outcome else {
                return Ok((outcome, None));
            };
            let marker = ArtifactCheckout {
                workspace,
                artifact: published.id,
                version: published.version,
            };
            let updated = if published.merged {
                refresh_merged_checkout(
                    &self.db,
                    member,
                    &draft.folder,
                    checkout.as_ref(),
                    &marker,
                    &files,
                )
            } else if checkout.is_some() {
                write_checkout(&draft.folder, &marker).map_err(Into::into)
            } else {
                Ok(())
            };
            Ok((outcome, updated.err()))
        })();
        match result {
            Ok((ArtifactPublishOutcome::FeedbackHeld(feedback), _)) => {
                draft.feedback_hold = Some(feedback);
                self.error = None;
                tx.scroll_into_view("held-artifact-feedback");
            }
            Ok((ArtifactPublishOutcome::Published(published), checkout_error)) => {
                match self.db.channels().and_then(|channels| {
                    self.channels = channels;
                    self.refresh_artifacts()
                }) {
                    Ok(()) => {
                        let revision = published.version;
                        self.open_artifact(published.id, revision);
                        if let Some(error) = checkout_error {
                            self.error = Some(format!(
                                "Artifact v{revision} is in SQLite. Could not update the local checkout. {error}. Pull v{revision} into another folder to recover."
                            ));
                        }
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            Err(error) => self.error = Some(format!("Could not publish artifact. {error}")),
        }
    }

    fn mark_held_feedback_read(&mut self, tx: &mut Tx) {
        let Some(draft) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.draft.as_mut())
        else {
            return;
        };
        let Some(hold) = &draft.feedback_hold else {
            return;
        };
        let ids: Vec<_> = hold.comments.iter().map(|comment| comment.id).collect();
        match self
            .db
            .mark_artifact_feedback_read(self.local_member.id, hold.artifact, &ids)
        {
            Ok(()) => {
                draft.feedback_hold = None;
                self.error = self.refresh_artifacts().err().map(|error| {
                    format!("Marked feedback read. Could not refresh the artifact. {error}")
                });
                tx.scroll_into_view("publish-artifact");
            }
            Err(error) => self.error = Some(format!("Could not mark feedback read. {error}")),
        }
    }

    fn preview_artifact_file(&mut self, id: i64, revision: i64, path: &str) {
        self.preview_artifact_file_at(id, revision, path, None);
    }

    fn preview_artifact_file_at(
        &mut self,
        id: i64,
        revision: i64,
        path: &str,
        anchor: Option<ArtifactRange>,
    ) {
        let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        else {
            return;
        };
        match self
            .db
            .artifact_file(self.local_member.id, id, revision, path)
        {
            Ok(bytes) => {
                let preview = if pdf::is_pdf(path, &bytes) {
                    ArtifactPreview::Pdf(Box::new(pdf::Page::new(
                        bytes,
                        self.pdf_preview_waker.clone(),
                        anchor,
                    )))
                } else if document::is_markdown(path) || document::is_html(path) {
                    text_preview(&bytes, 256 * 1024).map_or(ArtifactPreview::Unavailable, |text| {
                        ArtifactPreview::Document(document::Page::load(
                            &self.db,
                            &self.images,
                            self.local_member.id,
                            (id, revision),
                            &detail.files,
                            path,
                            text,
                        ))
                    })
                } else if is_csv_path(path) {
                    match csv_preview::Table::new(bytes) {
                        Ok(table) => ArtifactPreview::Csv(table),
                        Err(error) => {
                            self.error = Some(format!("Could not read the CSV preview. {error}"));
                            return;
                        }
                    }
                } else if is_preview_image(&bytes) || document::is_svg(path) {
                    document::preview_picture(&self.images, path, bytes)
                        .map_or(ArtifactPreview::Unavailable, ArtifactPreview::Image)
                } else {
                    text_preview(&bytes, 16 * 1024)
                        .map_or(ArtifactPreview::Unavailable, ArtifactPreview::Text)
                };
                detail.preview_range = None;
                detail.preview = Some((path.to_owned(), preview));
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn toggle_artifact_preview_source(&mut self) {
        if let Some((_, preview)) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.preview.as_mut())
        {
            match preview {
                ArtifactPreview::Document(page) => page.showing_source = !page.showing_source,
                ArtifactPreview::Csv(table) => table.showing_source = !table.showing_source,
                _ => (),
            }
        }
    }

    fn page_artifact_csv(&mut self, row: u32) {
        if let Some((_, ArtifactPreview::Csv(table))) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.preview.as_mut())
        {
            self.error = table
                .load_page_at(row)
                .err()
                .map(|error| format!("Could not read the CSV preview. {error}"));
        }
    }

    fn artifact_pdf_mut(&mut self) -> Option<&mut pdf::Page> {
        let (_, ArtifactPreview::Pdf(page)) = self
            .artifacts_page
            .as_mut()?
            .detail
            .as_mut()?
            .preview
            .as_mut()?
        else {
            return None;
        };
        Some(page)
    }

    fn open_artifact_pdf_page(&mut self, number: usize) {
        if let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            && let Some((_, ArtifactPreview::Pdf(page))) = &mut detail.preview
            && page.open(number)
        {
            detail.preview_range = None;
        }
    }

    fn jump_to_artifact_pdf_page(&mut self) {
        if let Some(number) = self.artifact_pdf_mut().and_then(|page| page.input_page()) {
            self.open_artifact_pdf_page(number);
        }
    }

    pub(super) fn poll_artifact_pdf_page(&mut self) -> bool {
        let Some((_, ArtifactPreview::Pdf(page))) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
            .and_then(|detail| detail.preview.as_mut())
        else {
            return false;
        };
        page.poll(&self.images)
    }

    fn open_artifact_document_link(
        &mut self,
        id: i64,
        revision: i64,
        from: &str,
        url: &str,
        tx: &mut Tx,
    ) {
        let Some(detail) = self
            .artifacts_page
            .as_ref()
            .and_then(|page| page.detail.as_ref())
            .filter(|detail| detail.id == id && detail.revision == revision)
        else {
            return;
        };
        if crate::rich_composer::valid_link(url)
            || url.starts_with("artifact:")
            || url.starts_with(raft_rune::references::PREFIX)
        {
            self.open_message_link(url, tx);
            return;
        }
        if let Some(path) = document::bundled_link(from, url, &detail.files) {
            self.preview_artifact_file(id, revision, &path);
            tx.scroll_into_view("artifact-preview");
        } else {
            self.error =
                Some("That link does not point to an available file in this revision.".into());
        }
    }

    fn open_artifact_anchor(
        &mut self,
        id: i64,
        revision: i64,
        path: &str,
        anchor: &ArtifactAnchor,
        tx: &mut Tx,
    ) {
        let selected = self
            .artifacts_page
            .as_ref()
            .and_then(|page| page.detail.as_ref())
            .is_some_and(|detail| detail.id == id && detail.revision == revision);
        if !selected {
            self.open_artifact(id, revision);
            if self.error.is_some() {
                return;
            }
        }
        if anchor.range.kind == ArtifactRangeKind::Rows {
            self.preview_artifact_file(id, revision, path);
            if self.error.is_some() {
                return;
            }
            self.page_artifact_csv(anchor.range.start);
            if self.error.is_some() {
                return;
            }
        }
        if matches!(anchor.range.kind, ArtifactRangeKind::PdfText { .. }) {
            self.preview_artifact_file_at(id, revision, path, Some(anchor.range));
            if self.error.is_some() {
                return;
            }
        }
        if let Some(detail) = self
            .artifacts_page
            .as_mut()
            .and_then(|page| page.detail.as_mut())
        {
            detail.panel = ArtifactPanel::Files;
            if anchor.range.kind == ArtifactRangeKind::Lines {
                detail.preview = Some((path.into(), ArtifactPreview::Text(anchor.quote.clone())));
            }
            detail.preview_range = Some(anchor.range);
            tx.scroll_into_view("artifact-preview");
        }
    }

    fn save_artifact_file(&mut self, id: i64, revision: i64, path: &str) {
        let filename = path.rsplit('/').next().unwrap_or(path);
        let Some(destination) = rfd::FileDialog::new()
            .set_title("Save artifact file")
            .set_file_name(filename)
            .save_file()
        else {
            return;
        };
        self.error = self
            .export_artifact_file(id, revision, path, &destination)
            .err()
            .map(|error| format!("Could not save artifact file. {error}"));
    }

    fn export_artifact_file(
        &self,
        id: i64,
        revision: i64,
        path: &str,
        destination: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = self
            .db
            .artifact_file(self.local_member.id, id, revision, path)?;
        save_attachment_to(destination, &bytes)?;
        Ok(())
    }
}

pub(super) fn text_preview(bytes: &[u8], limit: usize) -> Option<String> {
    let head = &bytes[..bytes.len().min(limit)];
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        Err(error) if bytes.len() > limit && error.error_len().is_none() => {
            std::str::from_utf8(&head[..error.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return None;
    }
    if bytes.len() > limit {
        Some(format!("{text}\n\n…"))
    } else {
        Some(text.to_owned())
    }
}

fn numbered_text(content: &str, start: u32) -> String {
    let mut output = String::new();
    use std::fmt::Write;
    let mut lines = content.lines();
    for (offset, line) in lines.by_ref().take(500).enumerate() {
        let _ = writeln!(output, "{:>4}  {line}", start as usize + offset);
    }
    if lines.next().is_some() {
        output.push('…');
    }
    output
}

pub(super) fn view(s: &State, artifacts: &ArtifactsPage) -> El {
    let mut body = col()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .scroll(ScrollSpec::default());
    match (&artifacts.draft, &artifacts.detail) {
        (Some(draft), _) => body = body.child(publish_form(s, draft)),
        (None, Some(detail)) => {
            let artifact = artifacts.items.iter().find(|item| item.id == detail.id);
            if let Some(artifact) = artifact {
                body = body.child(artifact_detail(s, artifact, detail));
            }
        }
        (None, None) => {
            if let Some(channel) = s
                .channels
                .iter()
                .find(|channel| channel.id == s.active && !channel.archived)
            {
                let target = ArtifactTarget::Create(channel.id);
                body = body.child(
                    button_face(
                        "new-artifact",
                        &format!("Publish to {}", channel.reference()),
                    )
                    .on_press_tx(move |s: &mut State, tx| s.choose_artifact_folder(target, tx)),
                );
            }
            if artifacts.items.is_empty() {
                body = body.child(label("No artifacts.", muted()));
            }
            for artifact in &artifacts.items {
                let id = artifact.id;
                let revision = artifact.latest;
                let location = artifact_location(s, artifact);
                body = body.child(
                    col()
                        .key(format!("artifact-{id}"))
                        .role("button")
                        .focusable(true)
                        .label(artifact.title.clone())
                        .gap(4.0)
                        .padding(10.0)
                        .border(1.0, line())
                        .radius(6.0)
                        .hover_fill(line())
                        .child(label(artifact.title.clone(), ink()))
                        .child(label(
                            format!("{location} · v{revision} · {}", artifact.status()),
                            muted(),
                        ))
                        .on_press(move |s: &mut State| s.open_artifact(id, revision)),
                );
            }
        }
    }
    let mut page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(24.0)
        .gap(16.0)
        .child(text("Artifacts").font(type_::TITLE).color(ink()));
    if let Some(error) = &s.error {
        page = page.child(label(error.clone(), ink()));
    }
    row()
        .w_full()
        .h_full()
        .fill(paper())
        .child(sidebar(s))
        .child(page.child(body))
}

fn publish_form(s: &State, draft: &Draft) -> El {
    let field = |key: &str, title: &str, value: &TextEdit| {
        text_input(value, type_::BODY)
            .key(key)
            .label(title)
            .single_line()
            .h(34.0)
            .px(8.0)
            .color(ink())
            .border(1.0, line())
            .radius(6.0)
    };
    let mut form = col()
        .gap(8.0)
        .child(label(draft.folder.display().to_string(), muted()))
        .child(label("Title", ink()))
        .child(
            field("artifact-title", "Title", &draft.title).on_edit(|s: &mut State| {
                &mut s
                    .artifacts_page
                    .as_mut()
                    .unwrap()
                    .draft
                    .as_mut()
                    .unwrap()
                    .title
            }),
        )
        .child(label("Entry file (optional)", ink()))
        .child(
            field("artifact-entry", "Entry file", &draft.entry).on_edit(|s: &mut State| {
                &mut s
                    .artifacts_page
                    .as_mut()
                    .unwrap()
                    .draft
                    .as_mut()
                    .unwrap()
                    .entry
            }),
        )
        .child(label("Version note (optional)", ink()))
        .child(
            field("artifact-note", "Version note", &draft.note).on_edit(|s: &mut State| {
                &mut s
                    .artifacts_page
                    .as_mut()
                    .unwrap()
                    .draft
                    .as_mut()
                    .unwrap()
                    .note
            }),
        );
    if let Some(hold) = &draft.feedback_hold {
        form = form.child(held_feedback(s, hold));
    }
    form.child(
        row()
            .gap(8.0)
            .child(
                button_face("publish-artifact", "Publish")
                    .on_press_tx(State::publish_artifact_folder),
            )
            .child(button("cancel-artifact-publish", "Cancel", |s| {
                s.artifacts_page.as_mut().unwrap().draft = None;
                s.error = None;
            })),
    )
}

fn held_feedback(s: &State, hold: &ArtifactFeedbackHold) -> El {
    let channel = s
        .artifacts_page
        .as_ref()
        .and_then(|page| page.items.iter().find(|item| item.id == hold.artifact))
        .map_or(s.active, |item| item.channel);
    let mut panel = col()
        .key("held-artifact-feedback")
        .gap(8.0)
        .padding(12.0)
        .border(1.0, line())
        .radius(6.0)
        .child(label("Review unread feedback before publishing.", ink()));
    for comment in &hold.comments {
        let mut card = col().gap(4.0).child(label(
            format!(
                "{} · v{} · {}",
                comment.author,
                comment.revision,
                comment.path.as_deref().unwrap_or("Whole artifact"),
            ),
            muted(),
        ));
        if let Some(anchor) = &comment.lines {
            card = card
                .child(label(anchor.range.location(), muted()))
                .child(label(anchor.quote.clone(), muted()));
        }
        if !comment.body.is_empty() {
            card = card.child(super::markdown_body(s, channel, &comment.body));
        }
        for image in &comment.images {
            let (artifact, id, name) = (hold.artifact, image.id, image.name.clone());
            card = card.child(
                row()
                    .gap(6.0)
                    .child(label(image.name.clone(), ink()))
                    .child(button(
                        format!("save-held-comment-image-{id}"),
                        "Save",
                        move |s| s.save_artifact_comment_image(artifact, id, &name),
                    )),
            );
        }
        panel = panel.child(card);
    }
    if hold.more {
        panel = panel.child(label(
            "More feedback is available on the next publish attempt.",
            muted(),
        ));
    }
    panel.child(
        row().child(
            button_face(
                "mark-held-artifact-feedback-read",
                "Mark shown feedback read",
            )
            .on_press_tx(State::mark_held_feedback_read),
        ),
    )
}

pub(super) fn attachment_action(s: &State, key: String, id: i64, writable: bool) -> Option<El> {
    let saved = s.attachment_artifacts.contains_key(&id);
    if !writable && !saved {
        return None;
    }
    Some(button(
        key,
        if saved {
            "Open artifact"
        } else {
            "Save as artifact"
        },
        move |s| {
            s.save_attachment_artifact(id);
        },
    ))
}

pub(super) fn notice_card(notice: &ArtifactNotice) -> El {
    let id = notice.id;
    let artifact = notice.artifact;
    let revision = notice.revision;
    let comment = notice.comment;
    let opens_discussion = !matches!(
        notice.kind.as_str(),
        "settled" | "unsettled" | "announcement"
    );
    let activity = match notice.kind.as_str() {
        "announcement" => "updated the channel announcement",
        "settled" => "marked settled",
        "unsettled" => "returned to working",
        "resolved" => "resolved a thread",
        "review" => "posted a review",
        _ if notice.reason == "mentioned" => "mentioned you",
        _ => "commented",
    };
    row()
        .key(format!("artifact-notice-{id}"))
        .items_center()
        .gap(8.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .child(
            button(
                format!("open-artifact-notice-{id}"),
                &format!(
                    "{} {activity} · {} v{revision}",
                    notice.author, notice.title
                ),
                move |s| s.open_artifact_notice(id, artifact, revision, comment, opens_discussion),
            )
            .grow(1.0)
            .min_w(0.0),
        )
        .child(button(
            format!("dismiss-artifact-notice-{id}"),
            "Done",
            move |s| s.dismiss_artifact_notice(id),
        ))
}

fn artifact_location(s: &State, artifact: &Artifact) -> String {
    if artifact.workspace_wide {
        "Workspace".into()
    } else {
        s.channels
            .iter()
            .find(|channel| channel.id == artifact.channel)
            .map(|channel| channel.reference())
            .unwrap_or_default()
    }
}

fn management_view(s: &State, artifact: &Artifact, detail: &Detail) -> El {
    let id = artifact.id;
    let location = artifact_location(s, artifact);
    let panel = col()
        .key("artifact-management")
        .gap(8.0)
        .child(label(format!("Visible in {location}"), muted()));
    if let Some((action, confirmed_revision)) = detail.manage_action {
        let (caption, confirm) = match action {
            ManageAction::Share => (
                "Everyone in the workspace will be able to open all revisions and discussion.",
                "Share with workspace",
            ),
            ManageAction::Return => (
                "Only readers of the original conversation will be able to open this artifact.",
                "Return to conversation",
            ),
            ManageAction::Delete => (
                "Delete all revisions and discussion? This action cannot be undone.",
                "Delete artifact",
            ),
        };
        return panel.child(label(caption, ink())).child(
            row()
                .gap(8.0)
                .flex_wrap()
                .child(button("confirm-artifact-management", confirm, move |s| {
                    s.apply_artifact_management(id, confirmed_revision, action)
                }))
                .child(button("cancel-artifact-management", "Cancel", |s| {
                    s.select_artifact_panel(ArtifactPanel::Manage);
                    s.error = None;
                })),
        );
    }
    let (visibility, action) = if artifact.workspace_wide {
        ("Return to conversation", ManageAction::Return)
    } else {
        ("Share with workspace", ManageAction::Share)
    };
    panel.child(
        row()
            .gap(8.0)
            .flex_wrap()
            .child(button("change-artifact-visibility", visibility, move |s| {
                s.manage_artifact(action)
            }))
            .child(button("delete-artifact", "Delete artifact", |s| {
                s.manage_artifact(ManageAction::Delete)
            })),
    )
}

fn artifact_detail(s: &State, artifact: &Artifact, detail: &Detail) -> El {
    let id = artifact.id;
    let revision = detail.revision;
    let mut actions =
        row()
            .gap(8.0)
            .flex_wrap()
            .child(button("artifact-back", "All artifacts", |s| {
                s.artifacts_page.as_mut().unwrap().detail = None;
                s.error = None;
            }));
    let link = raft_rune::references::workspace_artifact_link(
        &s.workspace_identity,
        ArtifactReference { id, revision: None },
    );
    let version_link = raft_rune::references::workspace_artifact_link(
        &s.workspace_identity,
        ArtifactReference {
            id,
            revision: Some(revision),
        },
    );
    actions = actions
        .child(
            button_face("copy-artifact-link", "Copy link")
                .on_press_tx(move |_: &mut State, tx| tx.copy(&link)),
        )
        .child(
            button_face("copy-artifact-version-link", "Copy version link")
                .on_press_tx(move |_: &mut State, tx| tx.copy(&version_link)),
        );
    if let Some((channel, target)) = detail.attachment_source {
        let caption = match target {
            MentionTarget::Message { .. } => "Open source message",
            MentionTarget::TaskComment { .. } => "Open source comment",
        };
        actions = actions.child(
            button_face("open-artifact-attachment-source", caption).on_press_tx(
                move |s: &mut State, tx| s.open_conversation_source(channel, target, tx),
            ),
        );
    }
    let follows = !detail.followed;
    actions = actions.child(button(
        "toggle-artifact-follow",
        if follows { "Follow" } else { "Unfollow" },
        move |s| s.toggle_artifact_follow(id, follows),
    ));
    if revision == artifact.latest
        && (artifact.workspace_wide || !s.channel_archived(artifact.channel))
    {
        let settle = !artifact.is_settled();
        actions = actions.child(button(
            "toggle-artifact-settlement",
            if settle {
                "Mark settled"
            } else {
                "Return to working"
            },
            move |s| s.set_artifact_settlement(id, revision, settle),
        ));
        let target = ArtifactTarget::Revise { id, base: revision };
        actions = actions.child(
            button_face("revise-artifact", "Publish revision")
                .on_press_tx(move |s: &mut State, tx| s.choose_artifact_folder(target, tx)),
        );
    }
    let mut page = col()
        .gap(8.0)
        .child(actions)
        .child(text(artifact.title.clone()).font(type_::TITLE).color(ink()));
    let status = match &artifact.settlement {
        Some(settlement) if artifact.is_settled() => format!(
            "Settled at v{} by {}",
            settlement.revision, settlement.author
        ),
        Some(settlement) => format!("Working again · v{} was settled", settlement.revision),
        None => artifact.status().to_owned(),
    };
    page = page.child(label(status, muted()).key("artifact-settlement-status"));
    if !artifact.description.is_empty() {
        page = page.child(label(artifact.description.clone(), muted()));
    }
    let mut versions = row().gap(6.0).flex_wrap();
    for version in &detail.versions {
        let number = version.number;
        let caption = if version.label.is_empty() {
            format!("v{number}")
        } else {
            format!("v{number} · {}", version.label)
        };
        versions = versions.child(
            button(format!("artifact-version-{number}"), &caption, move |s| {
                s.open_artifact(id, number)
            })
            .fill(if number == revision {
                line()
            } else {
                Color::TRANSPARENT
            }),
        );
    }
    let mut tabs = row().gap(8.0).flex_wrap();
    for (key, title, panel) in [
        ("show-artifact-files", "Files", ArtifactPanel::Files),
        (
            "show-artifact-discussion",
            "Discussion",
            ArtifactPanel::Discussion,
        ),
        (
            "show-artifact-backlinks",
            "Linked from",
            ArtifactPanel::LinkedFrom,
        ),
        ("show-artifact-management", "Manage", ArtifactPanel::Manage),
    ] {
        tabs = tabs.child(
            button(key, title, move |s| s.select_artifact_panel(panel)).fill(
                if detail.panel == panel {
                    line()
                } else {
                    Color::TRANSPARENT
                },
            ),
        );
    }
    page = page.child(versions).child(tabs);
    match detail.panel {
        ArtifactPanel::Discussion => return page.child(discussion::view(s, artifact, detail)),
        ArtifactPanel::LinkedFrom => return page.child(backlink_view(s, detail)),
        ArtifactPanel::Manage => return page.child(management_view(s, artifact, detail)),
        ArtifactPanel::Files => {}
    }
    if let Some(version) = detail
        .versions
        .iter()
        .find(|version| version.number == revision)
    {
        page = page.child(label(format!("Published by {}", version.author), muted()));
        if !version.note.is_empty() {
            page = page.child(label(version.note.clone(), ink()));
        }
        let path = version.entry.clone();
        page = page.child(button(
            "artifact-open-entry",
            &format!("Preview {path}"),
            move |s| s.preview_artifact_file(id, revision, &path),
        ));
    }
    if let Some((path, preview)) = &detail.preview {
        let content = match preview {
            ArtifactPreview::Text(content) => {
                let start = detail.preview_range.map_or(1, |range| range.start);
                label(numbered_text(content, start), ink())
            }
            ArtifactPreview::Document(page) if page.showing_source => {
                label(numbered_text(&page.source, 1), ink()).key(page.source_key())
            }
            ArtifactPreview::Document(page) => page.render(id, revision, path),
            ArtifactPreview::Csv(table) if table.showing_source => table.source().map_or_else(
                || label("Preview unavailable. Save the file to open it.", muted()),
                |source| label(numbered_text(&source, 1), ink()).key("artifact-csv-source"),
            ),
            ArtifactPreview::Csv(table) => table.view(
                path,
                detail.preview_range,
                artifact.workspace_wide || !s.channel_archived(artifact.channel),
            ),
            ArtifactPreview::Pdf(page) => page.view(
                id,
                revision,
                path,
                artifact.workspace_wide || !s.channel_archived(artifact.channel),
            ),
            ArtifactPreview::Image(image) if image.error().is_none() => el()
                .w_full()
                .h(240.0)
                .role("img")
                .label(path.clone())
                .pixels_fit(image.pixels(), SurfaceFit::Fit),
            _ => label("Preview unavailable. Save the file to open it.", muted()),
        };
        let mut card = col()
            .key("artifact-preview")
            .gap(6.0)
            .padding(8.0)
            .border(1.0, line())
            .radius(6.0)
            .child(label(path.clone(), muted()));
        let toggle_label = match preview {
            ArtifactPreview::Document(page) => Some(page.source_toggle()),
            ArtifactPreview::Csv(table) => Some(if table.showing_source {
                "CSV table"
            } else {
                "CSV source"
            }),
            _ => None,
        };
        if let Some(toggle_label) = toggle_label {
            card = card.child(button(
                "toggle-artifact-preview-source",
                toggle_label,
                State::toggle_artifact_preview_source,
            ));
        }
        card = card.child(content);
        if let Some(range) = detail.preview_range {
            let caption = range.location();
            card = card.child(label(caption, muted()).key("artifact-anchored-preview"));
            let path = path.clone();
            card = card.child(button(
                "show-full-artifact-preview",
                "Preview from beginning",
                move |s| {
                    s.preview_artifact_file(id, revision, &path);
                    if s.error.is_none() && range.kind == ArtifactRangeKind::Lines {
                        s.toggle_artifact_preview_source();
                    }
                },
            ));
        }
        if artifact.workspace_wide || !s.channel_archived(artifact.channel) {
            card = card.child(discussion::comment_on_file(path));
        }
        page = page.child(card);
    }
    for file in &detail.files {
        let path = file.path.clone();
        let save = path.clone();
        page = page.child(
            row()
                .items_center()
                .gap(8.0)
                .child(
                    button(
                        format!("artifact-file-{path}"),
                        &format!("{path} · {} bytes", file.size),
                        move |s| {
                            s.preview_artifact_file(id, revision, &path);
                        },
                    )
                    .grow(1.0)
                    .min_w(0.0),
                )
                .child(button(format!("artifact-save-{save}"), "Save", move |s| {
                    s.save_artifact_file(id, revision, &save)
                })),
        );
    }
    page
}
fn backlink_view(s: &State, detail: &Detail) -> El {
    let mut view = col().key("artifact-backlinks").gap(8.0);
    let Some(backlinks) = &detail.backlinks else {
        return view;
    };
    if backlinks.documents.is_empty() && backlinks.messages.is_empty() {
        return view.child(label("No links to this artifact.", muted()));
    }
    if !backlinks.documents.is_empty() {
        view = view.child(label("Other artifacts", muted()));
        for artifact in &backlinks.documents {
            let reference = ArtifactReference {
                id: artifact.id,
                revision: Some(artifact.latest),
            };
            view = view.child(button(
                format!("artifact-backlink-document-{}", artifact.id),
                &format!("{} · v{}", artifact.title, artifact.latest),
                move |s| s.open_artifact_reference(reference),
            ));
        }
    }
    if !backlinks.messages.is_empty() {
        view = view.child(label("Conversations", muted()));
        for message in &backlinks.messages {
            let channel = message.channel;
            let id = message.id;
            let parent = message.parent;
            let location = s
                .channels
                .iter()
                .find(|item| item.id == channel)
                .map(|item| item.reference())
                .unwrap_or_default();
            let heading = format!("{location} · {}", message.author);
            view = view.child(
                col()
                    .key(format!("artifact-backlink-message-{id}"))
                    .role("button")
                    .focusable(true)
                    .label(format!("{heading} · {}", message.excerpt))
                    .gap(4.0)
                    .padding(8.0)
                    .border(1.0, line())
                    .radius(6.0)
                    .hover_fill(line())
                    .child(label(heading, muted()))
                    .child(label(message.excerpt.clone(), ink()))
                    .on_press_tx(move |s: &mut State, tx| {
                        s.reveal_message(channel, id, parent, tx)
                    }),
            );
        }
    }
    if (backlinks.more_documents || backlinks.more_messages) && detail.backlink_limit < 1000 {
        view = view.child(button("more-artifact-backlinks", "Show more", |s| {
            s.load_artifact_backlinks(ARTIFACT_BACKLINK_PAGE)
        }));
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    use std::fs;

    #[test]
    fn channel_announcement_picker_sets_and_clears_the_artifact_entry() {
        let db = super::super::Workspace::open(":memory:").unwrap();
        let member = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let files = [raft_rune::artifacts::ArtifactFileData {
            path: "guide.md".into(),
            bytes: b"Channel guide".to_vec(),
        }];
        let (id, _) = db
            .publish_artifact(
                member,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Channel guide"),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &files,
                    delete: &[],
                },
            )
            .unwrap();
        let state = State::load(db).unwrap();
        let mut rt = Runtime::new(
            state,
            super::super::view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "show-channel-details");
        press(&mut rt, "choose-channel-announcement");
        press(&mut rt, &format!("choose-announcement-{id}"));
        press(&mut rt, "open-channel-announcement");
        assert_eq!(
            rt.state
                .artifacts_page
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .id,
            id
        );
        press(&mut rt, &format!("channel-{channel}"));
        if !rt.state.showing_channel_details {
            press(&mut rt, "show-channel-details");
        }
        press(&mut rt, "choose-channel-announcement");
        press(&mut rt, "clear-channel-announcement");
        assert!(
            rt.state.db.channels().unwrap()[0].announcement.is_none(),
            "{:?}",
            rt.state.error
        );
        assert!(rt.find("open-channel-announcement").is_none());
    }

    #[test]
    fn html_artifact_preview_reads_bundled_pages_without_running_active_content() {
        use raft_rune::artifacts::ArtifactFileData;

        let db = super::super::Workspace::open(":memory:").unwrap();
        let member = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(2, 3, image::Rgb([23u8, 45, 67]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let document = r#"<!doctype html>
<head><base href="https://example.test/"><title>Report</title></head>
<h1>Release report</h1>
<p>Static release notes</p>
<img src="assets/plot%20one.png" alt="Bundled plot" onerror="scriptPayload()">
<img src="https://example.test/remote.png" alt="Remote plot">
<a href="./details/">Details</a>
<a href="javascript:scriptPayload">Blocked link</a>
<script>scriptPayload()</script>
<iframe src="https://example.test/embedded">Hidden frame</iframe>
"#;
        let files = [
            ArtifactFileData {
                path: "index.html".into(),
                bytes: document.as_bytes().to_vec(),
            },
            ArtifactFileData {
                path: "assets/plot one.png".into(),
                bytes: png.into_inner(),
            },
            ArtifactFileData {
                path: "details/index.htm".into(),
                bytes: b"<h2>First details</h2>".to_vec(),
            },
        ];
        let publish = |target, files| ArtifactPublication {
            target,
            title: Some("Report"),
            description: None,
            entry: Some("index.html"),
            note: "",
            label: "",
            files,
            delete: &[],
        };
        let (id, _) = db
            .publish_artifact(member, publish(ArtifactTarget::Create(channel), &files))
            .unwrap();
        let updated = [ArtifactFileData {
            path: "details/index.htm".into(),
            bytes: b"<h2>Second details</h2>".to_vec(),
        }];
        db.publish_artifact(
            member,
            publish(ArtifactTarget::Revise { id, base: 1 }, &updated),
        )
        .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            super::super::view,
            (1200.0, 1000.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.scroll_into_view(key.to_owned()));
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, _| {
            s.open_artifact_reference(ArtifactReference {
                id,
                revision: Some(1),
            })
        });
        press(&mut rt, "artifact-open-entry");
        assert!(rt.find("artifact-html-page").is_some());
        let image_rendered = |rt: &Runtime<State>| {
            rt.elements().iter().any(|el| {
                el.path.contains("artifact-html-page")
                    && el.role == "image"
                    && el.label.as_deref() == Some("Bundled plot")
            })
        };
        for _ in 0..100 {
            if image_rendered(&rt) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            rt.update(|_, _| {});
            rt.frame(1.0 / 60.0);
        }
        assert!(image_rendered(&rt));
        let elements = rt.elements();
        assert!(
            elements
                .iter()
                .any(|el| el.text.as_deref() == Some("Release report"))
        );
        assert!(
            elements
                .iter()
                .any(|el| el.text.as_deref() == Some("Remote plot"))
        );
        assert!(
            !elements
                .iter()
                .any(|el| el.text.as_ref().is_some_and(|text| {
                    text.contains("scriptPayload") || text.contains("Hidden frame")
                }))
        );
        if rt.find("javascript:scriptPayload").is_some() {
            press(&mut rt, "javascript:scriptPayload");
        }
        assert!(rt.take_url_requests().is_empty());
        press(&mut rt, "toggle-artifact-preview-source");
        assert!(rt.find("artifact-html-source").is_some());
        assert!(rt.elements().iter().any(|el| {
            el.text
                .as_ref()
                .is_some_and(|text| text.contains("3  <h1>Release report</h1>"))
        }));
        press(&mut rt, "comment-on-artifact-file");
        rt.ime(rune::Ime::Commit("Clarify the heading".into()));
        press(&mut rt, "artifact-comment-lines");
        rt.ime(rune::Ime::Commit("3".into()));
        press(&mut rt, "post-artifact-comment");
        let discussion = rt.state.db.artifact_discussion(member, id).unwrap();
        let comment = &discussion.comments[0];
        assert_eq!(comment.body, "Clarify the heading");
        assert_eq!(
            comment.lines.as_ref().unwrap().quote,
            "<h1>Release report</h1>"
        );
        press(
            &mut rt,
            &format!("open-artifact-comment-lines-{}", comment.id),
        );
        assert!(rt.find("artifact-anchored-preview").is_some());
        press(&mut rt, "show-full-artifact-preview");
        assert!(rt.find("artifact-html-source").is_some());
        press(&mut rt, "toggle-artifact-preview-source");
        press(&mut rt, "./details/");
        let detail = rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap();
        assert_eq!(detail.revision, 1);
        assert!(
            matches!(&detail.preview, Some((path, ArtifactPreview::Document(page)))
            if path == "details/index.htm" && page.source == "<h2>First details</h2>")
        );
        assert!(rt.take_url_requests().is_empty());
    }

    #[test]
    fn markdown_artifact_pages_render_bundled_images_and_open_files_in_the_same_revision() {
        use raft_rune::artifacts::ArtifactFileData;
        let db = super::super::Workspace::open(":memory:").unwrap();
        let owner = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let entry = "docs/index.md";
        let chart = "assets/status chart.png";
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(2, 3, image::Rgb([23u8, 45, 67]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let files = [
            ArtifactFileData { path: entry.into(), bytes: b"# Status report\n\n![Status chart](../assets/status%20chart.png)\n\n![Remote](https://example.test/remote.png)\n\n[Details](./details.md)\n".to_vec() },
            ArtifactFileData { path: chart.into(), bytes: png.into_inner() },
            ArtifactFileData { path: "docs/details.md".into(), bytes: b"# Revision one details".to_vec() },
        ];
        let publish = |target, files| ArtifactPublication {
            target,
            title: Some("Status"),
            description: None,
            entry: Some(entry),
            note: "",
            label: "",
            files,
            delete: &[],
        };
        let (id, _) = db
            .publish_artifact(owner, publish(ArtifactTarget::Create(channel), &files))
            .unwrap();
        let link = raft_rune::references::workspace_artifact_link(
            &db.artifact_workspace_id().unwrap(),
            ArtifactReference {
                id,
                revision: Some(1),
            },
        );
        let revised = [ArtifactFileData {
            path: "docs/details.md".into(),
            bytes: format!("# Revision two details\n\nSee {link}.").into_bytes(),
        }];
        db.publish_artifact(
            owner,
            publish(ArtifactTarget::Revise { id, base: 1 }, &revised),
        )
        .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            super::super::view,
            (1200.0, 1000.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, _| {
            s.open_artifact_reference(ArtifactReference {
                id,
                revision: Some(1),
            })
        });
        press(&mut rt, "artifact-open-entry");
        assert!(rt.find("artifact-markdown-page").is_some());
        let image_rendered = |rt: &Runtime<State>| {
            let elements = rt.elements();
            elements.iter().any(|element| {
                element.path.contains("artifact-markdown-page")
                    && element.role == "image"
                    && element.label.as_deref() == Some("Status chart")
            }) && !elements
                .iter()
                .any(|element| element.text.as_deref() == Some("Status chart"))
        };
        for _ in 0..100 {
            if image_rendered(&rt) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            rt.update(|_, _| {});
            rt.frame(1.0 / 60.0);
        }
        assert!(image_rendered(&rt));
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("Remote"))
        );
        press(&mut rt, "toggle-artifact-preview-source");
        assert!(rt.find("artifact-markdown-page").is_none());
        assert!(rt.elements().iter().any(|element| {
            element
                .text
                .as_ref()
                .is_some_and(|text| text.contains("1  # Status report"))
        }));
        press(&mut rt, "toggle-artifact-preview-source");
        press(&mut rt, "./details.md");
        let detail = rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap();
        assert_eq!(detail.revision, 1);
        assert!(
            matches!(&detail.preview, Some((path, ArtifactPreview::Document(page))) if path == "docs/details.md" && page.source == "# Revision one details")
        );
        rt.update(|s, _| {
            s.open_artifact_reference(ArtifactReference {
                id,
                revision: Some(2),
            })
        });
        press(&mut rt, "artifact-open-entry");
        press(&mut rt, "./details.md");
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        press(&mut rt, &link);
        assert_eq!(
            rt.state.artifacts_page.as_ref().unwrap().history_revision(),
            Some((id, 1))
        );
        assert!(rt.take_url_requests().is_empty());
    }

    #[test]
    fn rune_reviews_csv_data_rows_and_reopens_the_table() {
        use raft_rune::artifacts::ArtifactFileData;

        let db = super::super::Workspace::open(":memory:").unwrap();
        let owner = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let files = [ArtifactFileData {
            path: "report.csv".into(),
            bytes: b"name,value\r\nfirst,\"comma, enclosed\"\r\nsecond,\"first\nsecond\"\r\n"
                .to_vec(),
        }];
        let (id, _) = db
            .publish_artifact(
                owner,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Report"),
                    description: None,
                    entry: Some("report.csv"),
                    note: "",
                    label: "",
                    files: &files,
                    delete: &[],
                },
            )
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            super::super::view,
            (1280.0, 1000.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.scroll_into_view(key.to_owned()));
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, _| {
            s.open_artifact_reference(ArtifactReference {
                id,
                revision: Some(1),
            })
        });
        press(&mut rt, "artifact-open-entry");
        assert!(rt.find("artifact-csv-table").is_some());
        assert!(rt.find("artifact-csv-row-3").is_none());
        press(&mut rt, "comment-on-csv-row-2");
        assert!(rt.find("artifact-comment-rows").is_some());
        rt.ime(rune::Ime::Commit("Check the multiline value".into()));
        press(&mut rt, "save-artifact-comment-draft");
        let draft = rt
            .state
            .db
            .artifact_review_draft(owner, id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            draft.comments[0].lines,
            Some(ArtifactRange::parse_rows("2").unwrap())
        );
        press(&mut rt, "send-artifact-review");
        let discussion = rt.state.db.artifact_discussion(owner, id).unwrap();
        let comment = &discussion.comments[0];
        let anchor = comment.lines.as_ref().unwrap();
        assert_eq!(anchor.range, ArtifactRange::parse_rows("2").unwrap());
        assert_eq!(anchor.quote, "second, first ⏎ second");
        press(
            &mut rt,
            &format!("open-artifact-comment-rows-{}", comment.id),
        );
        assert!(rt.find("artifact-csv-table").is_some());
        assert!(rt.find("artifact-anchored-preview").is_some());
        press(&mut rt, "toggle-artifact-preview-source");
        assert!(rt.find("artifact-csv-source").is_some());
        assert!(rt.find("artifact-csv-table").is_none());
    }

    #[test]
    fn rune_saves_and_edits_artifact_review_drafts_before_sending() {
        use raft_rune::artifacts::ArtifactFileData;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.sqlite3");
        let db = super::super::Workspace::open(&path).unwrap();
        let owner = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let files = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"Report".to_vec(),
        }];
        let (artifact, _) = db
            .publish_artifact(
                owner,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Report"),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &files,
                    delete: &[],
                },
            )
            .unwrap();
        let mount = |db| {
            Runtime::new(
                State::load(db).unwrap(),
                super::super::view,
                (1280.0, 1000.0),
                Env {
                    system_dark: false,
                    scale: 1.0,
                },
            )
        };
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.scroll_into_view(key.to_owned()));
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let open = |rt: &mut Runtime<State>| {
            rt.update(|s, _| {
                s.open_artifact_reference(ArtifactReference {
                    id: artifact,
                    revision: Some(1),
                })
            });
            press(rt, "show-artifact-discussion");
        };
        let mut rt = mount(db);
        open(&mut rt);
        for body in ["First review comment", "Second review comment"] {
            press(&mut rt, "start-artifact-comment");
            press(&mut rt, "artifact-comment-body");
            rt.ime(rune::Ime::Commit(body.into()));
            press(&mut rt, "save-artifact-comment-draft");
        }
        assert!(
            rt.state
                .db
                .artifact_discussion(owner, artifact)
                .unwrap()
                .comments
                .is_empty()
        );
        press(&mut rt, "artifact-review-summary");
        rt.ime(rune::Ime::Commit("**Review summary**".into()));
        rt.frame(1.0 / 60.0);
        let draft = rt
            .state
            .db
            .artifact_review_draft(owner, artifact, 1)
            .unwrap()
            .unwrap();
        assert_eq!(draft.summary, "**Review summary**");
        assert_eq!(draft.comments.len(), 2);
        let comment = draft.comments[0].id;
        drop(rt);

        let mut rt = mount(super::super::Workspace::open(&path).unwrap());
        open(&mut rt);
        press(&mut rt, &format!("edit-review-draft-{comment}"));
        rt.update(|s, _| {
            s.artifact_comment_body_mut(artifact)
                .unwrap()
                .replace_text("Edited review comment")
        });
        assert!(rt.find("post-artifact-comment").is_none());
        press(&mut rt, "save-artifact-comment-draft");
        press(&mut rt, "discard-artifact-review");
        press(&mut rt, "cancel-discard-artifact-review");
        press(&mut rt, "send-artifact-review");
        let discussion = rt.state.db.artifact_discussion(owner, artifact).unwrap();
        assert_eq!(discussion.reviews[0].body, "**Review summary**");
        assert_eq!(discussion.comments.len(), 2);
        assert_eq!(discussion.comments[0].body, "Edited review comment");
        assert!(
            discussion
                .comments
                .iter()
                .all(|comment| comment.review == Some(discussion.reviews[0].id))
        );
        assert!(
            rt.state
                .db
                .artifact_review_draft(owner, artifact, 1)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rune_artifact_comments_render_rich_text_and_allow_their_author_to_edit_and_delete() {
        use raft_rune::artifacts::ArtifactFileData;
        let db = super::super::Workspace::open(":memory:").unwrap();
        let owner = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let files = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"Report".to_vec(),
        }];
        let (artifact, _) = db
            .publish_artifact(
                owner,
                ArtifactPublication {
                    target: ArtifactTarget::Create(channel),
                    title: Some("Report"),
                    description: None,
                    entry: None,
                    note: "",
                    label: "",
                    files: &files,
                    delete: &[],
                },
            )
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            super::super::view,
            (1280.0, 920.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, _| {
            s.open_artifact_reference(ArtifactReference {
                id: artifact,
                revision: Some(1),
            })
        });
        press(&mut rt, "show-artifact-discussion");
        press(&mut rt, "start-artifact-comment");
        press(&mut rt, "rich-text-artifact-comment");
        press(&mut rt, "artifact-comment-body");
        rt.ime(rune::Ime::Commit("Review this".into()));
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| {
            s.artifact_comment_body_mut(artifact)
                .unwrap()
                .set_selection(0, 6)
        });
        press(&mut rt, "format-artifact-comment-Bold");
        press(&mut rt, "post-artifact-comment");
        let original = rt
            .state
            .db
            .artifact_discussion(owner, artifact)
            .unwrap()
            .comments
            .pop()
            .unwrap();
        assert_eq!(original.body, "**Review** this");
        assert!(rt.elements().iter().any(|element| {
            element
                .path
                .contains(&format!("artifact-comment-{}", original.id))
                && element.text.as_deref() == Some("Review this")
        }));

        press(&mut rt, &format!("edit-artifact-comment-{}", original.id));
        rt.update(|s, _| {
            s.artifact_comment_body_mut(artifact)
                .unwrap()
                .replace_text("Updated comment")
        });
        press(&mut rt, "post-artifact-comment");
        let comments = rt
            .state
            .db
            .artifact_discussion(owner, artifact)
            .unwrap()
            .comments;
        assert_eq!(comments[0].id, original.id);
        assert_eq!(comments[0].body, "Updated comment");
        assert!(comments[0].edited);
        press(&mut rt, &format!("delete-artifact-comment-{}", original.id));
        press(&mut rt, "cancel-delete-artifact-comment");
        assert!(
            rt.find(&format!("artifact-comment-{}", original.id))
                .is_some()
        );
        press(&mut rt, &format!("delete-artifact-comment-{}", original.id));
        press(&mut rt, "confirm-delete-artifact-comment");
        assert!(
            rt.state
                .db
                .artifact_discussion(owner, artifact)
                .unwrap()
                .comments
                .is_empty()
        );
    }

    #[test]
    fn desktop_publishes_using_the_checkout_base_and_updates_the_folder() {
        use raft_rune::artifacts::{ArtifactFeedback, ArtifactFileData, checkout};

        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("report-checkout");
        let db = super::super::Workspace::open(":memory:").unwrap();
        let member = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let original = [
            ArtifactFileData {
                path: "report.md".into(),
                bytes: b"Original report".to_vec(),
            },
            ArtifactFileData {
                path: "notes.txt".into(),
                bytes: b"Original notes".to_vec(),
            },
        ];
        let publication = |target, files| ArtifactPublication {
            target,
            title: Some("Report"),
            description: None,
            entry: Some("report.md"),
            note: "",
            label: "",
            files,
            delete: &[],
        };
        let (id, _) = db
            .publish_artifact(
                member,
                publication(ArtifactTarget::Create(channel), &original),
            )
            .unwrap();
        checkout::pull(&db, member, id, 1, &folder).unwrap();
        let updated = [ArtifactFileData {
            path: "report.md".into(),
            bytes: b"Updated report".to_vec(),
        }];
        db.publish_artifact(
            member,
            publication(ArtifactTarget::Revise { id, base: 1 }, &updated),
        )
        .unwrap();
        fs::write(folder.join("notes.txt"), b"Updated notes").unwrap();
        let reviewer = db.register_agent("reviewer", "Reviewer").unwrap();
        db.post_artifact_comment(
            reviewer,
            id,
            Some(2),
            ArtifactFeedback {
                body: "Check the updated notes",
                path: Some("notes.txt"),
                reply_to: None,
                lines: None,
                images: &[],
            },
        )
        .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            super::super::view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| {
            s.open_artifact_reference(ArtifactReference {
                id,
                revision: Some(2),
            });
            s.begin_artifact_publish(ArtifactTarget::Revise { id, base: 2 }, folder.clone(), tx);
        });
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.update(|_, tx| tx.scroll_into_view(key.to_owned()));
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "publish-artifact");
        assert!(rt.find("held-artifact-feedback").is_some());
        assert_eq!(rt.state.db.artifact(member, id).unwrap().latest, 2);
        assert_eq!(read_checkout(&folder).unwrap().unwrap().version, 1);
        press(&mut rt, "mark-held-artifact-feedback-read");
        assert!(rt.find("held-artifact-feedback").is_none());
        press(&mut rt, "publish-artifact");
        assert!(rt.state.error.is_none(), "{:?}", rt.state.error);
        assert_eq!(rt.state.db.artifact(member, id).unwrap().latest, 3);
        assert_eq!(
            fs::read(folder.join("report.md")).unwrap(),
            b"Updated report"
        );
        assert_eq!(
            fs::read(folder.join("notes.txt")).unwrap(),
            b"Updated notes"
        );
        assert_eq!(read_checkout(&folder).unwrap().unwrap().version, 3);
    }

    #[test]
    fn desktop_publishes_and_previews_an_artifact_revision() {
        let directory = tempfile::tempdir().unwrap();
        let report = directory.path().join("report.md");
        fs::write(&report, "Initial report").unwrap();
        let state = State::load(super::super::Workspace::open(":memory:").unwrap()).unwrap();
        let mut rt = Runtime::new(
            state,
            super::super::view,
            (1000.0, 700.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            rt.frame(0.0);
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "show-artifacts");
        rt.update(|s, tx| {
            s.begin_artifact_publish(
                ArtifactTarget::Create(s.active),
                directory.path().to_owned(),
                tx,
            );
        });
        press(&mut rt, "publish-artifact");
        let id = rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap()
            .id;
        press(&mut rt, "toggle-artifact-settlement");
        assert!(
            rt.state
                .db
                .artifact(rt.state.local_member.id, id)
                .unwrap()
                .is_settled()
        );
        assert!(rt.find("artifact-settlement-status").is_some());
        fs::write(report, "Updated report").unwrap();
        rt.update(|s, tx| {
            s.begin_artifact_publish(
                ArtifactTarget::Revise { id, base: 1 },
                directory.path().to_owned(),
                tx,
            );
        });
        press(&mut rt, "publish-artifact");
        assert!(rt.find("artifact-version-2").is_some());
        assert_eq!(
            rt.state
                .db
                .artifact(rt.state.local_member.id, id)
                .unwrap()
                .status(),
            "Working again"
        );
        press(&mut rt, "artifact-version-1");
        press(&mut rt, "artifact-open-entry");
        assert!(rt.find("artifact-preview").is_some());
        let detail = rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap();
        assert!(
            matches!(&detail.preview, Some((_, ArtifactPreview::Document(page))) if page.source == "Initial report")
        );
        press(&mut rt, "comment-on-artifact-file");
        let image = directory.path().join("figures.png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([1u8, 2, 3]))
            .save(&image)
            .unwrap();
        rt.update(|s, _| s.attach_artifact_comment_images(std::slice::from_ref(&image)));
        assert!(rt.state.error.is_none());
        rt.frame(0.0);
        assert!(rt.find("remove-comment-image-0").is_some());
        rt.ime(rune::Ime::Commit("Check the original figures".into()));
        press(&mut rt, "artifact-comment-lines");
        rt.ime(rune::Ime::Commit("1".into()));
        press(&mut rt, "post-artifact-comment");
        let comments = &rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap()
            .discussion
            .comments;
        assert_eq!(comments[0].path.as_deref(), Some("report.md"));
        assert_eq!(comments[0].revision, 1);
        let image_id = comments[0].images[0].id;
        let export = directory.path().join("figures-export.png");
        rt.state
            .export_artifact_comment_image(id, image_id, &export)
            .unwrap();
        assert_eq!(fs::read(export).unwrap(), fs::read(image).unwrap());
        let thread = comments[0].id;
        assert_eq!(comments[0].lines.as_ref().unwrap().range.start, 1);
        press(&mut rt, &format!("open-artifact-comment-lines-{thread}"));
        assert!(rt.find("artifact-anchored-preview").is_some());
        let detail = rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap();
        assert_eq!(detail.revision, 1);
        assert!(
            matches!(&detail.preview, Some((_, ArtifactPreview::Text(text))) if text == "Initial report")
        );
        press(&mut rt, "show-artifact-discussion");
        press(&mut rt, &format!("preview-comment-image-{image_id}"));
        assert!(rt.find("comment-image-preview").is_some());
        press(&mut rt, &format!("preview-comment-image-{image_id}"));
        press(&mut rt, &format!("resolve-artifact-{thread}"));
        let discussion = &rt
            .state
            .artifacts_page
            .as_ref()
            .unwrap()
            .detail
            .as_ref()
            .unwrap()
            .discussion;
        assert!(discussion.comments[0].resolved_by.is_some());
        press(&mut rt, "artifact-version-2");
        assert!(rt.find(&format!("artifact-thread-{thread}")).is_none());
        let output = directory.path().join("export.md");
        rt.state
            .export_artifact_file(id, 2, "report.md", &output)
            .unwrap();
        assert_eq!(fs::read_to_string(output).unwrap(), "Updated report");
        rt.update(|s, _| {
            let reviewer =
                s.db.register_agent("artifact-reviewer", "Reviewer")
                    .unwrap();
            let feedback = |body| raft_rune::artifacts::ArtifactFeedback {
                body,
                path: None,
                reply_to: None,
                lines: None,
                images: &[],
            };
            s.db.post_artifact_comment(
                reviewer,
                id,
                Some(1),
                feedback("Feedback on the first revision"),
            )
            .unwrap();
            s.db.post_artifact_comment(
                reviewer,
                id,
                Some(2),
                feedback("Feedback on the second revision"),
            )
            .unwrap();
            s.refresh_workspace_views().unwrap();
        });
        press(&mut rt, "show-inbox");
        press(&mut rt, "inbox-unread");
        assert_eq!(rt.state.artifact_notices.len(), 2);
        let first = rt
            .state
            .artifact_notices
            .iter()
            .find(|notice| notice.revision == 1)
            .unwrap()
            .id;
        press(&mut rt, &format!("open-artifact-notice-{first}"));
        assert!(rt.find("artifact-discussion").is_some());
        assert_eq!(
            rt.state
                .artifacts_page
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .revision,
            1
        );
        assert_eq!(rt.state.artifact_notices.len(), 1);
        assert_eq!(rt.state.artifact_notices[0].revision, 2);
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        press(&mut rt, "copy-artifact-version-link");
        let pinned = format!("artifact:{id}:v1");
        let identity = &rt.state.workspace_identity;
        assert_eq!(
            clipboard.text().unwrap().as_str(),
            format!("raft-local:workspace/{identity}/artifact/{id}/1")
        );
        press(&mut rt, "copy-artifact-link");
        let latest = format!("artifact:{id}");
        assert_eq!(
            clipboard.text().unwrap().as_str(),
            format!(
                "raft-local:workspace/{}/artifact/{id}",
                rt.state.workspace_identity
            )
        );
        let channel = rt.state.active;
        let post = rt
            .state
            .db
            .post_message(
                channel,
                None,
                &format!("Original {pinned} and current {latest}."),
            )
            .unwrap();
        press(&mut rt, &format!("channel-{channel}"));
        press(&mut rt, &format!("message-{channel}"));
        rt.ime(rune::Ime::Commit("See artifact #".into()));
        press(&mut rt, &format!("suggest-artifact-{id}"));
        assert_eq!(
            rt.state.drafts[&(channel, None)].text,
            format!("See {latest} ")
        );
        press(&mut rt, &format!("raft-local:artifact/{id}/1"));
        assert_eq!(
            rt.state
                .artifacts_page
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .revision,
            1
        );
        press(&mut rt, &format!("channel-{channel}"));
        press(&mut rt, &format!("raft-local:artifact/{id}"));
        assert_eq!(
            rt.state
                .artifacts_page
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .revision,
            2
        );
        press(&mut rt, "show-artifact-backlinks");
        assert!(rt.find("artifact-backlinks").is_some());
        press(&mut rt, &format!("artifact-backlink-message-{post}"));
        assert!(rt.state.artifacts_page.is_none());
        assert!(rt.find(&format!("post-true-{post}")).is_some());
        press(&mut rt, &format!("raft-local:artifact/{id}"));
        press(&mut rt, "show-artifact-management");
        press(&mut rt, "change-artifact-visibility");
        press(&mut rt, "confirm-artifact-management");
        let member = rt.state.local_member.id;
        assert!(rt.state.db.artifact(member, id).unwrap().workspace_wide);
        press(&mut rt, "change-artifact-visibility");
        press(&mut rt, "confirm-artifact-management");
        assert!(!rt.state.db.artifact(member, id).unwrap().workspace_wide);
        press(&mut rt, "delete-artifact");
        press(&mut rt, "cancel-artifact-management");
        assert!(rt.state.db.artifact(member, id).is_ok());
        press(&mut rt, "delete-artifact");
        press(&mut rt, "confirm-artifact-management");
        assert!(rt.state.db.artifact(member, id).is_err());
    }
}
