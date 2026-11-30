use rune::{Block, KeyEvent, Mark, TextEdit};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Bold,
    Italic,
    Strike,
    Code,
    List,
    Quote,
    Link,
}

impl Format {
    pub fn active(self, edit: &TextEdit) -> bool {
        match self {
            Self::Bold => edit.has_mark(&Mark::Bold),
            Self::Italic => edit.has_mark(&Mark::Italic),
            Self::Strike => edit.has_mark(&Mark::Strike),
            Self::Code => edit.has_mark(&Mark::Code),
            Self::List => edit.active_block().same_kind(Block::Bullet(0)),
            Self::Quote => edit.active_block() == Block::Quote,
            Self::Link => edit.active_link().is_some(),
        }
    }

    pub fn shortcut(event: &KeyEvent) -> Option<Self> {
        if event.mods.alt {
            return None;
        }
        if !event.mods.shift && event.is_command('b') {
            Some(Self::Bold)
        } else if !event.mods.shift && event.is_command('i') {
            Some(Self::Italic)
        } else if !event.mods.shift && event.is_command('k') {
            Some(Self::Link)
        } else {
            None
        }
    }

    pub fn apply(self, edit: &mut TextEdit) {
        if edit.is_rich() {
            match self {
                Self::Bold => edit.toggle_mark(Mark::Bold),
                Self::Italic => edit.toggle_mark(Mark::Italic),
                Self::Strike => edit.toggle_mark(Mark::Strike),
                Self::Code => edit.toggle_mark(Mark::Code),
                Self::List => toggle_block(edit, Block::Bullet(0)),
                Self::Quote => toggle_block(edit, Block::Quote),
                Self::Link => (),
            }
            return;
        }
        let (start, end) = edit.range();
        match self {
            Self::Bold => wrap(edit, "**"),
            Self::Italic => {
                let before = &edit.text[..start];
                let after = &edit.text[end..];
                let stars_before = before
                    .bytes()
                    .rev()
                    .take_while(|byte| *byte == b'*')
                    .count();
                let stars_after = after.bytes().take_while(|byte| *byte == b'*').count();
                let adjacent_word = before
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric)
                    || after.chars().next().is_some_and(char::is_alphanumeric);
                let marker = if (stars_before % 2 == 1 && stars_after % 2 == 1)
                    || (adjacent_word && !before.ends_with('_') && !after.starts_with('_'))
                {
                    "*"
                } else {
                    "_"
                };
                wrap(edit, marker);
            }
            Self::Strike => wrap(edit, "~~"),
            Self::Code => {
                let text = edit.selected();
                let mut delimiter =
                    "`".repeat(text.split(|ch| ch != '`').map(str::len).max().unwrap_or(0) + 1);
                if text.starts_with(['`', ' ']) || text.ends_with(['`', ' ']) {
                    delimiter.push(' ');
                }
                let closer: String = delimiter.chars().rev().collect();
                wrap_inline(edit, start, end, &delimiter, &closer);
            }
            Self::List => prefix_lines(edit, "- "),
            Self::Quote => prefix_lines(edit, "> "),
            Self::Link => {
                let label = if start == end {
                    "link text".into()
                } else {
                    edit.selected()
                        .replace('\\', "\\\\")
                        .replace('[', "\\[")
                        .replace(']', "\\]")
                };
                let url = "https://";
                let replacement = format!("[{label}]({url})");
                let url_start = start + label.len() + 3;
                replace(
                    edit,
                    start,
                    end,
                    &replacement,
                    url_start,
                    url_start + url.len(),
                );
            }
        }
    }
}

fn toggle_block(edit: &mut TextEdit, block: Block) {
    edit.set_block(if edit.active_block().same_kind(block) {
        Block::Paragraph
    } else {
        block
    });
}

fn wrap(edit: &mut TextEdit, marker: &str) {
    let (mut start, mut end) = edit.range();
    let selected = edit.selected();
    if selected.trim().is_empty() {
        start = end;
    } else {
        start += selected.len() - selected.trim_start().len();
        end -= selected.len() - selected.trim_end().len();
    }
    wrap_inline(edit, start, end, marker, marker);
}

fn wrap_inline(edit: &mut TextEdit, start: usize, end: usize, open: &str, close: &str) {
    let text = &edit.text[start..end];
    if edit.text[..start].ends_with(open) && edit.text[end..].starts_with(close) {
        let unwrapped = text.to_owned();
        let new_start = start - open.len();
        replace(
            edit,
            new_start,
            end + close.len(),
            &unwrapped,
            new_start,
            new_start + unwrapped.len(),
        );
    } else {
        let wrapped = format!("{open}{text}{close}");
        replace(
            edit,
            start,
            end,
            &wrapped,
            start + open.len(),
            end + open.len(),
        );
    }
}

fn prefix_lines(edit: &mut TextEdit, prefix: &str) {
    let (start, end) = edit.range();
    let line_start = edit.text[..start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = if start != end && edit.text[..end].ends_with('\n') {
        end - 1
    } else {
        edit.text[end..]
            .find('\n')
            .map_or(edit.text.len(), |offset| end + offset)
    };
    let lines = &edit.text[line_start..line_end];
    let remove = lines.split('\n').all(|line| line.starts_with(prefix));
    let rendered = lines
        .split('\n')
        .map(|line| {
            if remove {
                line[prefix.len()..].to_owned()
            } else if line.starts_with(prefix) {
                line.to_owned()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (anchor, focus) = if start == end {
        let caret = if remove {
            start.saturating_sub(prefix.len()).max(line_start)
        } else {
            start + prefix.len()
        };
        (caret, caret)
    } else {
        (line_start, line_start + rendered.len())
    };
    replace(edit, line_start, line_end, &rendered, anchor, focus);
}

fn replace(edit: &mut TextEdit, start: usize, end: usize, text: &str, anchor: usize, focus: usize) {
    edit.undo_group(|edit| {
        edit.set_selection(start, end);
        edit.insert(text);
        edit.set_selection(anchor, focus);
    });
}
