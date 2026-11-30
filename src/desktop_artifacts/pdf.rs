use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, OnceLock, Weak,
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    time::Duration,
};

use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::InterpreterSettings,
    hayro_syntax::{LoadPdfError, Pdf},
    vello_cpu::color::palette::css::WHITE,
};
use raft_rune::{
    artifacts::{ArtifactRange, ArtifactRangeKind},
    pdf_text,
};
use rune::{El, Image, ImageCache, TextEdit, Waker, text_input};

use super::{State, SurfaceFit, button, col, el, ink, label, line, muted, row, type_};

const MAX_EDGE: f32 = 1_600.0;

pub(crate) fn is_pdf(path: &str, bytes: &[u8]) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("pdf"))
        || bytes.starts_with(b"%PDF-")
}

pub(crate) struct Page {
    bytes: Arc<Vec<u8>>,
    wake: Option<Waker>,
    number: usize,
    count: Option<usize>,
    input: TextEdit,
    content: Content,
    show_text: bool,
    selection: Option<ArtifactRange>,
    anchor: Option<ArtifactRange>,
}

enum Content {
    Loading(Receiver<Reply>),
    Ready {
        picture: Image,
        height: f32,
        text: String,
    },
    Busy,
    Error(&'static str),
}

impl Page {
    pub(crate) fn new(bytes: Vec<u8>, wake: Option<Waker>, anchor: Option<ArtifactRange>) -> Self {
        let bytes = Arc::new(bytes);
        let number = match anchor.map(|range| range.kind) {
            Some(ArtifactRangeKind::PdfText { page }) => page.max(1) as usize,
            _ => 1,
        };
        let content = request(&bytes, number, wake.clone());
        Self {
            bytes,
            wake,
            number,
            count: None,
            input: TextEdit::new(number.to_string()),
            content,
            show_text: anchor.is_some(),
            selection: None,
            anchor,
        }
    }

    pub(crate) fn open(&mut self, number: usize) -> bool {
        if matches!(self.content, Content::Loading(_))
            || number == 0
            || self.count.is_some_and(|count| number > count)
        {
            return false;
        }
        let changed = self.number != number;
        self.number = number;
        self.selection = None;
        if self.anchor.is_some_and(|anchor| {
            anchor.kind
                != (ArtifactRangeKind::PdfText {
                    page: number as u32,
                })
        }) {
            self.anchor = None;
        }
        self.input.replace_text(number.to_string());
        self.content = request(&self.bytes, number, self.wake.clone());
        changed
    }

    pub(super) fn input(&mut self) -> &mut TextEdit {
        &mut self.input
    }

    pub(super) fn input_page(&self) -> Option<usize> {
        let number = self.input.text.trim().parse().ok()?;
        (number >= 1 && self.count.is_some_and(|count| number <= count)).then_some(number)
    }

    pub(crate) fn poll(&mut self, images: &ImageCache) -> bool {
        let Content::Loading(receiver) = &self.content else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(reply) => reply,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                self.content = Content::Error("The PDF preview worker stopped.");
                return true;
            }
        };
        self.count = result.count.or(self.count);
        self.content = match result.raster {
            Ok(raster) => {
                let height =
                    (640.0 * raster.height as f32 / raster.width as f32).clamp(120.0, 860.0);
                Content::Ready {
                    picture: images.rgba(raster.width, raster.height, raster.rgba),
                    height,
                    text: raster.text,
                }
            }
            Err(message) => Content::Error(message),
        };
        true
    }

    fn select(&mut self, bytes: std::ops::Range<usize>) {
        let Content::Ready { text, .. } = &self.content else {
            return;
        };
        let Some(selected) = text.get(bytes.clone()).filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let start = text[..bytes.start].chars().count() as u32 + 1;
        self.selection = Some(ArtifactRange {
            start,
            end: start + selected.chars().count() as u32 - 1,
            kind: ArtifactRangeKind::PdfText {
                page: self.number as u32,
            },
        });
    }

    pub(super) fn view(&self, id: i64, revision: i64, path: &str, editable: bool) -> El {
        let mut panel = col().key("artifact-pdf-page").gap(8.0);
        if let Some(count) = self.count {
            let number = self.number;
            let pending = matches!(self.content, Content::Loading(_));
            let mut controls = row()
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(
                    button("artifact-pdf-previous", "Previous page", move |s| {
                        s.open_artifact_pdf_page(number.saturating_sub(1));
                    })
                    .disabled(pending || number <= 1),
                )
                .child(
                    button("artifact-pdf-next", "Next page", move |s| {
                        s.open_artifact_pdf_page(number.saturating_add(1));
                    })
                    .disabled(pending || number >= count),
                )
                .child(label(format!("Page {number} of {count}"), muted()))
                .child(
                    text_input(&self.input, type_::BODY)
                        .key("artifact-pdf-page-number")
                        .label("Go to page")
                        .single_line()
                        .w(64.0)
                        .h(34.0)
                        .px(8.0)
                        .color(ink())
                        .border(1.0, line())
                        .radius(6.0)
                        .on_edit(|s: &mut State| s.artifact_pdf_mut().unwrap().input())
                        .on_submit(|s: &mut State, _| s.jump_to_artifact_pdf_page()),
                )
                .child(
                    button("artifact-pdf-go", "Go", State::jump_to_artifact_pdf_page)
                        .disabled(pending || self.input_page().is_none()),
                );
            if matches!(self.content, Content::Ready { .. }) {
                controls = controls.child(button(
                    "toggle-artifact-pdf-text",
                    if self.show_text {
                        "Page image"
                    } else {
                        "Page text"
                    },
                    |s| {
                        if let Some(pdf) = s.artifact_pdf_mut() {
                            pdf.show_text = !pdf.show_text;
                            pdf.selection = None;
                        }
                    },
                ));
            }
            panel = panel.child(controls);
        }
        let content = match &self.content {
            Content::Loading(_) => {
                label("Rendering PDF page…", muted()).key("artifact-pdf-loading")
            }
            Content::Ready { text, .. } if self.show_text => {
                self.text_view(id, revision, path, text, editable)
            }
            Content::Ready { picture, .. } if !picture.is_ready() => {
                label("Rendering PDF page…", muted()).key("artifact-pdf-loading")
            }
            Content::Ready {
                picture, height, ..
            } => el()
                .key("artifact-pdf-picture")
                .w_full()
                .h(*height)
                .role("img")
                .label(format!("PDF page {}", self.number))
                .pixels_fit(picture.pixels(), SurfaceFit::Fit),
            Content::Error(message) => label(*message, muted()).key("artifact-pdf-error"),
            Content::Busy => col()
                .gap(6.0)
                .child(label("The PDF preview worker is busy.", muted()))
                .child(row().child(button("artifact-pdf-retry", "Retry page", |s| {
                    if let Some(pdf) = s.artifact_pdf_mut() {
                        pdf.open(pdf.number);
                    }
                }))),
        };
        panel.child(content)
    }

    pub(crate) fn attachment_view(&self, attachment: i64) -> El {
        let number = self.number;
        let mut panel = col().key("attachment-pdf").gap(8.0);
        if let Some(count) = self.count {
            let busy = matches!(self.content, Content::Loading(_));
            let mut controls = row()
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(
                    button("attachment-pdf-previous", "Previous page", move |s| {
                        s.page_attachment_pdf(attachment, number.saturating_sub(1));
                    })
                    .disabled(busy || number <= 1),
                )
                .child(label(format!("Page {number} of {count}"), muted()))
                .child(
                    button("attachment-pdf-next", "Next page", move |s| {
                        s.page_attachment_pdf(attachment, number.saturating_add(1));
                    })
                    .disabled(busy || number >= count),
                );
            if matches!(self.content, Content::Ready { .. }) {
                controls = controls.child(button(
                    "toggle-attachment-pdf-text",
                    if self.show_text {
                        "Page image"
                    } else {
                        "Page text"
                    },
                    move |s| s.toggle_attachment_pdf_text(attachment),
                ));
            }
            panel = panel.child(controls);
        }
        panel.child(match &self.content {
            Content::Ready { text, .. } if self.show_text => {
                if text.is_empty() {
                    label("This page has no extractable text.", muted())
                } else {
                    label(text.clone(), ink())
                        .key("attachment-pdf-text")
                        .selectable(true)
                }
            }
            Content::Ready {
                picture, height, ..
            } if picture.is_ready() => el()
                .key("attachment-pdf-picture")
                .w_full()
                .h(*height)
                .role("img")
                .label(format!("PDF page {number}"))
                .pixels_fit(picture.pixels(), SurfaceFit::Fit),
            Content::Error(message) => label(*message, muted()),
            Content::Busy => button("attachment-pdf-retry", "Retry page", move |s| {
                s.page_attachment_pdf(attachment, number);
            }),
            _ => label("Rendering PDF page…", muted()),
        })
    }

    pub(crate) fn toggle_text(&mut self) {
        self.show_text = !self.show_text;
        self.selection = None;
    }

    fn text_view(&self, id: i64, revision: i64, path: &str, text: &str, editable: bool) -> El {
        if text.is_empty() {
            return label("This page has no extractable text.", muted());
        }
        let key = format!("artifact-pdf-text-{id}-{revision}-{}-{path}", self.number);
        let selection_key = key.clone();
        let mut view = col().gap(6.0);
        if let Some(range) = self.anchor
            && let Some(quote) = pdf_text::quote(text, range.start, range.end)
        {
            view = view.child(
                label(quote, ink())
                    .key("artifact-pdf-anchored-text")
                    .padding(8.0)
                    .border(1.0, line())
                    .radius(6.0),
            );
        }
        view = view.child(
            label(text.to_owned(), ink())
                .key(key)
                .selectable(true)
                .on_selection_change(move |s: &mut State, change, _| {
                    if let Some(part) = change.selection().and_then(|selection| {
                        selection.texts().iter().find(|part| {
                            part.key() == Some(selection_key.as_str()) && part.is_selected()
                        })
                    }) && let Some(pdf) = s.artifact_pdf_mut()
                    {
                        pdf.select(part.range());
                    }
                }),
        );
        if editable && let Some(range) = self.selection {
            let path = path.to_owned();
            view = view.child(
                super::button_face("comment-on-pdf-text", "Comment on selection")
                    .on_press_tx(move |s: &mut State, tx| s.comment_on_pdf_text(&path, range, tx)),
            );
        }
        view
    }
}

struct Job {
    bytes: Weak<Vec<u8>>,
    number: usize,
    done: mpsc::Sender<Reply>,
    wake: Option<Waker>,
}

struct Reply {
    count: Option<usize>,
    raster: Result<Raster, &'static str>,
}

struct Raster {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    text: String,
}

fn request(bytes: &Arc<Vec<u8>>, number: usize, wake: Option<Waker>) -> Content {
    static WORKER: OnceLock<std::io::Result<SyncSender<Job>>> = OnceLock::new();
    let Ok(worker) = WORKER.get_or_init(|| {
        let (sender, jobs) = mpsc::sync_channel(4);
        std::thread::Builder::new()
            .name("raft-pdf-preview".into())
            .spawn(move || render_jobs(jobs))?;
        Ok(sender)
    }) else {
        return Content::Error("Could not start the PDF preview worker.");
    };
    let (done, result) = mpsc::channel();
    match worker.try_send(Job {
        bytes: Arc::downgrade(bytes),
        number,
        done,
        wake,
    }) {
        Ok(()) => Content::Loading(result),
        Err(TrySendError::Full(_)) => Content::Busy,
        Err(TrySendError::Disconnected(_)) => Content::Error("The PDF preview worker stopped."),
    }
}

fn render_jobs(jobs: Receiver<Job>) {
    let mut document: Option<(Arc<Vec<u8>>, Pdf)> = None;
    loop {
        let job = if document.is_some() {
            match jobs.recv_timeout(Duration::from_secs(10)) {
                Ok(job) => job,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    document = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else if let Ok(job) = jobs.recv() {
            job
        } else {
            return;
        };
        let Some(bytes) = job.bytes.upgrade() else {
            continue;
        };
        // The renderer owns the parsed document. Rune only receives page pixels.
        let response = catch_unwind(AssertUnwindSafe(|| {
            if document
                .as_ref()
                .is_none_or(|(loaded, _)| !Arc::ptr_eq(loaded, &bytes))
            {
                document = None;
                let pdf = match Pdf::new(bytes.clone()) {
                    Ok(pdf) => pdf,
                    Err(error) => return Reply {
                        count: None,
                        raster: Err(match error {
                            LoadPdfError::Decryption(_) => "This PDF is locked. Save it to open it with its password.",
                            LoadPdfError::Invalid => "Could not open this PDF. Save the file to open it in a PDF reader.",
                        }),
                    },
                };
                document = Some((bytes, pdf));
            }
            let (_, pdf) = document.as_ref().unwrap();
            Reply {
                count: Some(pdf.pages().len()).filter(|&count| count > 0),
                raster: render_page(pdf, job.number),
            }
        }))
        .unwrap_or_else(|_| {
            document = None;
            Reply {
                count: None,
                raster: Err("Could not render this PDF page."),
            }
        });
        if job.done.send(response).is_ok()
            && let Some(wake) = job.wake
        {
            wake();
        }
    }
}

fn render_page(pdf: &Pdf, number: usize) -> Result<Raster, &'static str> {
    let page = pdf
        .pages()
        .get(number - 1)
        .ok_or("This PDF has no page to show.")?;
    let (width, height) = page.render_dimensions();
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err("This PDF page has invalid dimensions.");
    }
    let scale = (MAX_EDGE / width.max(height)).min(2.0);
    if width.min(height) * scale < 1.0 {
        return Err("This PDF page is too narrow to preview.");
    }
    let picture = hayro::render(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    Ok(Raster {
        width: picture.width().into(),
        height: picture.height().into(),
        rgba: picture.data_as_u8_slice().to_vec(),
        text: catch_unwind(AssertUnwindSafe(|| pdf_text::page_text(pdf, number as u32)))
            .ok()
            .flatten()
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use std::{io::Write, time::Instant};

    use raft_rune::artifacts::{
        ArtifactFileData, ArtifactPublication, ArtifactReference, ArtifactTarget,
    };
    use rune::{Env, Runtime};

    use super::{Content, Duration, State};
    use crate::Workspace;

    fn two_page_pdf() -> Vec<u8> {
        let stream = |commands: &str| {
            format!(
                "<< /Length {} >>\nstream\n{commands}\nendstream",
                commands.len() + 1
            )
        };
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Count 2 /Kids [3 0 R 5 0 R] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 120] /Resources << /Font << /F1 7 0 R >> >> /Contents 4 0 R >>".into(),
            stream("1 0 0 rg 10 10 80 100 re f 0 g BT /F1 9 Tf 12 100 Td (First page text) Tj ET"),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 120] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".into(),
            stream("0 0 1 rg 10 10 80 100 re f 0 g BT /F1 9 Tf 12 100 Td (Second page text) Tj ET"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        let mut document = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(document.len());
            writeln!(document, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
        }
        let xref = document.len();
        writeln!(document, "xref\n0 8\n0000000000 65535 f ").unwrap();
        for offset in offsets {
            writeln!(document, "{offset:010} 00000 n ").unwrap();
        }
        writeln!(
            document,
            "trailer\n<< /Size 8 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
        )
        .unwrap();
        document
    }

    #[test]
    fn posted_pdf_preview_pages_and_exposes_selectable_text() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        db.send_with_attachments(
            channel,
            None,
            "Report",
            &[crate::workspace::PendingAttachment {
                name: "report.pdf".into(),
                bytes: two_page_pdf(),
            }],
            false,
        )
        .unwrap();
        let attachment = db.channel_files(channel).unwrap()[0].attachment.id;
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            crate::view,
            (1100.0, 780.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| s.open_posted_preview(attachment, "report.pdf", tx));
        let wait_for_page = |rt: &mut Runtime<State>, expected: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                rt.update(|s, _| {
                    s.poll_attachment_previews();
                });
                rt.frame(1.0 / 60.0);
                if rt.find("attachment-pdf-picture").is_some()
                    && rt
                        .elements()
                        .iter()
                        .any(|element| element.text.as_deref() == Some(expected))
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Attachment PDF page did not render"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for_page(&mut rt, "Page 1 of 2");
        let press = |rt: &mut Runtime<State>, key: &str| {
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "attachment-pdf-next");
        wait_for_page(&mut rt, "Page 2 of 2");
        press(&mut rt, "toggle-attachment-pdf-text");
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("Second page text"))
        );
    }

    #[test]
    fn rune_pdf_pages_follow_the_selected_revision_and_allow_paging_after_a_failure() {
        let db = Workspace::open(":memory:").unwrap();
        let member = db.local_member().unwrap().id;
        let channel = db.channels().unwrap()[0].id;
        let original = [ArtifactFileData {
            path: "report.pdf".into(),
            bytes: two_page_pdf(),
        }];
        let damaged = [ArtifactFileData {
            path: "report.pdf".into(),
            bytes: b"%PDF-invalid".to_vec(),
        }];
        let publish = |target, files: &[ArtifactFileData]| {
            db.publish_artifact(
                member,
                ArtifactPublication {
                    target,
                    title: Some("Report"),
                    description: None,
                    entry: Some("report.pdf"),
                    note: "",
                    label: "",
                    files,
                    delete: &[],
                },
            )
            .unwrap()
        };
        let (id, _) = publish(ArtifactTarget::Create(channel), &original);
        publish(ArtifactTarget::Revise { id, base: 1 }, &damaged);
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            crate::view,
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
        let wait_for = |rt: &mut Runtime<State>, condition: fn(&mut Runtime<State>) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !condition(rt) {
                assert!(
                    Instant::now() < deadline,
                    "PDF page never finished rendering"
                );
                std::thread::sleep(Duration::from_millis(10));
                rt.update(|s, _| {
                    s.poll_artifact_pdf_page();
                });
                rt.frame(1.0 / 60.0);
            }
        };
        let ready = |rt: &mut Runtime<State>| {
            matches!(&rt.state.artifact_pdf_mut().unwrap().content,
            Content::Ready { picture, .. } if picture.pixels().to_rgba().is_some_and(
                |(width, height, _)| (width, height) == (200, 240)
            ))
        };
        let check_page = |rt: &mut Runtime<State>, number, color: [u8; 4]| {
            let pdf = rt.state.artifact_pdf_mut().unwrap();
            assert_eq!(pdf.count, Some(2));
            assert_eq!(pdf.number, number);
            let Content::Ready { picture, .. } = &pdf.content else {
                panic!("Page unavailable")
            };
            let (_, _, raster) = picture.pixels().to_rgba().unwrap();
            let center = (120 * 200 + 100) * 4;
            assert_eq!(&raster[center..center + 4], &color);
        };

        rt.update(|s, _| {
            s.open_artifact_reference(ArtifactReference {
                id,
                revision: Some(2),
            })
        });
        press(&mut rt, "artifact-open-entry");
        wait_for(&mut rt, |rt| rt.find("artifact-pdf-error").is_some());
        assert!(rt.find("artifact-save-report.pdf").is_some());
        press(&mut rt, "artifact-version-1");
        press(&mut rt, "artifact-open-entry");
        wait_for(&mut rt, ready);
        check_page(&mut rt, 1, [255, 0, 0, 255]);
        press(&mut rt, "artifact-pdf-next");
        wait_for(&mut rt, ready);
        check_page(&mut rt, 2, [0, 0, 255, 255]);
        press(&mut rt, "toggle-artifact-pdf-text");
        let text_key = format!("artifact-pdf-text-{id}-1-2-report.pdf");
        assert!(rt.find(&text_key).is_some());
        rt.update(|_, tx| tx.select_text(text_key, 0..6));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.selected_text().as_deref(), Some("Second"));
        press(&mut rt, "comment-on-pdf-text");
        rt.ime(rune::Ime::Commit("Clarify this item".into()));
        press(&mut rt, "save-artifact-comment-draft");
        press(&mut rt, "send-artifact-review");
        let discussion = rt.state.db.artifact_discussion(member, id).unwrap();
        let comment = &discussion.comments[0];
        assert_eq!(comment.revision, 1);
        assert_eq!(comment.body, "Clarify this item");
        let anchor = comment.lines.as_ref().unwrap();
        assert_eq!(
            anchor.range,
            super::ArtifactRange::parse_pdf_text("2:1-6").unwrap()
        );
        assert_eq!(anchor.quote, "Second");
        press(
            &mut rt,
            &format!("open-artifact-comment-pdf-text-{}", comment.id),
        );
        wait_for(&mut rt, |rt| {
            rt.find("artifact-pdf-anchored-text").is_some()
        });
        assert!(rt.elements().iter().any(|element| {
            element.path.contains("artifact-pdf-anchored-text")
                && element.text.as_deref() == Some("Second")
        }));
        press(&mut rt, "toggle-artifact-pdf-text");
        rt.update(|s, _| {
            s.artifact_pdf_mut().unwrap().input().replace_text("1");
        });
        press(&mut rt, "artifact-pdf-go");
        wait_for(&mut rt, ready);
        check_page(&mut rt, 1, [255, 0, 0, 255]);
        assert!(rt.find("comment-on-artifact-file").is_some());
    }
}
