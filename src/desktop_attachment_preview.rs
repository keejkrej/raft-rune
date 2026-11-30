mod diff;
mod xlsx;

use raft_rune::workspace::ATTACHMENT_LIMIT;
use rune::{Color, El, Image, ImageLimits, ScrollSpec, SurfaceFit, Tx};

use super::{
    State, button, button_face, col,
    desktop_artifacts::{csv_preview, pdf, text_preview},
    el, ink, is_preview_image, label, line, markdown_body, muted, paper, row, sidebar_color,
};

pub(super) enum FilePreview {
    Text(String),
    Markdown(String),
    Image(Image),
    Csv(csv_preview::Table),
    Diff(diff::Preview),
    Excel(xlsx::Preview),
    Pdf(Box<pdf::Page>),
    Unavailable,
}

pub(super) struct PostedPreview {
    pub id: i64,
    name: String,
    content: FilePreview,
}

impl State {
    pub(super) fn load_file_preview(
        &self,
        id: i64,
        name: &str,
        width: f32,
    ) -> rusqlite::Result<FilePreview> {
        const TEXT_LIMIT: usize = 16 * 1024;
        if name.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.eq_ignore_ascii_case("diff") || ext.eq_ignore_ascii_case("patch")
        }) {
            let bytes = self.db.attachment_prefix(id, diff::BYTE_LIMIT + 1)?;
            return Ok(match diff::Preview::read(&bytes) {
                Some(diff) => FilePreview::Diff(diff),
                None => text_preview(&bytes, TEXT_LIMIT)
                    .map_or(FilePreview::Unavailable, FilePreview::Text),
            });
        }
        if name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("xlsx"))
        {
            let bytes = self.db.attachment_prefix(id, xlsx::FILE_LIMIT + 1)?;
            return Ok(FilePreview::Excel(xlsx::Preview::open(
                bytes,
                self.pdf_preview_waker.clone(),
            )));
        }
        let head = self.db.attachment_prefix(id, TEXT_LIMIT + 1)?;
        let image = is_preview_image(&head);
        let pdf = pdf::is_pdf(name, &head);
        let csv = raft_rune::artifacts::is_csv_path(name);
        if image || pdf || csv {
            let bytes = self.db.attachment_prefix(id, ATTACHMENT_LIMIT + 1)?;
            if bytes.len() > ATTACHMENT_LIMIT {
                return Ok(FilePreview::Unavailable);
            }
            if image {
                return Ok(FilePreview::Image(
                    self.images.load_scaled_with_limits(
                        bytes,
                        width,
                        2.0,
                        ImageLimits::new()
                            .with_max_pixels(20_000_000)
                            .with_max_alloc(80_000_000),
                    ),
                ));
            }
            if pdf {
                return Ok(FilePreview::Pdf(Box::new(pdf::Page::new(
                    bytes,
                    self.pdf_preview_waker.clone(),
                    None,
                ))));
            }
            if let Ok(table) = csv_preview::Table::new(bytes) {
                return Ok(FilePreview::Csv(table));
            }
        }
        let markdown = name.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        });
        Ok(match text_preview(&head, TEXT_LIMIT) {
            Some(text) if markdown => FilePreview::Markdown(text),
            Some(text) => FilePreview::Text(text),
            None => FilePreview::Unavailable,
        })
    }

    pub(super) fn open_posted_preview(&mut self, id: i64, name: &str, tx: &mut Tx) {
        match self.load_file_preview(id, name, 880.0) {
            Ok(content) => {
                self.error = None;
                self.attachment_preview = Some(PostedPreview {
                    id,
                    name: name.into(),
                    content,
                });
                tx.focus_when_shown("close-attachment-preview", false);
            }
            Err(error) => self.error = Some(format!("Could not open the attachment. {error}")),
        }
    }

    fn file_preview_mut(&mut self, id: i64) -> Option<&mut FilePreview> {
        if let Some(preview) = &mut self.attachment_preview
            && preview.id == id
        {
            return Some(&mut preview.content);
        }
        self.channel_files
            .as_mut()?
            .preview
            .as_mut()
            .filter(|(selected, _)| *selected == id)
            .map(|(_, content)| content)
    }

    pub(super) fn page_attachment_pdf(&mut self, id: i64, number: usize) {
        if let Some(FilePreview::Pdf(pdf)) = self.file_preview_mut(id) {
            pdf.open(number);
        }
    }

    pub(super) fn toggle_attachment_pdf_text(&mut self, id: i64) {
        if let Some(FilePreview::Pdf(pdf)) = self.file_preview_mut(id) {
            pdf.toggle_text();
        }
    }

    pub(super) fn page_attachment_csv(&mut self, id: i64, row: u32) {
        if let Some(preview) = self.file_preview_mut(id)
            && let FilePreview::Csv(table) = preview
            && table.load_page_at(row).is_err()
        {
            *preview = FilePreview::Unavailable;
        }
    }

    pub(super) fn select_attachment_sheet(&mut self, id: i64, sheet: usize) {
        if let Some(FilePreview::Excel(preview)) = self.file_preview_mut(id)
            && let Some(workbook) = preview.workbook_mut()
        {
            workbook.select(sheet);
        }
    }

    pub(super) fn page_attachment_sheet(&mut self, id: i64, page: usize) {
        if let Some(FilePreview::Excel(preview)) = self.file_preview_mut(id)
            && let Some(workbook) = preview.workbook_mut()
        {
            workbook.page(page);
        }
    }

    pub(super) fn select_attachment_diff(&mut self, id: i64, file: usize, page: usize) {
        if let Some(FilePreview::Diff(diff)) = self.file_preview_mut(id) {
            diff.select(file, page);
        }
    }

    pub(super) fn poll_attachment_previews(&mut self) -> bool {
        let posted = self
            .attachment_preview
            .as_mut()
            .map(|preview| &mut preview.content);
        let channel = self
            .channel_files
            .as_mut()
            .and_then(|panel| panel.preview.as_mut())
            .map(|(_, preview)| preview);
        let mut redraw = false;
        for preview in posted.into_iter().chain(channel) {
            redraw |= match preview {
                FilePreview::Pdf(pdf) => pdf.poll(&self.images),
                FilePreview::Excel(book) => book.poll(),
                _ => false,
            };
        }
        redraw
    }
}

pub(super) fn content(
    s: &State,
    preview: &FilePreview,
    id: i64,
    name: &str,
    image_key: &str,
) -> El {
    let scroll = || col().grow(1.0).min_h(0.0).scroll(ScrollSpec::default());
    match preview {
        FilePreview::Image(image) if image.error().is_none() => el()
            .key(image_key)
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .role("img")
            .label(name)
            .fill(sidebar_color())
            .radius(6.0)
            .pixels_fit(image.pixels(), SurfaceFit::Fit),
        FilePreview::Text(text) => scroll().child(label(text.clone(), ink()).selectable(true)),
        FilePreview::Markdown(text) => scroll().child(markdown_body(s, s.active, text)),
        FilePreview::Csv(table) => scroll().child(table.attachment_view(id)),
        FilePreview::Diff(diff) => scroll().child(diff.view(id)),
        FilePreview::Excel(workbook) => scroll().child(workbook.view(id)),
        FilePreview::Pdf(pdf) => scroll().child(pdf.attachment_view(id)),
        _ => label("Preview unavailable for this file.", muted()),
    }
}

pub(super) fn overlay(s: &State, preview: &PostedPreview) -> El {
    let id = preview.id;
    let name = preview.name.clone();
    row()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .padding(24.0)
        .items_center()
        .justify_center()
        .fill(Color::BLACK.alpha(0.42))
        .child(
            col()
                .key("attachment-preview")
                .role("dialog")
                .label("Attachment preview")
                .modal(true, |s: &mut State| s.attachment_preview = None)
                .w_full()
                .max_w(880.0)
                .h_full()
                .min_h(0.0)
                .padding(16.0)
                .gap(12.0)
                .fill(paper())
                .border(1.0, line())
                .radius(10.0)
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .child(label(name.clone(), ink()).grow(1.0).min_w(0.0).truncate())
                        .child(button("save-preview-attachment", "Save file", move |s| {
                            s.export_attachment(id, &name)
                        }))
                        .child(button_face("close-attachment-preview", "Close").on_press(
                            |s: &mut State| {
                                s.attachment_preview = None;
                            },
                        )),
                )
                .child(content(
                    s,
                    &preview.content,
                    id,
                    &preview.name,
                    "posted-file-image",
                )),
        )
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;
    use crate::{Workspace, view, workspace::PendingAttachment};

    #[test]
    fn posted_markdown_and_csv_open_from_the_message_and_return_to_it() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let message = db
            .send_with_attachments(
                channel,
                None,
                "Files for review",
                &[
                    PendingAttachment {
                        name: "notes.md".into(),
                        bytes: b"# Review notes\n\nA **formatted** paragraph".to_vec(),
                    },
                    PendingAttachment {
                        name: "items.csv".into(),
                        bytes: b"Item,Count\nApples,2\n".to_vec(),
                    },
                ],
                false,
            )
            .unwrap();
        let files = db.channel_files(channel).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1050.0, 760.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..30 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(
            &mut rt,
            &format!("export-true-{}-preview", files[0].attachment.id),
        );
        assert!(rt.find("attachment-preview").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("Review notes"))
        );
        press(&mut rt, "close-attachment-preview");
        assert!(rt.find("attachment-preview").is_none());
        assert!(rt.find(&format!("post-true-{message}")).is_some());
        press(
            &mut rt,
            &format!("export-true-{}-preview", files[1].attachment.id),
        );
        assert!(rt.find("artifact-csv-table").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("Apples"))
        );
        press(&mut rt, "close-attachment-preview");
        assert!(rt.state.attachment_preview.is_none());
    }
}
