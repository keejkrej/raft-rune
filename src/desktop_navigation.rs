use raft_rune::artifacts::ArtifactReference;
use rune::{Chord, ChordKey, ChordMod, KeyEvent, KeyPlatform};

use super::{El, HistorySlice, InboxView, State, Tx, button_face, col, row};

const HISTORY_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Channel(i64, Option<i64>),
    ChannelTasks(i64, Option<i64>),
    Inbox(InboxView),
    Saved,
    Drafts,
    Members,
    Computers,
    Profile,
    WorkspaceTasks(Option<(i64, i64)>),
    Artifacts(Option<(i64, i64)>),
}

#[derive(Clone, Copy)]
enum Direction {
    Back,
    Forward,
}

impl Direction {
    fn offset(self) -> isize {
        match self {
            Self::Back => -1,
            Self::Forward => 1,
        }
    }

    fn chord(self) -> Chord {
        let (key, modifier) = match (KeyPlatform::current(), self) {
            (KeyPlatform::Mac, Self::Back) => (ChordKey::Char('['), ChordMod::Primary),
            (KeyPlatform::Mac, Self::Forward) => (ChordKey::Char(']'), ChordMod::Primary),
            (_, Self::Back) => (ChordKey::Left, ChordMod::Alt),
            (_, Self::Forward) => (ChordKey::Right, ChordMod::Alt),
        };
        Chord::new(key).with(modifier)
    }
}

pub(super) struct Navigation {
    places: Vec<Place>,
    index: usize,
}

impl Navigation {
    pub(super) fn new(channel: i64) -> Self {
        Self {
            places: vec![Place::Channel(channel, None)],
            index: 0,
        }
    }

    fn observe(&mut self, place: Place) {
        if self.places[self.index] != place {
            self.places.truncate(self.index + 1);
            if self.places.len() == HISTORY_LIMIT {
                self.places.remove(0);
            }
            self.places.push(place);
            self.index = self.places.len() - 1;
        }
    }

    fn next(&self, direction: Direction) -> Option<usize> {
        self.index
            .checked_add_signed(direction.offset())
            .filter(|&index| index < self.places.len())
    }

    fn remove(&mut self, index: usize) {
        self.places.remove(index);
        if index < self.index {
            self.index -= 1;
        }
    }
}

impl State {
    fn current_place(&self) -> Place {
        if self.profile_edit.is_some() {
            Place::Profile
        } else if self.members_page.is_some() {
            Place::Members
        } else if self.computer_page.is_some() {
            Place::Computers
        } else if self.showing_inbox {
            Place::Inbox(self.inbox_view)
        } else if let Some(artifacts) = &self.artifacts_page {
            Place::Artifacts(artifacts.history_revision())
        } else if self.saved_list.is_some() {
            Place::Saved
        } else if self.workspace_tasks.is_some() {
            Place::WorkspaceTasks(
                self.task_status_panel
                    .as_ref()
                    .map(|panel| (panel.channel, panel.id)),
            )
        } else if self.draft_list.is_some() {
            Place::Drafts
        } else if self.showing_tasks {
            Place::ChannelTasks(
                self.active,
                self.task_status_panel
                    .as_ref()
                    .filter(|panel| panel.channel == self.active)
                    .map(|panel| panel.id),
            )
        } else {
            Place::Channel(self.active, self.thread)
        }
    }

    pub(super) fn observe_navigation(&mut self) {
        self.navigation.observe(self.current_place());
    }

    pub(super) fn navigation_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        for direction in [Direction::Back, Direction::Forward] {
            if direction.chord().matches_tx(event, tx) {
                if !tx.key_repeat() {
                    self.step_navigation(direction, tx);
                }
                return true;
            }
        }
        false
    }

    fn step_navigation(&mut self, direction: Direction, tx: &mut Tx) {
        self.observe_navigation();
        let current = self.navigation.places[self.navigation.index];
        while let Some(index) = self.navigation.next(direction) {
            let place = self.navigation.places[index];
            if place == current {
                self.navigation.remove(index);
                continue;
            }
            match self.place_available(place) {
                Ok(true) => {
                    self.restore_place(place, tx);
                    if self.current_place() == place {
                        self.navigation.index = index;
                    }
                    return;
                }
                Ok(false) => self.navigation.remove(index),
                Err(error) => {
                    self.error = Some(error.to_string());
                    return;
                }
            }
        }
    }

    fn place_available(&self, place: Place) -> rusqlite::Result<bool> {
        let member = self.local_member.id;
        let task = match place {
            Place::Channel(channel, root) => {
                return Ok(self.channels.iter().any(|entry| entry.id == channel)
                    && self.db.member_can_read_channel(member, channel)?
                    && match root {
                        Some(id) => self
                            .db
                            .message_at(channel, None, id)?
                            .is_some_and(|message| !message.deleted || message.replies > 0),
                        None => true,
                    });
            }
            Place::ChannelTasks(channel, task) => {
                if !self.channels.iter().any(|entry| entry.id == channel)
                    || !self.db.member_can_read_channel(member, channel)?
                {
                    return Ok(false);
                }
                task.map(|id| (channel, id))
            }
            Place::WorkspaceTasks(task) => task,
            Place::Artifacts(Some((id, revision))) => {
                return match self.db.artifact_files(member, id, revision) {
                    Ok(_) => Ok(true),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
                    Err(error) => Err(error),
                };
            }
            _ => None,
        };
        match task {
            Some((channel, id)) => Ok(self.db.member_can_read_channel(member, channel)?
                && self.db.tasks(channel)?.iter().any(|task| task.id == id)),
            None => Ok(true),
        }
    }

    fn restore_place(&mut self, place: Place, tx: &mut Tx) {
        match place {
            Place::Channel(channel, _) | Place::ChannelTasks(channel, _) => {
                self.channel_files = None;
                self.showing_channel_details = false;
                self.select_channel(channel, false);
                if self.error.is_some() {
                    return;
                }
                self.thread = None;
                self.thread_outline = None;
                self.showing_tasks = false;
                self.task_status_panel = None;
                match place {
                    Place::Channel(_, Some(root)) => {
                        self.error = self
                            .load_thread(root, HistorySlice::Latest)
                            .err()
                            .map(|error| error.to_string());
                    }
                    Place::ChannelTasks(_, task) => {
                        self.showing_tasks = true;
                        if let Some(id) = task {
                            self.load_task_history(channel, id);
                            tx.scroll_into_view(format!("channel-task-{id}"));
                        }
                    }
                    _ => {}
                }
            }
            Place::Inbox(view) => {
                self.show_inbox();
                if self.inbox_view != view {
                    self.select_inbox_view(view);
                }
            }
            Place::Saved => self.show_saved(),
            Place::Drafts => self.show_drafts(),
            Place::Members => self.show_members(),
            Place::Computers => self.show_computers(),
            Place::Profile => self.open_profile(tx),
            Place::WorkspaceTasks(task) => {
                self.show_workspace_tasks();
                if self.error.is_none()
                    && let Some((channel, id)) = task
                {
                    self.load_task_history(channel, id);
                }
            }
            Place::Artifacts(Some((id, revision))) => {
                self.open_artifact_reference(ArtifactReference {
                    id,
                    revision: Some(revision),
                });
            }
            Place::Artifacts(None) => self.show_artifacts(),
        }
    }
}

pub(super) fn controls(s: &State, compact: bool) -> El {
    let pending = s.navigation.places[s.navigation.index] != s.current_place();
    let mut controls = if compact { col() } else { row() }.gap(4.0);
    for (direction, key, title, glyph) in [
        (Direction::Back, "navigate-back", "Back", "‹"),
        (Direction::Forward, "navigate-forward", "Forward", "›"),
    ] {
        let available = if pending {
            matches!(direction, Direction::Back)
        } else {
            s.navigation.next(direction).is_some()
        };
        controls = controls.child(
            button_face(key, if compact { glyph } else { title })
                .label(title)
                .shortcut_hint(direction.chord().label_on(KeyPlatform::current()))
                .disabled(!available)
                .on_press_tx(move |s: &mut State, tx| s.step_navigation(direction, tx)),
        );
    }
    controls
}

pub(super) fn back_hint() -> String {
    Direction::Back.chord().label_on(KeyPlatform::current())
}

pub(super) fn forward_hint() -> String {
    Direction::Forward.chord().label_on(KeyPlatform::current())
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, Mods, Runtime};

    use super::*;
    use crate::{Workspace, view};

    #[test]
    fn history_revisits_threads_and_pages_skips_search_and_prunes_deleted_channels() {
        let db = Workspace::open(":memory:").unwrap();
        let general = db.channels().unwrap()[0].id;
        let design = db.create_channel("Design").unwrap();
        let shipping = db.create_channel("Shipping").unwrap();
        let root = db.post_message(design, None, "Design scope").unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 820.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.poll = Some(State::poll_workspace);
        rt.on_key = Some(State::window_shortcut);
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..16 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let step_key = |rt: &mut Runtime<State>, direction| {
            let (key, mods) = match (KeyPlatform::current(), direction) {
                (KeyPlatform::Mac, Direction::Back) => (
                    Key::Command('['),
                    Mods {
                        cmd: true,
                        logo: true,
                        ..Mods::default()
                    },
                ),
                (KeyPlatform::Mac, Direction::Forward) => (
                    Key::Command(']'),
                    Mods {
                        cmd: true,
                        logo: true,
                        ..Mods::default()
                    },
                ),
                (_, direction) => (
                    if matches!(direction, Direction::Back) {
                        Key::Left
                    } else {
                        Key::Right
                    },
                    Mods {
                        alt: true,
                        ..Mods::default()
                    },
                ),
            };
            rt.key(KeyEvent { key, mods });
            rt.frame(1.0 / 60.0);
        };

        press(&mut rt, &format!("channel-{design}"));
        press(&mut rt, &format!("thread-{root}"));
        press(&mut rt, "show-inbox");
        press(&mut rt, "show-workspace-search");
        assert!(rt.find("search-query").is_some());
        press(&mut rt, "close-search");
        assert!(rt.state.showing_inbox);
        assert_eq!(
            rt.state.navigation.places,
            [
                Place::Channel(general, None),
                Place::Channel(design, None),
                Place::Channel(design, Some(root)),
                Place::Inbox(InboxView::Unread),
            ]
        );

        press(&mut rt, "navigate-back");
        assert_eq!(rt.state.current_place(), Place::Channel(design, Some(root)));
        step_key(&mut rt, Direction::Back);
        assert_eq!(rt.state.current_place(), Place::Channel(design, None));
        step_key(&mut rt, Direction::Forward);
        assert_eq!(rt.state.current_place(), Place::Channel(design, Some(root)));

        press(&mut rt, &format!("channel-{shipping}"));
        step_key(&mut rt, Direction::Forward);
        assert_eq!(rt.state.current_place(), Place::Channel(shipping, None));
        assert!(
            !rt.state
                .navigation
                .places
                .contains(&Place::Inbox(InboxView::Unread))
        );

        rt.update(|s, _| {
            s.db.delete_channel(s.local_member.id, design).unwrap();
            s.refresh_workspace_views().unwrap();
        });
        step_key(&mut rt, Direction::Back);
        assert_eq!(rt.state.current_place(), Place::Channel(general, None));
        assert_eq!(
            rt.state.navigation.places,
            [
                Place::Channel(general, None),
                Place::Channel(shipping, None)
            ]
        );
        step_key(&mut rt, Direction::Forward);
        assert_eq!(rt.state.current_place(), Place::Channel(shipping, None));
    }
}
