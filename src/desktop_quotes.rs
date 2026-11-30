use raft_rune::quote_reply::{self, Segment};
use rune::{El, Tx, col, row};

use super::{Message, State, button, button_face, ink, label, line, markdown_body, muted};

pub(super) struct PendingQuote {
    pub id: i64,
    pub excerpt: String,
    author: String,
    time: String,
    parent: Option<i64>,
}

pub(super) fn quote_button(s: &State, message: &Message, in_timeline: bool) -> Option<El> {
    if s.channel_archived(s.active) {
        return None;
    }
    let excerpt = quote_reply::excerpt(&message.body);
    if excerpt.is_empty() {
        return None;
    }
    let channel = s.active;
    let destination = if in_timeline { None } else { s.thread };
    let id = message.id;
    let source_parent = destination.filter(|root| *root != id);
    let author = message.author.display_name.clone();
    let time = message.time.clone();
    let message_body_key = format!("message-body-{in_timeline}-{id}");
    Some(
        button_face(format!("quote-message-{in_timeline}-{id}"), "Quote reply")
            .keeps_text_selection()
            .on_press_tx(move |s: &mut State, tx| {
                let selected = tx
                    .text_selection()
                    .filter(|selection| {
                        !selection.truncated()
                            && selection
                                .texts()
                                .iter()
                                .filter(|text| text.is_selected())
                                .all(|text| {
                                    text.path().split('/').any(|key| key == message_body_key)
                                })
                    })
                    .map(|selection| selection.text().trim())
                    .filter(|text| !text.is_empty());
                s.pending_quotes.insert(
                    (channel, destination),
                    PendingQuote {
                        id,
                        excerpt: selected.unwrap_or(&excerpt).to_owned(),
                        author: author.clone(),
                        time: time.clone(),
                        parent: source_parent,
                    },
                );
                let input = match destination {
                    Some(root) => format!("reply-{root}"),
                    None => format!("message-{channel}"),
                };
                tx.clear_text_selection();
                tx.focus_when_shown(input, false);
            }),
    )
}

pub(super) fn pending(s: &State, channel: i64, parent: Option<i64>, quote: &PendingQuote) -> El {
    let id = quote.id;
    let scope = parent.unwrap_or_default();
    let source_parent = quote.parent;
    row()
        .gap(8.0)
        .items_center()
        .key(format!("pending-quote-{channel}-{scope}"))
        .child(
            quote_card(
                s,
                format!("pending-quote-source-{channel}-{scope}-{id}"),
                &quote.author,
                &quote.time,
                &quote.excerpt,
            )
            .grow(1.0)
            .min_w(0.0)
            .on_press_tx(move |s: &mut State, tx| jump(s, channel, id, source_parent, tx)),
        )
        .child(button(
            format!("remove-pending-quote-{channel}-{scope}"),
            "Remove quote",
            move |s| {
                s.pending_quotes.remove(&(channel, parent));
            },
        ))
}

pub(super) fn message_content(s: &State, message: &Message, in_timeline: bool) -> El {
    let channel = s.active;
    let parent = s.thread.filter(|root| !in_timeline && *root != message.id);
    let parts = quote_reply::segments(&message.body);
    if let [Segment::Markdown(body)] = parts.as_slice() {
        return markdown_body(s, channel, body);
    }
    let mut content = col().gap(6.0);
    for (index, part) in parts.into_iter().enumerate() {
        content = content.child(match part {
            Segment::Markdown(body) => markdown_body(s, channel, body),
            Segment::Quote { excerpt, target } => {
                if let Some(source) =
                    s.db.resolve_quote(s.local_member.id, channel, parent, target, &excerpt)
                        .ok()
                        .flatten()
                {
                    quote_card(
                        s,
                        format!("quoted-source-{in_timeline}-{}-{index}", message.id),
                        &source.author,
                        &source.time,
                        &excerpt,
                    )
                    .on_press_tx(move |s: &mut State, tx| {
                        jump(s, channel, source.id, source.parent, tx)
                    })
                } else {
                    markdown_body(s, channel, &quote_reply::blockquote(&excerpt))
                }
            }
        });
    }
    content
}

fn quote_card(s: &State, key: String, author: &str, time: &str, excerpt: &str) -> El {
    col()
        .key(key)
        .gap(3.0)
        .padding(8.0)
        .border(1.0, line())
        .radius(6.0)
        .role("button")
        .focusable(true)
        .hover_fill(line())
        .label(format!("Jump to quoted message by {author}"))
        .child(
            label(format!("{author} · {time}"), muted())
                .font(s.message_metadata_font())
                .truncate(),
        )
        .child(label(excerpt, ink()).font(s.message_body_font()))
}

fn jump(s: &mut State, channel: i64, id: i64, parent: Option<i64>, tx: &mut Tx) {
    if s.active == channel && s.thread == Some(id) {
        tx.scroll_into_view(format!("post-false-{id}"));
    } else {
        s.reveal_message(channel, id, parent, tx);
    }
}

#[cfg(test)]
mod tests {
    use rune::{Env, Ime, Runtime};

    use super::*;
    use crate::{Workspace, view};

    #[test]
    fn rune_quotes_replies_and_removes_the_link_after_the_source_is_deleted() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let source = db
            .post_message(channel, None, "Please **review** this.")
            .unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 850.0),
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
        let quote_key = format!("quote-message-true-{source}");
        press(&mut rt, &quote_key);
        assert_eq!(
            rt.state.pending_quotes[&(channel, None)].excerpt,
            "Please review this."
        );
        press(&mut rt, &format!("remove-pending-quote-{channel}-0"));
        assert!(rt.state.pending_quotes.is_empty());
        let paragraph = rt
            .elements()
            .into_iter()
            .find(|el| el.text.as_deref() == Some("Please review this."))
            .unwrap();
        rt.update(|_, tx| tx.select_text(paragraph.path, 7..13));
        rt.frame(1.0 / 60.0);
        press(&mut rt, &quote_key);
        assert_eq!(rt.state.pending_quotes[&(channel, None)].excerpt, "review");
        rt.ime(Ime::Commit("Reviewed the changes.".into()));
        press(&mut rt, "send-message");
        assert!(rt.state.pending_quotes.is_empty());
        let reply = rt.state.messages.last().unwrap().id;
        let quote_link = format!("quoted-source-true-{reply}-0");
        press(&mut rt, &quote_link);
        assert!(rt.state.error.is_none());
        rt.update(|s, _| {
            s.db.delete_message(channel, source).unwrap();
            s.refresh_messages();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&quote_link).is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("review"))
        );
        assert!(rt.elements().iter().any(|el| {
            el.text
                .as_deref()
                .is_some_and(|text| text.contains("Reviewed the changes."))
        }));
    }
}
