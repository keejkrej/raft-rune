use raft_rune::workspace::{ThreadOutlinePage, ThreadOutlineSlice, message_excerpt};

use super::{El, ScrollSpec, State, Tx, button_face, col, ink, label, line, muted, row};

pub(super) struct Outline {
    root: i64,
    slice: ThreadOutlineSlice,
    page: ThreadOutlinePage,
}

impl State {
    pub(super) fn refresh_thread_outline(&mut self) -> rusqlite::Result<()> {
        self.thread_outline_available = match self.thread {
            Some(root) => {
                self.db
                    .thread_outline_available(self.local_member.id, self.active, root)?
            }
            None => false,
        };
        if let Some(outline) = &self.thread_outline {
            if self.thread_outline_available && self.thread == Some(outline.root) {
                let mut next = self.read_thread_outline(outline.root, outline.slice)?;
                if next.page.items.is_empty() {
                    next = self.read_thread_outline(outline.root, ThreadOutlineSlice::Latest)?;
                }
                self.thread_outline = Some(next);
            } else {
                self.thread_outline = None;
            }
        }
        Ok(())
    }

    fn read_thread_outline(
        &self,
        root: i64,
        slice: ThreadOutlineSlice,
    ) -> rusqlite::Result<Outline> {
        let page = self
            .db
            .thread_outline(self.local_member.id, self.active, root, slice)?;
        Ok(Outline { root, slice, page })
    }

    pub(super) fn toggle_thread_outline(&mut self) {
        if self.thread_outline.take().is_none()
            && let Some(root) = self.thread.filter(|_| self.thread_outline_available)
        {
            self.show_thread_outline(root, ThreadOutlineSlice::Latest);
        }
    }

    fn show_thread_outline(&mut self, root: i64, slice: ThreadOutlineSlice) {
        if self.thread == Some(root) && self.thread_outline_available {
            match self.read_thread_outline(root, slice) {
                Ok(outline) => {
                    self.thread_outline = Some(outline);
                    self.error = None;
                }
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn jump_thread_outline(&mut self, root: i64, id: i64, tx: &mut Tx) {
        if self.thread != Some(root) {
            return;
        }
        if id == root
            || self
                .replies
                .iter()
                .any(|reply| reply.id == id && !reply.deleted)
        {
            self.error = None;
            self.scroll_history_to(Some(root), id, tx);
        } else {
            self.reveal_message(self.active, id, Some(root), tx);
        }
        if self.error.is_none() {
            self.thread_outline = None;
        }
    }
}

pub(super) fn view(s: &State, outline: &Outline) -> El {
    let root = outline.root;
    let mut list = col().gap(2.0);
    if let Some(parent) = &s.thread_root {
        let title = format!("Thread starter · {}", parent.author.display_name);
        let body = if parent.body.trim().is_empty() {
            parent.forwarded_snapshot.as_deref().unwrap_or_default()
        } else {
            &parent.body
        };
        let preview = if parent.deleted {
            String::from("Message deleted")
        } else {
            preview_or_attachments(message_excerpt(body, 400), parent.attachments.len())
        };
        list = list.child(entry(s, root, root, &title, &parent.time, &preview));
    }
    if outline.page.has_older
        && let Some(first) = outline.page.items.first()
    {
        list = list.child(page_button(
            root,
            ThreadOutlineSlice::Before(first.id),
            "Older replies",
            "older",
        ));
    }
    for item in &outline.page.items {
        let preview = preview_or_attachments(item.preview.clone(), item.attachments);
        list = list.child(entry(s, root, item.id, &item.author, &item.time, &preview));
    }
    if outline.page.has_newer
        && let Some(last) = outline.page.items.last()
    {
        list = list.child(page_button(
            root,
            ThreadOutlineSlice::After(last.id),
            "Newer replies",
            "newer",
        ));
    }
    col().px(16.0).child(
        list.key("thread-outline")
            .max_h(224.0)
            .scroll(ScrollSpec::default()),
    )
}

fn page_button(root: i64, slice: ThreadOutlineSlice, title: &str, key: &str) -> El {
    button_face(format!("thread-outline-{key}"), title).on_press_tx(move |s: &mut State, tx| {
        s.show_thread_outline(root, slice);
        tx.scroll_into_view_in("thread-outline", format!("thread-outline-entry-{root}"));
    })
}

fn entry(s: &State, root: i64, id: i64, author: &str, time: &str, preview: &str) -> El {
    col()
        .key(format!("thread-outline-entry-{id}"))
        .role("button")
        .label(format!("{author} · {time} · {preview}"))
        .focusable(true)
        .padding(6.0)
        .radius(6.0)
        .hover_fill(line())
        .child(
            row()
                .gap(4.0)
                .child(
                    label(author, ink())
                        .font(s.message_body_font())
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(label(time, muted()).font(s.message_metadata_font())),
        )
        .child(
            label(preview, muted())
                .font(s.message_body_font())
                .min_w(0.0)
                .truncate(),
        )
        .on_press_tx(move |s: &mut State, tx| s.jump_thread_outline(root, id, tx))
}

fn preview_or_attachments(preview: String, attachments: usize) -> String {
    if !preview.is_empty() {
        return preview;
    }
    match attachments {
        0 => String::from("No text"),
        1 => String::from("1 attachment"),
        _ => format!("{attachments} attachments"),
    }
}
