use std::ops::Range;

use rune::{El, oklch};

use crate::{State, button_face, col, desktop_theme, ink, label, line, muted, row, type_};

pub(super) const BYTE_LIMIT: usize = 256 * 1024;
const PAGE_LINES: usize = 80;

pub(crate) struct Preview {
    lines: Vec<Line>,
    files: Vec<File>,
    stats: Stats,
    truncated: bool,
    active: usize,
    page: usize,
}

struct File {
    name: String,
    lines: Range<usize>,
    has_header: bool,
}

struct Line {
    text: String,
    kind: Kind,
    before: Option<u32>,
    after: Option<u32>,
}

#[derive(Default)]
struct Stats {
    hunks: usize,
    additions: usize,
    deletions: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Header,
    Hunk,
    Added,
    Removed,
}

struct Hunk {
    old: Range<u32>,
    new: Range<u32>,
}

impl Hunk {
    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.strip_prefix("@@ ")?.split_whitespace();
        let old = line_range(parts.next()?.strip_prefix('-')?)?;
        let new = line_range(parts.next()?.strip_prefix('+')?)?;
        (parts.next()? == "@@").then_some(Self { old, new })
    }

    fn consume(&mut self, line: &str) -> (Kind, Option<u32>, Option<u32>) {
        match line.as_bytes().first() {
            Some(b'+') => (Kind::Added, None, self.new.next()),
            Some(b'-') => (Kind::Removed, self.old.next(), None),
            Some(b' ') => (Kind::Plain, self.old.next(), self.new.next()),
            _ => (Kind::Plain, None, None),
        }
    }

    fn complete(&self) -> bool {
        self.old.is_empty() && self.new.is_empty()
    }
}

fn line_range(text: &str) -> Option<Range<u32>> {
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    let start: u32 = start.parse().ok()?;
    Some(start..start.checked_add(count.parse().ok()?)?)
}

impl Preview {
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let truncated = bytes.len() > BYTE_LIMIT;
        let prefix = &bytes[..bytes.len().min(BYTE_LIMIT)];
        let input = if truncated {
            &prefix[..prefix.iter().rposition(|&byte| byte == b'\n')? + 1]
        } else {
            prefix
        };
        let text = std::str::from_utf8(input).ok()?;
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return None;
        }
        let mut preview = Self {
            lines: Vec::new(),
            files: Vec::new(),
            stats: Stats::default(),
            truncated,
            active: 0,
            page: 0,
        };
        let mut hunk: Option<Hunk> = None;
        let mut lines = text.lines().peekable();
        while let Some(text) = lines.next() {
            let boundary = text
                .strip_prefix("diff --git ")
                .map(|names| names.rsplit_once(" b/").map_or(names, |(_, path)| path))
                .or_else(|| text.strip_prefix("Index: "));
            let parsed = Hunk::parse(text);
            let (kind, before, after) = if let Some(path) = boundary {
                preview.start_file(path.trim());
                hunk = None;
                (Kind::Header, None, None)
            } else if let Some(parsed) = parsed {
                if preview.files.is_empty() {
                    preview.start_file("Patch");
                }
                preview.stats.hunks += 1;
                hunk = Some(parsed);
                (Kind::Hunk, None, None)
            } else if let Some(current) = hunk.as_mut().filter(|hunk| !hunk.complete()) {
                let (kind, before, after) = current.consume(text);
                preview.stats.additions += usize::from(kind == Kind::Added);
                preview.stats.deletions += usize::from(kind == Kind::Removed);
                (kind, before, after)
            } else if let Some(old) = text.strip_prefix("--- ")
                && let Some(new) = lines.peek().and_then(|line| line.strip_prefix("+++ "))
            {
                let old = old.split('\t').next().unwrap_or(old).trim();
                let new = new.split('\t').next().unwrap_or(new).trim();
                let path = if new == "/dev/null" {
                    old.trim_start_matches("a/")
                } else {
                    new.trim_start_matches("b/")
                };
                preview.file_header(path);
                (Kind::Header, None, None)
            } else if text.starts_with("+++ ")
                && preview.files.last().is_some_and(|file| file.has_header)
            {
                (Kind::Header, None, None)
            } else {
                (Kind::Plain, None, None)
            };
            preview.lines.push(Line {
                text: text.into(),
                kind,
                before,
                after,
            });
        }
        preview.files.last_mut()?.lines.end = preview.lines.len();
        Some(preview)
    }

    fn start_file(&mut self, name: &str) {
        let index = self.lines.len();
        if let Some(previous) = self.files.last_mut() {
            previous.lines.end = index;
        }
        let start = if self.files.is_empty() { 0 } else { index };
        self.files.push(File {
            name: name.into(),
            lines: start..index,
            has_header: false,
        });
    }

    fn file_header(&mut self, name: &str) {
        if self.files.last().is_none_or(|file| file.has_header) {
            self.start_file(name);
        }
        let file = self.files.last_mut().unwrap();
        file.name = name.into();
        file.has_header = true;
    }

    pub(super) fn select(&mut self, file: usize, page: usize) {
        if self
            .files
            .get(file)
            .is_some_and(|file| page < file.lines.len().div_ceil(PAGE_LINES))
        {
            self.active = file;
            self.page = page;
        }
    }

    pub(super) fn view(&self, id: i64) -> El {
        let file = &self.files[self.active];
        let first = file.lines.start + self.page * PAGE_LINES;
        let end = (first + PAGE_LINES).min(file.lines.end);
        let active = self.active;
        let page = self.page;
        let control = |key, label, file, page, disabled| {
            button_face(key, label)
                .on_press(move |s: &mut State| s.select_attachment_diff(id, file, page))
                .disabled(disabled)
        };
        let file_count = self.files.len();
        let hunk_count = self.stats.hunks;
        let file_label = if file_count == 1 { "file" } else { "files" };
        let hunk_label = if hunk_count == 1 { "hunk" } else { "hunks" };
        let mut pane = col().key("attachment-diff").gap(8.0).child(label(
            format!(
                "{file_count} {file_label} · {hunk_count} {hunk_label} · +{} −{}",
                self.stats.additions, self.stats.deletions
            ),
            ink(),
        ));
        if self.truncated {
            pane = pane.child(label(
                "Showing changes from the first 256 KiB of this patch.",
                muted(),
            ));
        }
        let mut files = row().gap(6.0).items_center().flex_wrap();
        if self.files.len() > 1 {
            files = files
                .child(control(
                    "attachment-diff-prev-file",
                    "Previous file",
                    active.saturating_sub(1),
                    0,
                    active == 0,
                ))
                .child(control(
                    "attachment-diff-next-file",
                    "Next file",
                    active + 1,
                    0,
                    active + 1 == self.files.len(),
                ));
        }
        pane = pane
            .child(files.child(label(file.name.clone(), ink())))
            .child(
                row()
                    .gap(6.0)
                    .items_center()
                    .flex_wrap()
                    .child(control(
                        "attachment-diff-prev-page",
                        "Previous lines",
                        active,
                        page.saturating_sub(1),
                        first == file.lines.start,
                    ))
                    .child(label(format!("Lines {}–{}", first + 1, end), muted()))
                    .child(control(
                        "attachment-diff-next-page",
                        "Next lines",
                        active,
                        page + 1,
                        end == file.lines.end,
                    )),
            );
        let dark = desktop_theme::is_dark();
        let gutter = |value: String| {
            label(value, muted())
                .font(type_::LABEL.mono())
                .w(44.0)
                .min_w(44.0)
                .px(4.0)
        };
        let mut code = col().selection_group(true).child(
            row()
                .gap(4.0)
                .child(gutter("Old".into()))
                .child(gutter("New".into())),
        );
        for line in &self.lines[first..end] {
            let color = match line.kind {
                Kind::Added => oklch(if dark { 0.81 } else { 0.39 }, 0.13, 148.0),
                Kind::Removed => oklch(if dark { 0.82 } else { 0.42 }, 0.16, 25.0),
                Kind::Header | Kind::Hunk => muted(),
                Kind::Plain => ink(),
            };
            let number =
                |value: Option<u32>| gutter(value.map_or_else(String::new, |n| n.to_string()));
            code = code.child(
                row()
                    .gap(4.0)
                    .items_center()
                    .child(number(line.before))
                    .child(number(line.after))
                    .child(
                        label(line.text.clone(), color)
                            .font(type_::BODY.mono())
                            .nowrap()
                            .selectable(true),
                    ),
            );
        }
        pane.child(col().border(1.0, line()).child(code.scroll_x()))
    }
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;
    use crate::{Workspace, view, workspace::PendingAttachment};

    #[test]
    fn unified_hunks_count_literal_header_prefixes_as_changes() {
        let patch = b"diff --git a/first b/first\n--- a/first\n+++ b/first\n@@ -5,2 +9,2 @@\n--- literal\n+++ literal\n same\n--- second\told\n+++ /dev/null\tnew\n@@ -1 +0,0 @@\n-gone\n";
        let diff = Preview::read(patch).unwrap();
        assert_eq!(
            diff.files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(
            (diff.stats.hunks, diff.stats.additions, diff.stats.deletions),
            (2, 1, 2)
        );
        assert_eq!(diff.lines[4].before, Some(5));
        assert_eq!(diff.lines[5].after, Some(9));
        assert_eq!(
            (diff.lines[6].before, diff.lines[6].after),
            (Some(6), Some(10))
        );
        assert!(Preview::read(b"- a plain list\n+ another item").is_none());
        let mut large = patch.to_vec();
        large.resize(BYTE_LIMIT + 5, b'x');
        let diff = Preview::read(&large).unwrap();
        assert!(diff.truncated);
        assert_eq!(diff.lines.last().unwrap().text, "-gone");
    }

    #[test]
    fn rune_attachment_preview_pages_through_diff_lines_and_files() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let mut patch = "--- /dev/null\n+++ b/first.txt\n@@ -0,0 +1,82 @@\n".to_owned();
        for n in 1..=82 {
            use std::fmt::Write;
            writeln!(patch, "+Added line {n}").unwrap();
        }
        patch
            .push_str("--- a/second.txt\n+++ b/second.txt\n@@ -1 +1 @@\n-Original\n+Replacement\n");
        db.send_with_attachments(
            channel,
            None,
            "Review",
            &[PendingAttachment {
                name: "changes.PATCH".into(),
                bytes: patch.into_bytes(),
            }],
            false,
        )
        .unwrap();
        let attachment = db.channel_files(channel).unwrap()[0].attachment.id;
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 830.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let visible = |rt: &Runtime<State>, value: &str| {
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some(value))
        };
        press(&mut rt, &format!("export-true-{attachment}-preview"));
        assert!(visible(&rt, "2 files · 2 hunks · +83 −1"));
        assert!(visible(&rt, "+Added line 1"));
        press(&mut rt, "attachment-diff-next-page");
        assert!(visible(&rt, "+Added line 82"));
        press(&mut rt, "attachment-diff-next-file");
        assert!(visible(&rt, "second.txt"));
        assert!(visible(&rt, "+Replacement"));
    }
}
