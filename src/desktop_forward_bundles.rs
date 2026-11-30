use std::collections::BTreeSet;

use raft_rune::workspace::{
    FORWARD_BUNDLE_LIMIT, FORWARD_DESTINATION_LIMIT, ForwardBundle, ForwardDestination,
};
use rune::{Color, El, Tx, col, row};

use super::{
    ForwardMessage, Message, State, TextEdit, attachment_actions, button, button_face,
    forward_form, ink, label, line, markdown_body, muted, selected_color,
};

#[derive(Clone)]
pub(super) struct ForwardSelection {
    pub channel: i64,
    pub parent: Option<i64>,
    pub ids: BTreeSet<i64>,
}

impl State {
    fn start_message_selection(&mut self, parent: Option<i64>) {
        self.forward = None;
        self.composer_link = None;
        self.forward_selection = Some(ForwardSelection {
            channel: self.active,
            parent,
            ids: BTreeSet::new(),
        });
    }

    fn open_forward_selection(&mut self, tx: &mut Tx) {
        let Some(selection) = self.forward_selection.clone() else {
            return;
        };
        let Some(&id) = selection.ids.first() else {
            return;
        };
        self.error = None;
        self.forward = Some(ForwardMessage {
            id,
            in_timeline: selection.parent.is_none(),
            bundle: Some(selection),
            targets: Vec::new(),
            note: TextEdit::default(),
        });
        tx.scroll_into_view("send-forward");
    }

    fn active_selection(&self, parent: Option<i64>) -> Option<&ForwardSelection> {
        self.forward_selection
            .as_ref()
            .filter(|selection| selection.channel == self.active && selection.parent == parent)
    }
}

pub(super) fn destination_choices(s: &State, form: &ForwardMessage) -> El {
    let mut places = row()
        .gap(4.0)
        .scroll_x()
        .role("group")
        .label("Forward destinations");
    let mut threads = BTreeSet::new();
    for place in s.channels.iter().filter(|place| !place.archived) {
        let channel = place.id;
        places = places.child(destination_choice(
            form,
            ForwardDestination {
                channel,
                parent: None,
            },
            format!("forward-channel-{channel}"),
            &place.label(),
        ));
        for root in s
            .followed_threads
            .iter()
            .filter(|thread| thread.channel_id == channel)
            .map(|thread| thread.root_id)
            .chain(s.thread.filter(|_| channel == s.active))
        {
            if threads.insert(root) {
                places = places.child(destination_choice(
                    form,
                    ForwardDestination {
                        channel,
                        parent: Some(root),
                    },
                    format!("forward-thread-{root}"),
                    &format!("Thread {root} in {}", place.label()),
                ));
            }
        }
    }
    col()
        .gap(4.0)
        .child(label(
            format!(
                "Forward to · {} of {FORWARD_DESTINATION_LIMIT} selected",
                form.targets.len()
            ),
            muted(),
        ))
        .child(places)
}

fn destination_choice(
    form: &ForwardMessage,
    target: ForwardDestination,
    key: String,
    title: &str,
) -> El {
    let selected = form.targets.contains(&target);
    button_face(key, title)
        .role("checkbox")
        .checked(selected)
        .disabled(!selected && form.targets.len() >= FORWARD_DESTINATION_LIMIT)
        .fill(if selected {
            selected_color()
        } else {
            Color::TRANSPARENT
        })
        .on_press(move |s: &mut State| {
            if let Some(form) = &mut s.forward {
                if let Some(index) = form
                    .targets
                    .iter()
                    .position(|destination| *destination == target)
                {
                    form.targets.remove(index);
                } else if form.targets.len() < FORWARD_DESTINATION_LIMIT {
                    form.targets.push(target);
                }
            }
        })
}

pub(super) fn start_button(s: &State, parent: Option<i64>) -> El {
    button(
        format!("select-messages-{}", parent.unwrap_or_default()),
        "Select messages",
        move |s| s.start_message_selection(parent),
    )
    .disabled(
        s.forward.is_some()
            || s.active_selection(parent).is_some()
            || s.channels.iter().all(|channel| channel.archived),
    )
}

pub(super) fn message_toggle(s: &State, m: &Message, in_timeline: bool) -> Option<El> {
    let parent = if in_timeline { None } else { s.thread };
    let selection = s.active_selection(parent)?;
    if m.forwarded_bundle.is_some() {
        return None;
    }
    let id = m.id;
    let selected = selection.ids.contains(&id);
    Some(
        button_face(
            format!("select-message-{in_timeline}-{id}"),
            if selected { "Selected" } else { "Select" },
        )
        .role("checkbox")
        .checked(selected)
        .label(format!("Select message by {}", m.author.display_name))
        .fill(if selected {
            selected_color()
        } else {
            Color::TRANSPARENT
        })
        .disabled(s.forward.is_some() || (!selected && selection.ids.len() == FORWARD_BUNDLE_LIMIT))
        .on_press(move |s: &mut State| {
            if let Some(selection) = &mut s.forward_selection {
                if selected {
                    selection.ids.remove(&id);
                } else if selection.ids.len() < FORWARD_BUNDLE_LIMIT {
                    selection.ids.insert(id);
                }
            }
        }),
    )
}

pub(super) fn controls(s: &State, parent: Option<i64>) -> Option<El> {
    let selection = s.active_selection(parent)?;
    let count = selection.ids.len();
    if let Some(form) = &s.forward
        && form.bundle.is_some()
    {
        return Some(
            col()
                .padding(10.0)
                .gap(4.0)
                .child(label(format!("Forwarding {count} selected"), ink()))
                .child(forward_form(s, form)),
        );
    }
    Some(
        row()
            .padding(8.0)
            .gap(6.0)
            .items_center()
            .flex_wrap()
            .child(label(format!("{count} selected"), ink()))
            .child(
                button_face("forward-selection", "Forward selected")
                    .disabled(count == 0)
                    .on_press_tx(State::open_forward_selection),
            )
            .child(button(
                "cancel-message-selection",
                "Cancel selection",
                |s| s.forward_selection = None,
            )),
    )
}

pub(super) fn bundle_content(
    s: &State,
    message: &Message,
    bundle: &ForwardBundle,
    in_timeline: bool,
) -> El {
    let id = message.id;
    let mut content = col()
        .gap(8.0)
        .key(format!("forward-bundle-{in_timeline}-{id}"));
    if !bundle.note.is_empty() {
        content = content.child(markdown_body(s, s.active, &bundle.note));
    }
    let mut snapshots = col()
        .gap(8.0)
        .padding(10.0)
        .border(1.0, line())
        .radius(6.0)
        .child(label(
            format!("{} forwarded messages", bundle.items.len()),
            muted(),
        ));
    for source in &bundle.items {
        let original = source.source_id;
        let channel = source.source_channel;
        let parent = source.source_parent;
        let mut entry = col()
            .gap(4.0)
            .padding(6.0)
            .child(
                label(format!("{} · {}", source.author, source.time), muted())
                    .font(s.message_metadata_font()),
            )
            .child(markdown_body(s, channel, &source.body));
        if s.channels.iter().any(|place| place.id == channel)
            && s.db.message_parent(channel, original).is_ok()
        {
            entry = entry.child(
                button_face(
                    format!("forward-bundle-source-{in_timeline}-{id}-{original}"),
                    "View original",
                )
                .on_press_tx(move |s: &mut State, tx| {
                    s.reveal_message(channel, original, parent, tx)
                }),
            );
        }
        for attachment in message
            .attachments
            .iter()
            .filter(|file| source.attachment_ids.contains(&file.id))
        {
            entry = entry.child(attachment_actions(
                s,
                format!("export-{in_timeline}-{}", attachment.id),
                attachment,
                !s.channel_archived(s.active),
            ));
        }
        snapshots = snapshots.child(entry);
    }
    content.child(snapshots)
}

#[cfg(test)]
mod tests {
    use rune::{Env, Ime, Runtime};

    use super::*;
    use crate::{Workspace, view};

    #[test]
    fn rune_forwards_one_bundle_to_each_selected_destination() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        let target = db.create_channel("Review").unwrap();
        let backup = db.create_channel("Backup").unwrap();
        let first = db.post_message(channel, None, "First").unwrap();
        let second = db.post_message(channel, None, "Second").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1150.0, 850.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..28 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "select-messages-0");
        press(&mut rt, &format!("select-message-true-{second}"));
        press(&mut rt, &format!("select-message-true-{first}"));
        press(&mut rt, "forward-selection");
        press(&mut rt, &format!("forward-channel-{target}"));
        press(&mut rt, &format!("forward-channel-{backup}"));
        assert_eq!(rt.state.forward.as_ref().unwrap().targets.len(), 2);
        press(&mut rt, "forward-note");
        rt.ime(Ime::Commit("Review both".into()));
        press(&mut rt, "send-forward");
        assert_eq!(rt.state.active, target);
        assert_eq!(rt.state.messages.len(), 1);
        let message = &rt.state.messages[0];
        let bundle = message.forwarded_bundle.as_ref().unwrap();
        assert_eq!(bundle.note, "Review both");
        assert_eq!(
            bundle
                .items
                .iter()
                .map(|item| item.source_id)
                .collect::<Vec<_>>(),
            [first, second]
        );
        assert!(
            rt.find(&format!("forward-bundle-true-{}", message.id))
                .is_some()
        );
        let copy = rt.state.db.messages(backup, None).unwrap().pop().unwrap();
        assert_eq!(copy.forwarded_bundle.unwrap().note, "Review both");
    }
}
