use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeZone};
use chrono_tz::Tz;
use raft_rune::reminders;
use rune::{Taskbar, WindowHandle};

use super::{
    Color, El, NotificationLevel, State, Tx, Workspace, button_face, col, ink, label, muted, row,
    selected_color,
};

#[derive(Clone, Copy)]
enum PausePreset {
    Seconds(i64),
    TomorrowMorning,
}

impl PausePreset {
    fn deadline(self, now: i64, zone: Tz) -> Option<i64> {
        match self {
            Self::Seconds(seconds) => reminders::due_after(seconds, now).ok(),
            Self::TomorrowMorning => {
                let tomorrow = DateTime::from_timestamp(now, 0)?
                    .with_timezone(&zone)
                    .date_naive()
                    .succ_opt()?;
                zone.from_local_datetime(&tomorrow.and_hms_opt(9, 0, 0)?)
                    .earliest()
                    .map(|time| time.timestamp())
            }
        }
    }
}

fn system_zone() -> Tz {
    reminders::system_zone().parse().unwrap_or(chrono_tz::UTC)
}

pub(super) fn channel_notification_controls(s: &State, channel: i64) -> El {
    let level = s.channel_notification_levels.get(&channel).copied();
    let inherited = match s.notification_level {
        NotificationLevel::All => "All activity",
        NotificationLevel::Mentions => "Mentions",
        NotificationLevel::Off => "Off",
    };
    let default_label = format!("Default ({inherited})");
    let mut options = row()
        .gap(4.0)
        .flex_wrap()
        .role("group")
        .label("Channel notifications");
    for (choice, key, title) in [
        (None, "channel-notify-default", default_label.as_str()),
        (
            Some(NotificationLevel::All),
            "channel-notify-all",
            "All activity",
        ),
        (
            Some(NotificationLevel::Mentions),
            "channel-notify-mentions",
            "Mentions",
        ),
        (Some(NotificationLevel::Off), "channel-notify-off", "Off"),
    ] {
        let selected = level == choice;
        options = options.child(
            button_face(key, title)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press_tx(move |s: &mut State, tx| {
                    s.save_notification_levels(tx, |db| {
                        db.set_channel_notification_level(channel, choice)
                    })
                }),
        );
    }
    col()
        .gap(4.0)
        .child(label("Channel notifications", ink()))
        .child(options)
}

pub(super) fn notification_controls(s: &State) -> El {
    let mut options = row()
        .gap(4.0)
        .flex_wrap()
        .role("group")
        .label("Desktop notifications");
    for (level, key, name) in [
        (NotificationLevel::All, "notify-all", "All activity"),
        (
            NotificationLevel::Mentions,
            "notify-mentions",
            "Mentions and direct messages",
        ),
        (NotificationLevel::Off, "notify-off", "Off"),
    ] {
        let selected = level == s.notification_level;
        options = options.child(
            button_face(key, name)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press_tx(move |s: &mut State, tx| s.set_notification_level(level, tx)),
        );
    }
    let now = reminders::now();
    let paused_until = s.notification_pause_until.filter(|until| *until > now);
    let mut pause = row()
        .gap(4.0)
        .flex_wrap()
        .role("group")
        .label("Pause notifications");
    for (preset, key, title) in [
        (
            PausePreset::Seconds(30 * 60),
            "pause-notifications-30m",
            "30 minutes",
        ),
        (
            PausePreset::Seconds(60 * 60),
            "pause-notifications-1h",
            "1 hour",
        ),
        (
            PausePreset::Seconds(120 * 60),
            "pause-notifications-2h",
            "2 hours",
        ),
        (
            PausePreset::TomorrowMorning,
            "pause-notifications-tomorrow",
            "Tomorrow at 09:00",
        ),
    ] {
        pause = pause.child(
            button_face(key, title).on_press_tx(move |s: &mut State, tx| {
                if let Some(until) = preset.deadline(reminders::now(), system_zone()) {
                    s.set_notification_pause(Some(until), tx);
                } else {
                    s.error =
                        Some("Could not calculate a notification pause for that time.".into());
                }
            }),
        );
    }
    let mut controls = col()
        .gap(6.0)
        .child(label("Desktop notifications", ink()))
        .child(options)
        .child(label("Pause notifications", ink()))
        .child(pause);
    if let Some(until) = paused_until {
        let message = DateTime::from_timestamp(until, 0)
            .map(|time| {
                format!(
                    "Paused until {}",
                    time.with_timezone(&system_zone()).format("%a %d %b, %H:%M")
                )
            })
            .unwrap_or_else(|| "Notifications paused".into());
        controls = controls.child(
            row()
                .gap(8.0)
                .items_center()
                .child(label(message, muted()).key("notifications-paused"))
                .child(
                    button_face("resume-notifications", "Resume now")
                        .on_press_tx(|s: &mut State, tx| s.set_notification_pause(None, tx)),
                ),
        );
    }
    controls
}

#[derive(Default)]
struct Activity {
    message: Option<i64>,
    task_comment: Option<i64>,
    artifact_notice: Option<i64>,
    due_reminders: HashSet<(i64, i64)>,
}

impl Activity {
    fn advance(&mut self, next: Self) -> bool {
        let changed = next.message > self.message
            || next.task_comment > self.task_comment
            || next.artifact_notice > self.artifact_notice
            || !next.due_reminders.is_subset(&self.due_reminders);
        self.message = self.message.max(next.message);
        self.task_comment = self.task_comment.max(next.task_comment);
        self.artifact_notice = self.artifact_notice.max(next.artifact_notice);
        self.due_reminders = next.due_reminders;
        changed
    }
}

pub(super) struct DesktopAttention {
    window: Option<WindowHandle>,
    applied_badge: Option<u32>,
    focused: bool,
    paused: bool,
    activity: Option<Activity>,
}

impl Default for DesktopAttention {
    fn default() -> Self {
        Self {
            window: None,
            applied_badge: None,
            focused: true,
            paused: false,
            activity: None,
        }
    }
}

impl DesktopAttention {
    pub(super) fn inherit_window(&mut self, previous: &mut Self) {
        self.window = previous.window.take();
        self.focused = previous.focused;
        if let Some(window) = &self.window {
            window.flash(false);
        }
    }

    fn observe(&mut self, activity: Activity, paused: bool) -> bool {
        let was_paused = std::mem::replace(&mut self.paused, paused);
        if let Some(previous) = &mut self.activity {
            previous.advance(activity) && !self.focused && !paused && !was_paused
        } else {
            self.activity = Some(activity);
            false
        }
    }
}

impl State {
    fn set_notification_pause(&mut self, until: Option<i64>, tx: &mut Tx) {
        // Include arrivals committed by other processes during the pause before resuming.
        let result = self
            .refresh_from_external_commit()
            .and_then(|_| self.db.set_notification_pause_until(until));
        match result {
            Ok(()) => {
                self.notification_pause_until = until;
                self.update_desktop_attention(tx);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Could not update the notification pause. {error}"))
            }
        }
    }

    fn set_notification_level(&mut self, level: NotificationLevel, tx: &mut Tx) {
        self.save_notification_levels(tx, |db| db.set_notification_level(level));
    }

    fn save_notification_levels(
        &mut self,
        tx: &mut Tx,
        save: impl FnOnce(&Workspace) -> rusqlite::Result<()>,
    ) {
        let result = save(&self.db).and_then(|()| {
            Ok((
                self.db.notification_level()?,
                self.db.channel_notification_levels()?,
                self.db.unread_mention_watermarks(self.local_member.id)?,
            ))
        });
        match result {
            Ok((level, channels, mentions)) => {
                self.apply_notification_levels(level, channels, mentions);
                self.update_desktop_attention(tx);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Could not save desktop notifications. {error}"))
            }
        }
    }

    pub(super) fn apply_notification_levels(
        &mut self,
        level: NotificationLevel,
        channels: HashMap<i64, NotificationLevel>,
        mentions: (Option<i64>, Option<i64>),
    ) {
        if self.notification_level != level || self.channel_notification_levels != channels {
            self.notification_level = level;
            self.channel_notification_levels = channels;
            self.reset_notification_activity();
        }
        self.unread_mentions = mentions;
    }

    pub(super) fn apply_notification_mutes(&mut self, muted: HashSet<i64>) {
        if self.muted_channels != muted {
            self.muted_channels = muted;
            self.reset_notification_activity();
        }
    }

    fn reset_notification_activity(&mut self) {
        self.desktop_attention.activity = None;
        if let Some(window) = &self.desktop_attention.window {
            window.flash(false);
        }
    }

    fn effective_channel_notification_level(&self, channel: i64) -> NotificationLevel {
        let level = self
            .channel_notification_levels
            .get(&channel)
            .copied()
            .unwrap_or(self.notification_level);
        if level == NotificationLevel::All && self.muted_channels.contains(&channel) {
            NotificationLevel::Mentions
        } else {
            level
        }
    }

    pub(super) fn inbox_unread_count(&self) -> u64 {
        let conversations = self.unread.iter().map(|entry| {
            entry
                .activity_count
                .max(i64::from(entry.has_muted_mention || entry.manually_unread))
        });
        let tasks = self.followed_tasks.iter().map(|task| task.unread);
        let due = self
            .reminders
            .iter()
            .filter(|reminder| reminder.pending_at.is_some())
            .count();
        conversations
            .chain(tasks)
            .map(|unread| u64::try_from(unread).unwrap_or(0))
            .chain([due as u64, self.artifact_notices.len() as u64])
            .fold(0, u64::saturating_add)
    }

    pub(super) fn attach_desktop_window(&mut self, window: WindowHandle, tx: &mut Tx) {
        self.window_appearance = None;
        self.sync_window_appearance(tx);
        self.desktop_attention.window = Some(window);
        self.desktop_attention.applied_badge = None;
        self.update_desktop_attention(tx);
    }

    pub(super) fn desktop_window_focus(&mut self, focused: bool, _: &mut Tx) {
        self.desktop_attention.focused = focused;
        if focused && let Some(window) = &self.desktop_attention.window {
            window.flash(false);
        }
    }

    fn notification_activity(&self) -> Activity {
        let all = self.notification_level == NotificationLevel::All;
        let workspace_enabled = self.notification_level != NotificationLevel::Off;
        let latest_message = self
            .unread
            .iter()
            .filter(|entry| entry.activity_count > 0 || entry.has_muted_mention)
            .filter(
                |entry| match self.effective_channel_notification_level(entry.channel_id) {
                    NotificationLevel::All => true,
                    NotificationLevel::Mentions => {
                        !self.muted_channels.contains(&entry.channel_id)
                            && self.channels.iter().any(|channel| {
                                channel.id == entry.channel_id && channel.direct_handle.is_some()
                            })
                    }
                    NotificationLevel::Off => false,
                },
            )
            .filter_map(|entry| entry.activity_through)
            .max();
        let latest_comment = self
            .followed_tasks
            .iter()
            .filter(|task| {
                task.unread > 0
                    && self.effective_channel_notification_level(task.channel_id)
                        == NotificationLevel::All
            })
            .filter_map(|task| task.activity_through)
            .max();
        Activity {
            message: latest_message.max(self.unread_mentions.0),
            task_comment: latest_comment.max(self.unread_mentions.1),
            artifact_notice: self
                .artifact_notices
                .iter()
                .filter(|notice| workspace_enabled && (all || notice.reason == "mentioned"))
                .map(|notice| notice.id)
                .max(),
            due_reminders: self
                .reminders
                .iter()
                .filter(|_| workspace_enabled)
                .filter_map(|reminder| {
                    reminder
                        .pending_revision
                        .map(|revision| (reminder.id, revision))
                })
                .collect(),
        }
    }

    pub(super) fn update_desktop_attention(&mut self, tx: &mut Tx) -> bool {
        self.update_desktop_attention_at(reminders::now(), tx)
    }

    fn update_desktop_attention_at(&mut self, now: i64, tx: &mut Tx) -> bool {
        let count = if self.notification_level == NotificationLevel::Off {
            0
        } else {
            u32::try_from(self.inbox_unread_count()).unwrap_or(u32::MAX)
        };
        let activity = self.notification_activity();
        let paused = self
            .notification_pause_until
            .is_some_and(|until| until > now);
        let attention = &mut self.desktop_attention;
        let pause_changed = attention.paused != paused;
        let flash = attention.observe(activity, paused);
        if pause_changed
            && paused
            && let Some(window) = &attention.window
        {
            window.flash(false);
        }
        let badge_changed = attention.applied_badge != Some(count);
        if badge_changed || pause_changed {
            let mut title = if count == 0 {
                String::from("Raft")
            } else {
                format!("({count}) Raft")
            };
            if paused {
                title.push_str(" (notifications paused)");
            }
            tx.set_title(title);
        }
        if badge_changed {
            if let Some(window) = &attention.window {
                window.set_taskbar(
                    Taskbar::new().badge(count, format!("{count} unread Raft activity")),
                );
                if count == 0 {
                    window.flash(false);
                }
            }
            attention.applied_badge = Some(count);
        }
        if flash && let Some(window) = &attention.window {
            window.flash(true);
        }
        pause_changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Workspace, view};

    #[test]
    fn attention_tracks_new_activity_only_while_unfocused() {
        let activity = |id| Activity {
            message: Some(id),
            ..Activity::default()
        };
        let mut current = DesktopAttention {
            focused: false,
            ..DesktopAttention::default()
        };
        assert!(!current.observe(activity(10), false));
        assert!(current.observe(activity(11), false));
        assert!(!current.observe(Activity::default(), false));
        assert!(!current.observe(activity(11), false));

        current.focused = true;
        assert!(!current.observe(activity(12), false));
        current.focused = false;
        assert!(!current.observe(activity(12), false));
        let mut next = DesktopAttention::default();
        next.inherit_window(&mut current);
        assert!(!next.focused);
        assert!(!next.observe(activity(100), false));
        assert!(next.observe(activity(101), false));
        assert!(!next.observe(activity(102), true));
        assert!(!next.observe(activity(103), true));
        assert!(!next.observe(activity(104), false));
        assert!(next.observe(activity(105), false));
    }

    #[test]
    fn notification_pause_persists_and_expires_without_hiding_unread_items() {
        fn utc(value: &str) -> i64 {
            DateTime::parse_from_rfc3339(value).unwrap().timestamp()
        }
        let berlin = chrono_tz::Europe::Berlin;
        let preset = PausePreset::TomorrowMorning;
        assert_eq!(
            preset.deadline(utc("2026-03-28T08:00:00Z"), berlin),
            Some(utc("2026-03-29T07:00:00Z"))
        );
        assert_eq!(
            preset.deadline(utc("2026-10-24T20:00:00Z"), berlin),
            Some(utc("2026-10-25T08:00:00Z"))
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        db.post_message_as(channel, None, "Already unread", agent)
            .unwrap();
        db.set_notification_level(NotificationLevel::Mentions)
            .unwrap();
        drop(db);
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute_batch("ALTER TABLE desktop_notification_settings DROP COLUMN paused_until; PRAGMA user_version = 76;").unwrap();
        drop(old);
        let db = Workspace::open(&path).unwrap();
        assert_eq!(
            db.notification_level().unwrap(),
            NotificationLevel::Mentions
        );
        let mut rt = rune::Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            rune::Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut rune::Runtime<State>, key: &str| {
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "show-profile");
        let before = reminders::now();
        press(&mut rt, "pause-notifications-30m");
        assert!(rt.find("notifications-paused").is_some());
        assert_eq!(rt.state.desktop_attention.applied_badge, Some(1));
        let reader = Workspace::open(&path).unwrap();
        let until = reader.notification_pause_until().unwrap().unwrap();
        assert!((before + 1800..=reminders::now() + 1800).contains(&until));
        assert_eq!(
            reader.notification_level().unwrap(),
            NotificationLevel::Mentions
        );
        assert_eq!(
            State::load(reader).unwrap().notification_pause_until,
            Some(until)
        );
        rt.update(|s, tx| {
            assert!(!s.update_desktop_attention_at(until - 1, tx));
            assert!(s.desktop_attention.paused);
            assert!(s.update_desktop_attention_at(until, tx));
            assert!(!s.desktop_attention.paused);
            assert_eq!(s.desktop_attention.applied_badge, Some(1));
        });
        press(&mut rt, "resume-notifications");
        assert!(rt.find("notifications-paused").is_none());
        assert_eq!(rt.state.db.notification_pause_until().unwrap(), None);
        assert_eq!(rt.state.notification_level, NotificationLevel::Mentions);
    }

    #[test]
    fn channel_notification_override_inherits_and_respects_activity_mutes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let other = db.create_channel("Other work").unwrap();
        let owner = db.local_member().unwrap().id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        db.join_public_channel(other, agent).unwrap();
        let writer = Workspace::open(&path).unwrap();
        let mut rt = rune::Runtime::new(
            State::load(db).unwrap(),
            view,
            (1050.0, 780.0),
            rune::Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut rune::Runtime<State>, key: &str| {
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let refresh = |rt: &mut rune::Runtime<State>| {
            rt.update(|s, tx| {
                assert!(s.refresh_from_external_commit().unwrap());
                s.update_desktop_attention(tx);
            });
        };
        press(&mut rt, "show-channel-details");
        press(&mut rt, "channel-notify-off");
        assert_eq!(
            writer.channel_notification_levels().unwrap().get(&channel),
            Some(&NotificationLevel::Off)
        );
        writer
            .post_message_as(channel, None, "@you this channel is quiet", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, None);
        assert_eq!(rt.state.inbox_unread_count(), 1);
        let elsewhere = writer
            .post_message_as(other, None, "Inherited alerts", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, Some(elsewhere));

        writer
            .set_notification_level(NotificationLevel::Off)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, None);
        press(&mut rt, "channel-notify-all");
        let override_post = writer
            .post_message_as(channel, None, "Explicitly enabled", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(
            rt.state.notification_activity().message,
            Some(override_post)
        );
        assert_eq!(rt.state.desktop_attention.applied_badge, Some(0));

        writer
            .mark_read(owner, channel, None, override_post)
            .unwrap();
        writer.set_activity_muted(owner, channel, true).unwrap();
        writer
            .post_message_as(channel, None, "Muted ordinary post", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, None);
        let mention = writer
            .post_message_as(channel, None, "@you can you review?", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, Some(mention));

        press(&mut rt, "channel-notify-default");
        assert!(writer.channel_notification_levels().unwrap().is_empty());
        assert_eq!(rt.state.notification_activity().message, None);
        assert_eq!(
            rt.state.effective_channel_notification_level(channel),
            NotificationLevel::Off
        );
    }

    #[test]
    fn notification_choices_persist_and_filter_background_activity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        let direct = db.open_direct_conversation(agent).unwrap();
        let root = db.post_message(channel, None, "First topic").unwrap();
        let writer = Workspace::open(&path).unwrap();
        let mut rt = rune::Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            rune::Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut rune::Runtime<State>, key: &str| {
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let refresh = |rt: &mut rune::Runtime<State>| {
            rt.update(|s, tx| {
                assert!(s.refresh_from_external_commit().unwrap());
                s.update_desktop_attention(tx);
            });
        };
        press(&mut rt, "show-profile");
        press(&mut rt, "notify-mentions");
        assert_eq!(
            writer.notification_level().unwrap(),
            NotificationLevel::Mentions
        );
        writer
            .post_message_as(channel, None, "Ordinary channel post", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, None);
        assert_eq!(rt.state.inbox_unread_count(), 1);

        let dm = writer
            .post_message_as(direct, None, "A direct message", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, Some(dm));
        let mention = writer
            .post_message_as(channel, Some(root), "@you can you review?", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.notification_activity().message, Some(mention));

        press(&mut rt, "notify-off");
        assert_eq!(writer.notification_level().unwrap(), NotificationLevel::Off);
        assert_eq!(rt.state.notification_activity().message, None);
        assert_eq!(rt.state.desktop_attention.applied_badge, Some(0));
        assert!(rt.state.inbox_unread_count() > 0);
        drop(rt);
        assert_eq!(
            State::load(Workspace::open(&path).unwrap())
                .unwrap()
                .notification_level,
            NotificationLevel::Off
        );
    }

    #[test]
    fn inbox_and_desktop_badge_agree_after_muted_activity_and_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let owner = db.local_member().unwrap().id;
        let agent = db.register_agent("reviewer", "Reviewer").unwrap();
        db.set_activity_muted(owner, channel, true).unwrap();
        let writer = Workspace::open(&path).unwrap();
        let mut rt = rune::Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 700.0),
            rune::Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let refresh = |rt: &mut rune::Runtime<State>| {
            rt.update(|s, tx| {
                s.refresh_from_external_commit().unwrap();
                s.update_desktop_attention(tx);
                let count = u32::try_from(s.inbox_unread_count()).unwrap();
                assert_eq!(s.desktop_attention.applied_badge, Some(count));
            });
        };
        refresh(&mut rt);
        writer
            .post_message_as(channel, None, "Ordinary update", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.inbox_unread_count(), 0);
        let mention = writer
            .post_message_as(channel, None, "@you, please review", agent)
            .unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.inbox_unread_count(), 1);
        writer.mark_read(owner, channel, None, mention).unwrap();
        refresh(&mut rt);
        assert_eq!(rt.state.inbox_unread_count(), 0);
    }
}
