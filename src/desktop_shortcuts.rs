use rune::{Chord, ChordKey, ChordMod, KeyEvent, KeyPlatform};

use super::{
    El, MODIFIER_ENTER, ScrollSpec, State, Tx, button_face, col, ink, label, line, muted, paper,
    row, sidebar_color, text, type_,
};

const SEARCH: Chord = primary('k');
const FIND: Chord = primary('f');
const SIDEBAR_TOGGLE: Chord = primary('\\');
const HELP: Chord = primary('/');
const PROFILE: Chord = primary(',');
const ESCAPE: Chord = Chord::new(ChordKey::Escape);

const fn primary(key: char) -> Chord {
    Chord::new(ChordKey::Char(key)).with(ChordMod::Primary)
}

pub(super) fn search_hint() -> String {
    chord_label(SEARCH)
}

pub(super) fn find_hint() -> String {
    chord_label(FIND)
}

pub(super) fn profile_hint() -> String {
    chord_label(PROFILE)
}

fn chord_label(chord: Chord) -> String {
    chord.label_on(KeyPlatform::current())
}

impl State {
    pub(super) fn window_shortcut(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if self.attachment_preview.is_some() {
            return false;
        }
        if HELP.matches_tx(event, tx) || self.showing_shortcuts && ESCAPE.matches_tx(event, tx) {
            if !tx.key_repeat() {
                self.toggle_shortcuts(tx);
            }
        } else if self.workspace_picker.is_some() || self.showing_shortcuts {
            return false;
        } else if self.navigation_key(event, tx) {
            return true;
        } else if SEARCH.matches_tx(event, tx) {
            self.focus_scoped_search(None, None, tx);
        } else if FIND.matches_tx(event, tx) {
            let thread = self.search.as_ref().and_then(|search| search.thread);
            self.focus_scoped_search(Some(self.active), thread, tx);
        } else if SIDEBAR_TOGGLE.matches_tx(event, tx) {
            if !tx.key_repeat() {
                self.toggle_sidebar(tx);
            }
        } else if PROFILE.matches_tx(event, tx) {
            if self.profile_edit.is_none() {
                self.open_profile(tx);
            } else if self.search.is_some() {
                self.close_search();
            }
        } else if self.search.is_some() && ESCAPE.matches_tx(event, tx) {
            self.close_search();
        } else {
            return false;
        }
        true
    }

    pub(super) fn thread_search_key(&mut self, thread: i64, event: &KeyEvent, tx: &mut Tx) -> bool {
        if FIND.matches_tx(event, tx) {
            self.focus_scoped_search(Some(self.active), Some(thread), tx);
            true
        } else {
            false
        }
    }

    pub(super) fn search_escape_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if ESCAPE.matches_tx(event, tx) {
            self.close_search();
            true
        } else {
            false
        }
    }

    pub(super) fn close_search(&mut self) {
        self.search = None;
        self.error = None;
    }

    fn focus_scoped_search(&mut self, channel: Option<i64>, thread: Option<i64>, tx: &mut Tx) {
        if self
            .search
            .as_ref()
            .is_some_and(|search| search.channel == channel && search.thread == thread)
        {
            tx.focus_when_shown("search-query", true);
        } else {
            self.open_scoped_search(channel, thread, tx);
        }
    }

    fn toggle_sidebar(&mut self, tx: &mut Tx) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        if tx.focused() == Some("toggle-sidebar") {
            tx.focus_when_shown("toggle-sidebar", true);
        }
    }

    fn toggle_shortcuts(&mut self, tx: &mut Tx) {
        self.showing_shortcuts = !self.showing_shortcuts;
        if self.showing_shortcuts {
            tx.focus_when_shown("close-shortcuts", true);
        }
    }
}

fn sidebar_toggle(title: &str) -> El {
    button_face("toggle-sidebar", title)
        .shortcut_hint(chord_label(SIDEBAR_TOGGLE))
        .on_press_tx(State::toggle_sidebar)
}

pub(super) fn sidebar_actions(new_section: El) -> El {
    row()
        .gap(4.0)
        .child(new_section.grow(1.0).min_w(0.0))
        .child(sidebar_toggle("‹").label("Hide sidebar"))
        .child(
            button_face("show-shortcuts", "?")
                .label("Keyboard shortcuts")
                .shortcut_hint(chord_label(HELP))
                .on_press_tx(State::toggle_shortcuts),
        )
}

pub(super) fn collapsed_sidebar(s: &State) -> El {
    col()
        .h_full()
        .fill(sidebar_color())
        .padding(4.0)
        .gap(4.0)
        .child(sidebar_toggle("☰").label("Show sidebar"))
        .child(super::desktop_navigation::controls(s, true))
}

pub(super) fn view(s: &State) -> El {
    let (send, newline) = if s.send_with_modifier {
        (MODIFIER_ENTER.to_owned(), "Enter or Shift+Enter")
    } else {
        (format!("Enter or {MODIFIER_ENTER}"), "Shift+Enter")
    };
    let mut content = col()
        .gap(8.0)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default());
    content = content
        .child(section("Navigation"))
        .child(shortcut("Go back", super::desktop_navigation::back_hint()))
        .child(shortcut(
            "Go forward",
            super::desktop_navigation::forward_hint(),
        ))
        .child(shortcut(
            "Search across channels outside message editors",
            search_hint(),
        ))
        .child(shortcut(
            "Search the channel or the focused thread",
            find_hint(),
        ))
        .child(shortcut(
            "Show or hide the sidebar",
            chord_label(SIDEBAR_TOGGLE),
        ))
        .child(shortcut("Open your profile", profile_hint()))
        .child(shortcut(
            "Show or close keyboard shortcuts",
            chord_label(HELP),
        ))
        .child(section("Message editor"))
        .child(shortcut("Send", send))
        .child(shortcut("Insert a new line", newline))
        .child(shortcut(
            "Send as task from a channel",
            chord_label(
                Chord::new(ChordKey::Enter)
                    .with(ChordMod::Primary)
                    .with(ChordMod::Shift),
            ),
        ))
        .child(shortcut("Bold", chord_label(primary('b'))))
        .child(shortcut("Italic", chord_label(primary('i'))))
        .child(shortcut("Insert or edit a link", search_hint()));
    let page = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(16.0)
        .padding(24.0)
        .child(
            row()
                .gap(12.0)
                .items_center()
                .child(button_face("close-shortcuts", "Back").on_press_tx(State::toggle_shortcuts))
                .child(text("Keyboard shortcuts").font(type_::TITLE).color(ink())),
        )
        .child(content);
    row().w_full().h_full().fill(paper()).child(page)
}

fn section(title: &str) -> El {
    text(title).font(type_::LABEL).color(muted()).pt(8.0)
}

fn shortcut(title: &str, keys: impl Into<String>) -> El {
    row()
        .items_center()
        .gap(8.0)
        .py(6.0)
        .max_w(580.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], line())
        .child(label(title, ink()).grow(1.0).min_w(0.0))
        .child(label(keys, muted()))
}
