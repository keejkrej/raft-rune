use std::{borrow::Cow, io};

use htmd::element_handler::{Element, Handlers};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd, html};
use rune::{Mark, TextEdit};

pub fn from_markdown(source: &str) -> Result<TextEdit, &'static str> {
    let options = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let events: Vec<_> = Parser::new_ext(source, options).collect();
    if !supported_document(&events) {
        return Err("This draft uses formatting that is available in the Markdown editor.");
    }
    let mut rendered = String::new();
    html::push_html(
        &mut rendered,
        events.into_iter().map(|event| match event {
            Event::SoftBreak => Event::HardBreak,
            other => other,
        }),
    );
    let edit = TextEdit::from_html(&rendered).allow_marks([
        Mark::Bold,
        Mark::Italic,
        Mark::Strike,
        Mark::Code,
        Mark::Link(String::new()),
    ]);
    Ok(edit)
}

fn supported_document(events: &[Event<'_>]) -> bool {
    // A Rune paragraph holds one block type. Mixed or nested quote blocks would
    // lose either their list marker, code style, or quote depth on import.
    let mut in_quote = false;
    let mut list_depth = 0;
    for event in events {
        if !supported(event) {
            return false;
        }
        match event {
            Event::Start(Tag::BlockQuote(_)) if in_quote || list_depth != 0 => return false,
            Event::Start(Tag::BlockQuote(_)) => in_quote = true,
            Event::End(TagEnd::BlockQuote(_)) => in_quote = false,
            Event::Start(Tag::List(_)) if in_quote || list_depth > rune::MAX_LIST_LEVEL => {
                return false;
            }
            Event::Start(Tag::List(_)) => list_depth += 1,
            Event::End(TagEnd::List(_)) => list_depth -= 1,
            Event::Start(Tag::CodeBlock(_)) if in_quote || list_depth != 0 => return false,
            _ => (),
        }
    }
    true
}

fn supported(event: &Event<'_>) -> bool {
    match event {
        Event::Start(
            Tag::Paragraph
            | Tag::BlockQuote(None)
            | Tag::Item
            | Tag::List(None | Some(1))
            | Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::CodeBlock(CodeBlockKind::Indented),
        ) => true,
        Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(language))) => language.is_empty(),
        Event::Start(Tag::Link {
            dest_url, title, ..
        }) => title.is_empty() && valid_link(dest_url),
        Event::End(_) | Event::Text(_) | Event::Code(_) | Event::SoftBreak | Event::HardBreak => {
            true
        }
        _ => false,
    }
}

pub fn markdown(edit: &TextEdit) -> io::Result<Cow<'_, str>> {
    if !edit.is_rich() || edit.text.is_empty() {
        return Ok(Cow::Borrowed(&edit.text));
    }
    htmd::HtmlToMarkdown::builder()
        .add_handler(
            vec!["s", "del", "strike"],
            |handlers: &dyn Handlers, element: &Element| {
                let content = handlers.walk_children_content(element.node, element.context);
                let trimmed = content.trim();
                if trimmed.is_empty() {
                    return Some(content.into());
                }
                let leading = content.len() - content.trim_start().len();
                Some(
                    format!(
                        "{}~~{trimmed}~~{}",
                        &content[..leading],
                        &content[leading + trimmed.len()..]
                    )
                    .into(),
                )
            },
        )
        .build()
        .convert(edit.to_html())
        .map(Cow::Owned)
}

pub fn valid_link(value: &str) -> bool {
    !value.contains(|ch: char| ch.is_whitespace() || ch.is_control())
        && ["https://", "http://", "mailto:"].iter().any(|prefix| {
            value
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Block;

    #[test]
    fn supported_markdown_round_trips_through_the_native_editor() {
        let source =
            "**café** and ~~retired~~\n\n- [Guide](https://example.com)\n- `a * b`\n\n> Quoted";
        let edit = from_markdown(source).unwrap();
        assert!(edit.is_rich());
        assert!(!edit.text.contains("**"));
        assert!(edit.blocks().contains(&Block::Bullet(0)));
        assert!(edit.blocks().contains(&Block::Quote));
        let markdown = markdown(&edit).unwrap();
        let reopened = from_markdown(&markdown).unwrap();
        assert_eq!(reopened.text, edit.text);
        assert_eq!(reopened.marks(), edit.marks());
        assert_eq!(reopened.blocks(), edit.blocks());
    }

    #[test]
    fn unsupported_markdown_stays_in_the_source_editor() {
        for source in [
            "# Header",
            "![image](https://example.com)",
            "```rust\nfn main() {}\n```",
            "[Unsafe](javascript:alert)",
            "- [x] Done",
            "<span>raw</span>",
            "> > Nested quote",
            "> - Quoted list item",
        ] {
            assert!(from_markdown(source).is_err(), "{source}");
        }
    }
}
