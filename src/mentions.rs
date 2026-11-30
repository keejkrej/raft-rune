use std::{collections::HashSet, ops::Range};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

pub(crate) fn handles(body: &str) -> HashSet<String> {
    if !body.contains('@') {
        return HashSet::new();
    }
    let mut handles = HashSet::new();
    for range in prose_ranges(body) {
        for (offset, _) in body[range.clone()].match_indices('@') {
            let start = range.start + offset;
            if let Some(handle) = handle_at(body, &range, start) {
                handles.insert(handle.to_ascii_lowercase());
            }
        }
    }
    handles
}

pub(crate) fn handle_at<'a>(body: &'a str, prose: &Range<usize>, start: usize) -> Option<&'a str> {
    if !valid_start(body, start, prose.start) {
        return None;
    }
    let tail = &body[start + 1..prose.end];
    let len = tail
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        .count();
    ((1..=48).contains(&len) && !tail[len..].chars().next().is_some_and(word_character))
        .then(|| &tail[..len])
}

pub(crate) fn query_character(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '_')
}

pub(crate) fn word_character(ch: char) -> bool {
    query_character(ch) || ch == '@'
}

pub(crate) fn valid_start(body: &str, index: usize, prose_start: usize) -> bool {
    let before = &body[..index];
    let preceded_by_word = before
        .chars()
        .next_back()
        .is_some_and(|ch| word_character(ch) && !(ch == '_' && index == prose_start));
    !preceded_by_word
        && !part_of_url(before)
        && before
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'\\')
            .count()
            % 2
            == 0
}

fn part_of_url(before: &str) -> bool {
    let token = before
        .rsplit(|ch: char| ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '<'))
        .next()
        .unwrap_or_default();
    token.contains("://") || token.starts_with("www.") || token.starts_with("mailto:")
}

pub(crate) fn prose_ranges(body: &str) -> impl Iterator<Item = Range<usize>> {
    let mut excluded = 0u32;
    Parser::new_ext(body, Options::ENABLE_MATH | Options::ENABLE_STRIKETHROUGH)
        .into_offset_iter()
        .filter_map(move |(event, range)| match event {
            Event::Start(
                Tag::Link { .. } | Tag::Image { .. } | Tag::BlockQuote(_) | Tag::CodeBlock(_),
            ) => {
                excluded += 1;
                None
            }
            Event::End(
                TagEnd::Link | TagEnd::Image | TagEnd::BlockQuote(_) | TagEnd::CodeBlock,
            ) => {
                excluded -= 1;
                None
            }
            Event::Text(_) if excluded == 0 => Some(range),
            _ => None,
        })
}
