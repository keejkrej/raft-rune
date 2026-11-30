use pulldown_cmark::{Event, Parser, Tag};

use crate::workspace::message_excerpt;

#[derive(Clone, Copy)]
pub enum QuoteReference<'a> {
    Local(i64),
    Hosted(&'a str),
}

pub enum Segment<'a> {
    Markdown(&'a str),
    Quote {
        excerpt: String,
        target: QuoteReference<'a>,
    },
}

pub fn segments(body: &str) -> Vec<Segment<'_>> {
    if !body.contains("msg=") {
        return vec![Segment::Markdown(body)];
    }
    let mut segments = Vec::new();
    let mut preceding = 0;
    let mut nesting = 0;
    for (event, range) in Parser::new(body).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if nesting == 0
                    && matches!(tag, Tag::BlockQuote(_))
                    && let Some(segment) = quote_block(&body[range.clone()])
                {
                    if !body[preceding..range.start].trim().is_empty() {
                        segments.push(Segment::Markdown(&body[preceding..range.start]));
                    }
                    segments.push(segment);
                    preceding = range.end;
                }
                nesting += 1;
            }
            Event::End(_) => nesting -= 1,
            _ => (),
        }
    }
    if preceding == 0 || !body[preceding..].trim().is_empty() {
        segments.push(Segment::Markdown(&body[preceding..]));
    }
    segments
}

fn quote_block(raw: &str) -> Option<Segment<'_>> {
    let mut lines = raw
        .trim_end_matches(['\r', '\n'])
        .lines()
        .map(|line| {
            let inner = line.trim_start_matches(' ').strip_prefix('>')?;
            Some(inner.strip_prefix(' ').unwrap_or(inner))
        })
        .collect::<Option<Vec<_>>>()?;
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let reference = lines.pop()?.trim().strip_prefix("msg=")?;
    let target = if let Some(id) = reference.strip_prefix("local:") {
        let id: i64 = id.parse().ok()?;
        (id > 0).then_some(QuoteReference::Local(id))?
    } else if (reference.len() == 8 && reference.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || (reference.len() == 36
            && reference.bytes().enumerate().all(|(index, byte)| {
                if [8, 13, 18, 23].contains(&index) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            }))
    {
        QuoteReference::Hosted(reference)
    } else {
        return None;
    };
    let excerpt = lines.join("\n").trim().to_owned();
    (!excerpt.is_empty()).then_some(Segment::Quote { excerpt, target })
}

pub fn excerpt(body: &str) -> String {
    let parts = segments(body);
    let own_words = parts
        .iter()
        .find_map(|part| match part {
            Segment::Markdown(text) if !text.trim().is_empty() => Some(*text),
            _ => None,
        })
        .unwrap_or(body);
    let text = own_words
        .lines()
        .find_map(|line| {
            let text = message_excerpt(line, 121);
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default();
    if text.chars().count() > 120 {
        format!("{}…", text.chars().take(120).collect::<String>().trim_end())
    } else {
        text
    }
}

pub fn blockquote(excerpt: &str) -> String {
    excerpt
        .lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn serialize(excerpt: &str, target: i64, reply: &str) -> String {
    let quote = format!("{}\n> msg=local:{target}", blockquote(excerpt));
    if reply.trim().is_empty() {
        quote
    } else {
        format!("{quote}\n\n{}", reply.trim())
    }
}

pub(crate) fn matches_excerpt(excerpt: &str, body: &str) -> bool {
    let excerpt = excerpt.trim();
    let excerpt = excerpt
        .strip_suffix('…')
        .or_else(|| excerpt.strip_suffix("..."))
        .unwrap_or(excerpt);
    let normalize = |input: &str| input.split_whitespace().collect::<Vec<_>>().join(" ");
    let raw = normalize(excerpt);
    let plain = normalize(&message_excerpt(excerpt, usize::MAX));
    (!raw.is_empty() && normalize(body).contains(&raw))
        || (!plain.is_empty() && normalize(&message_excerpt(body, usize::MAX)).contains(&plain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_quotes_parse_without_reinterpreting_code_or_plain_blockquotes() {
        let quote = serialize("A selected line\nAnd another", 42, "My reply");
        let example = format!("```md\n{quote}\n```\n\n{quote}\n\n> Plain quote");
        let parsed = segments(&example);
        assert!(matches!(parsed.as_slice(), [
            Segment::Markdown(code),
            Segment::Quote { excerpt, target: QuoteReference::Local(42) },
            Segment::Markdown(reply),
        ] if code.starts_with("```md") && excerpt == "A selected line\nAnd another"
            && reply.contains("My reply") && reply.contains("> Plain quote")));
        assert_eq!(excerpt(&quote), "My reply");
    }
}
