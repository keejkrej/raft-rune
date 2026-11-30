use std::cell::Cell;

use raft_rune::workspace::{AppearanceMode, MessageTextSize, WorkspaceTheme};
use rune::{
    Color, ColorScheme, El, Tx, col, el, row, text,
    tok::{TextStyle, type_},
};

use super::{State, button_face};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Palette {
    pub ink: Color,
    pub muted: Color,
    pub paper: Color,
    pub card: Color,
    pub muted_fill: Color,
    pub sidebar: Color,
    pub line: Color,
    pub selected: Color,
    pub you: Color,
    pub you_soft: Color,
    pub sticker_ink: Color,
    pub frame: Color,
    pub frame_active: Color,
    pub frame_ink: Color,
    pub frame_muted: Color,
    pub frame_active_ink: Color,
    pub attention: Color,
    pub attention_soft: Color,
    pub danger: Color,
    pub danger_soft: Color,
    pub danger_strong: Color,
    pub success: Color,
    pub success_soft: Color,
    pub warning: Color,
    pub warning_soft: Color,
    pub info: Color,
    pub info_soft: Color,
}

// These values are linear sRGB, the color space Rune uses for UI colors.
const fn rgb(r: f32, g: f32, b: f32) -> Color {
    Color { r, g, b, a: 1.0 }
}

/// Convert OKLCH (the perceptual color space used in Raft Design tokens)
/// directly to linear sRGB `Color` as expected by Rune.
pub(super) fn oklch(l: f32, c: f32, h_deg: f32) -> Color {
    let h = h_deg.to_radians();
    let a = c * h.cos();
    let b = c * h.sin();

    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_35 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;

    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;

    let r = (4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_94 * s3).clamp(0.0, 1.0);
    let g = (-1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_4 * s3).clamp(0.0, 1.0);
    let b = (-0.004_196_086_3 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3).clamp(0.0, 1.0);
    Color { r, g, b, a: 1.0 }
}

const STICKER_INK: Color = rgb(0.0202886, 0.0193824, 0.0152085);
const LIGHT_PAPER: Color = Color::WHITE;
const LIGHT_SELECTED: Color = rgb(1.0, 0.7758222, 0.184_475);
const DARK_SELECTED: Color = rgb(0.125, 0.077, 0.015);

fn base_light() -> Palette {
    Palette {
        ink: STICKER_INK,
        muted: rgb(0.1328683, 0.1274377, 0.1046165),
        paper: LIGHT_PAPER,
        card: LIGHT_PAPER,
        muted_fill: oklch(0.955, 0.012, 85.0),
        sidebar: rgb(0.9301109, 0.9130987, 0.8468732),
        line: rgb(0.7912979, 0.7605245, 0.6653873),
        selected: LIGHT_SELECTED,
        you: oklch(0.8829, 0.1623, 91.9),
        you_soft: oklch(0.9547, 0.0674, 93.62),
        sticker_ink: STICKER_INK,
        frame: oklch(0.8829, 0.1623, 91.9),
        frame_active: LIGHT_PAPER,
        frame_ink: STICKER_INK,
        frame_muted: oklch(0.42, 0.06, 90.0),
        frame_active_ink: STICKER_INK,
        attention: oklch(0.7999, 0.1308, 354.26),
        attention_soft: oklch(0.9141, 0.0482, 358.59),
        danger: oklch(0.711, 0.1682, 28.04),
        danger_soft: oklch(0.9259, 0.0344, 20.0),
        danger_strong: oklch(0.5154, 0.1715, 32.56),
        success: oklch(0.8272, 0.1354, 130.07),
        success_soft: oklch(0.9492, 0.0809, 130.43),
        warning: oklch(0.7855, 0.1227, 50.11),
        warning_soft: oklch(0.94, 0.045, 72.0),
        info: oklch(0.7833, 0.1353, 219.21),
        info_soft: oklch(0.9452, 0.0326, 226.3),
    }
}

fn base_dark() -> Palette {
    Palette {
        ink: rgb(0.835, 0.814, 0.746),
        muted: rgb(0.435, 0.404, 0.319),
        paper: rgb(0.012, 0.011, 0.010),
        card: oklch(0.24, 0.014, 85.0),
        muted_fill: oklch(0.20, 0.012, 85.0),
        sidebar: rgb(0.020, 0.018, 0.014),
        line: rgb(0.112, 0.092, 0.064),
        selected: DARK_SELECTED,
        you: oklch(0.8829, 0.1623, 91.9),
        you_soft: oklch(0.32, 0.06, 91.9),
        sticker_ink: STICKER_INK,
        frame: oklch(0.24, 0.04, 91.9),
        frame_active: oklch(0.8829, 0.1623, 91.9),
        frame_ink: oklch(0.96, 0.01, 90.0),
        frame_muted: oklch(0.78, 0.02, 90.0),
        frame_active_ink: STICKER_INK,
        attention: oklch(0.7999, 0.1308, 354.26),
        attention_soft: oklch(0.30, 0.07, 354.26),
        danger: oklch(0.711, 0.1682, 28.04),
        danger_soft: oklch(0.28, 0.06, 25.0),
        danger_strong: oklch(0.78, 0.14, 28.0),
        success: oklch(0.8272, 0.1354, 130.07),
        success_soft: oklch(0.28, 0.05, 130.0),
        warning: oklch(0.7855, 0.1227, 50.11),
        warning_soft: oklch(0.30, 0.06, 55.0),
        info: oklch(0.7833, 0.1353, 219.21),
        info_soft: oklch(0.28, 0.05, 220.0),
    }
}

/// Build the exact Raft Design palette for a `(WorkspaceTheme, dark)` pair.
/// Note: `selected`, `you`, `attention`, `danger`, `success`, `warning`, and `info`
/// are invariant semantic signals across every theme (including Boring Gray).
pub(super) fn palette_for(theme: WorkspaceTheme, dark: bool) -> Palette {
    let mut p = if dark { base_dark() } else { base_light() };
    match (theme, dark) {
        (WorkspaceTheme::RaftYellow, _) => {}
        (WorkspaceTheme::BoringGray, false) => {
            p.frame = oklch(0.975, 0.0, 0.0);
            p.sidebar = oklch(0.975, 0.0, 0.0);
            p.frame_active = oklch(0.92, 0.0, 0.0);
            p.frame_ink = oklch(0.2, 0.0, 0.0);
            p.frame_active_ink = oklch(0.2, 0.0, 0.0);
            p.frame_muted = oklch(0.45, 0.0, 0.0);
            p.muted_fill = oklch(0.95, 0.0, 0.0);
        }
        (WorkspaceTheme::BoringGray, true) => {
            p.frame = oklch(0.19, 0.0, 0.0);
            p.sidebar = oklch(0.19, 0.0, 0.0);
            p.paper = oklch(0.235, 0.0, 0.0);
            p.card = oklch(0.26, 0.0, 0.0);
            p.muted_fill = oklch(0.28, 0.0, 0.0);
            p.frame_active = oklch(0.32, 0.0, 0.0);
            p.frame_ink = oklch(0.93, 0.0, 0.0);
            p.frame_active_ink = oklch(0.96, 0.0, 0.0);
            p.frame_muted = oklch(0.7, 0.0, 0.0);
        }
        (WorkspaceTheme::Bots, false) => {
            p.frame = oklch(0.82, 0.04, 240.0);
            p.sidebar = oklch(0.985, 0.012, 240.0);
        }
        (WorkspaceTheme::Bots, true) => {
            p.frame = oklch(0.31, 0.04, 240.0);
            p.paper = oklch(0.235, 0.02, 240.0);
            p.sidebar = oklch(0.205, 0.022, 240.0);
            p.card = oklch(0.265, 0.02, 240.0);
        }
        (WorkspaceTheme::Critters, false) => {
            p.frame = oklch(0.87, 0.07, 60.0);
            p.sidebar = oklch(0.985, 0.012, 60.0);
        }
        (WorkspaceTheme::Critters, true) => {
            p.frame = oklch(0.31, 0.045, 60.0);
            p.paper = oklch(0.235, 0.02, 60.0);
            p.sidebar = oklch(0.205, 0.022, 60.0);
            p.card = oklch(0.265, 0.02, 60.0);
        }
        (WorkspaceTheme::Space, false) => {
            p.frame = oklch(0.30, 0.10, 293.0);
            p.sidebar = oklch(0.985, 0.012, 293.0);
            p.frame_ink = oklch(0.96, 0.01, 293.0);
            p.frame_muted = oklch(0.78, 0.03, 293.0);
        }
        (WorkspaceTheme::Space, true) => {
            p.frame = oklch(0.29, 0.085, 293.0);
            p.paper = oklch(0.235, 0.035, 293.0);
            p.sidebar = oklch(0.205, 0.039, 293.0);
            p.card = oklch(0.265, 0.035, 293.0);
        }
        (WorkspaceTheme::Desk, false) => {
            p.frame = oklch(0.83, 0.06, 75.0);
            p.sidebar = oklch(0.985, 0.012, 75.0);
        }
        (WorkspaceTheme::Desk, true) => {
            p.frame = oklch(0.31, 0.04, 75.0);
            p.paper = oklch(0.235, 0.02, 75.0);
            p.sidebar = oklch(0.205, 0.022, 75.0);
            p.card = oklch(0.265, 0.02, 75.0);
        }
        (WorkspaceTheme::Food, false) => {
            p.frame = oklch(0.88, 0.065, 355.0);
            p.sidebar = oklch(0.985, 0.012, 355.0);
        }
        (WorkspaceTheme::Food, true) => {
            p.frame = oklch(0.31, 0.055, 355.0);
            p.paper = oklch(0.235, 0.025, 355.0);
            p.sidebar = oklch(0.205, 0.028, 355.0);
            p.card = oklch(0.265, 0.025, 355.0);
        }
        (WorkspaceTheme::Quest, false) => {
            p.frame = oklch(0.40, 0.12, 25.0);
            p.sidebar = oklch(0.985, 0.012, 25.0);
            p.frame_ink = oklch(0.96, 0.01, 25.0);
            p.frame_muted = oklch(0.80, 0.03, 25.0);
        }
        (WorkspaceTheme::Quest, true) => {
            p.frame = oklch(0.31, 0.08, 25.0);
            p.paper = oklch(0.235, 0.03, 25.0);
            p.sidebar = oklch(0.205, 0.033, 25.0);
            p.card = oklch(0.265, 0.03, 25.0);
        }
        (WorkspaceTheme::Weather, false) => {
            p.frame = oklch(0.86, 0.085, 222.0);
            p.sidebar = oklch(0.985, 0.012, 222.0);
        }
        (WorkspaceTheme::Weather, true) => {
            p.frame = oklch(0.30, 0.055, 245.0);
            p.paper = oklch(0.235, 0.03, 245.0);
            p.sidebar = oklch(0.205, 0.033, 245.0);
            p.card = oklch(0.265, 0.03, 245.0);
        }
        (WorkspaceTheme::Plants, false) => {
            p.frame = oklch(0.80, 0.075, 158.0);
            p.sidebar = oklch(0.985, 0.012, 158.0);
        }
        (WorkspaceTheme::Plants, true) => {
            p.frame = oklch(0.30, 0.05, 158.0);
            p.paper = oklch(0.235, 0.025, 158.0);
            p.sidebar = oklch(0.205, 0.028, 158.0);
            p.card = oklch(0.265, 0.025, 158.0);
        }
        (WorkspaceTheme::Spooky, false) => {
            p.frame = oklch(0.77, 0.14, 52.0);
            p.sidebar = oklch(0.985, 0.012, 52.0);
        }
        (WorkspaceTheme::Spooky, true) => {
            p.frame = oklch(0.27, 0.06, 300.0);
            p.paper = oklch(0.235, 0.03, 300.0);
            p.sidebar = oklch(0.205, 0.033, 300.0);
            p.card = oklch(0.265, 0.03, 300.0);
        }
    }
    p
}

thread_local! {
    // Shared view helpers resolve colors while Rune builds the current window's elements.
    static DARK_VIEW: Cell<bool> = const { Cell::new(false) };
    static WORKSPACE_THEME: Cell<WorkspaceTheme> = const { Cell::new(WorkspaceTheme::RaftYellow) };
}

#[cfg(test)]
pub(super) fn with_appearance<T>(
    mode: AppearanceMode,
    system_dark: bool,
    render: impl FnOnce() -> T,
) -> T {
    with_theme(mode, WORKSPACE_THEME.get(), system_dark, render)
}

pub(super) fn with_theme<T>(
    mode: AppearanceMode,
    theme: WorkspaceTheme,
    system_dark: bool,
    render: impl FnOnce() -> T,
) -> T {
    struct Restore(bool, WorkspaceTheme);
    impl Drop for Restore {
        fn drop(&mut self) {
            DARK_VIEW.set(self.0);
            WORKSPACE_THEME.set(self.1);
        }
    }
    let dark = match mode {
        AppearanceMode::System => system_dark,
        AppearanceMode::Light => false,
        AppearanceMode::Dark => true,
    };
    let _restore = Restore(DARK_VIEW.replace(dark), WORKSPACE_THEME.replace(theme));
    render()
}

pub(super) fn is_dark() -> bool {
    DARK_VIEW.get()
}

pub(super) fn current_theme() -> WorkspaceTheme {
    WORKSPACE_THEME.get()
}

fn palette() -> Palette {
    palette_for(current_theme(), is_dark())
}

pub(super) fn ink() -> Color {
    palette().ink
}
pub(super) fn muted() -> Color {
    palette().muted
}
pub(super) fn paper() -> Color {
    palette().paper
}
pub(super) fn card() -> Color {
    palette().card
}
pub(super) fn sidebar_color() -> Color {
    palette().sidebar
}
pub(super) fn line() -> Color {
    palette().line
}
pub(super) fn selected_color() -> Color {
    palette().selected
}
pub(super) fn you_color() -> Color {
    palette().you
}
pub(super) fn sticker_ink() -> Color {
    palette().sticker_ink
}
pub(super) fn frame_color() -> Color {
    palette().frame
}
pub(super) fn frame_active() -> Color {
    palette().frame_active
}
pub(super) fn frame_ink() -> Color {
    palette().frame_ink
}
pub(super) fn frame_active_ink() -> Color {
    palette().frame_active_ink
}
pub(super) fn attention_color() -> Color {
    palette().attention
}
pub(super) fn danger_strong() -> Color {
    palette().danger_strong
}
pub(super) fn success_color() -> Color {
    palette().success
}
pub(super) fn warning_color() -> Color {
    palette().warning
}

pub(super) fn task_status_colors(status: &str) -> (Color, Color) {
    let p = palette();
    match status {
        "To Do" | "todo" => (p.warning_soft, p.ink),
        "In Progress" | "in_progress" => (p.info_soft, p.ink),
        "In Review" | "in_review" => (
            if is_dark() {
                oklch(0.30, 0.05, 294.5)
            } else {
                oklch(0.9492, 0.0176, 296.63)
            },
            p.ink,
        ),
        "Done" | "done" => (p.success_soft, p.ink),
        _ => (p.muted_fill, p.muted),
    }
}

impl State {
    pub(super) fn message_body_font(&self) -> TextStyle {
        let (size, line_height) = match self.message_text_size {
            MessageTextSize::Small => (12.0, 18.0),
            MessageTextSize::Medium => (14.0, 22.0),
            MessageTextSize::Large => (16.0, 26.0),
        };
        TextStyle {
            size,
            line_height,
            ..type_::BODY
        }
    }

    pub(super) fn message_composer_font(&self) -> TextStyle {
        let body = self.message_body_font();
        TextStyle {
            line_height: body.size * 1.5,
            ..body
        }
    }

    pub(super) fn message_metadata_font(&self) -> TextStyle {
        let delta = match self.message_text_size {
            MessageTextSize::Small => -1.0,
            MessageTextSize::Medium => 0.0,
            MessageTextSize::Large => 1.0,
        };
        TextStyle {
            size: type_::LABEL.size + delta,
            ..type_::LABEL
        }
    }

    fn set_message_text_size(&mut self, size: MessageTextSize) {
        self.error = match self.db.set_message_text_size(size) {
            Ok(()) => {
                self.message_text_size = size;
                None
            }
            Err(error) => Some(format!("Could not save message text size. {error}")),
        };
    }

    pub(super) fn sync_window_appearance(&mut self, tx: &mut Tx) {
        if self.window_appearance == Some(self.appearance_mode) {
            return;
        }
        let scheme = match self.appearance_mode {
            AppearanceMode::System => ColorScheme::System,
            AppearanceMode::Light => ColorScheme::Light,
            AppearanceMode::Dark => ColorScheme::Dark,
        };
        tx.set_color_scheme(scheme);
        self.window_appearance = Some(self.appearance_mode);
    }

    fn set_appearance(&mut self, mode: AppearanceMode, tx: &mut Tx) {
        self.error = match self.db.set_appearance_mode(mode) {
            Ok(()) => {
                self.appearance_mode = mode;
                self.sync_window_appearance(tx);
                None
            }
            Err(error) => Some(format!("Could not save appearance. {error}")),
        };
    }

    fn set_workspace_theme(&mut self, theme: WorkspaceTheme) {
        self.error = match self.db.set_workspace_theme(theme) {
            Ok(()) => {
                self.workspace_theme = theme;
                None
            }
            Err(error) => Some(format!("Could not save workspace theme. {error}")),
        };
    }
}

pub(super) fn controls(s: &State) -> El {
    let mut choices = row().gap(4.0).flex_wrap().role("group").label("Appearance");
    for (mode, key, title) in [
        (AppearanceMode::System, "appearance-system", "System"),
        (AppearanceMode::Light, "appearance-light", "Light"),
        (AppearanceMode::Dark, "appearance-dark", "Dark"),
    ] {
        let selected = mode == s.appearance_mode;
        choices = choices.child(
            button_face(key, title)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press_tx(move |s: &mut State, tx| s.set_appearance(mode, tx)),
        );
    }
    choices
}

pub(super) fn theme_controls(s: &State) -> El {
    let dark = is_dark();
    let mut choices = row()
        .gap(6.0)
        .flex_wrap()
        .role("group")
        .label("Workspace theme");
    for theme in WorkspaceTheme::ALL {
        let selected = s.workspace_theme == theme;
        let swatch = palette_for(theme, dark).frame;
        let key = format!("workspace-theme-{}", theme.as_str());
        choices =
            choices.child(
                row()
                    .key(key)
                    .role("radio")
                    .label(theme.display_name())
                    .checked(selected)
                    .px(8.0)
                    .py(5.0)
                    .gap(6.0)
                    .items_center()
                    .radius(6.0)
                    .border(1.0, if selected { sticker_ink() } else { line() })
                    .fill(if selected {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    })
                    .child(
                        el().size(12.0, 12.0)
                            .radius(3.0)
                            .fill(swatch)
                            .border(1.0, sticker_ink()),
                    )
                    .child(text(theme.display_name()).font(type_::LABEL).color(
                        if selected && !dark {
                            sticker_ink()
                        } else {
                            ink()
                        },
                    ))
                    .on_press(move |s: &mut State| s.set_workspace_theme(theme)),
            );
    }
    choices
}

pub(super) fn message_text_controls(s: &State) -> El {
    let mut choices = row()
        .gap(4.0)
        .flex_wrap()
        .role("group")
        .label("Message text size");
    for (size, key, title) in [
        (MessageTextSize::Small, "message-text-small", "Small"),
        (MessageTextSize::Medium, "message-text-medium", "Medium"),
        (MessageTextSize::Large, "message-text-large", "Large"),
    ] {
        let selected = s.message_text_size == size;
        choices = choices.child(
            button_face(key, title)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .on_press(move |s: &mut State| s.set_message_text_size(size)),
        );
    }
    choices
}

/// The Raft Design outer workspace rail painted with `--layer-frame`.
/// Surfaces step down in color from outside in: frame rail -> sidebar -> paper.
pub(super) fn frame_rail(s: &State) -> El {
    let initial = s
        .workspace_profile
        .name
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .unwrap_or('R')
        .to_uppercase()
        .to_string();
    let unread = s.inbox_unread_count();
    let tile = |key: &'static str, glyph: &str, name: &'static str, active: bool| {
        el().key(key)
            .role("button")
            .label(name)
            .size(30.0, 30.0)
            .radius(8.0)
            .items_center()
            .justify_center()
            .border(
                1.0,
                if active {
                    sticker_ink()
                } else {
                    Color::TRANSPARENT
                },
            )
            .fill(if active {
                frame_active()
            } else {
                Color::TRANSPARENT
            })
            .child(text(glyph.to_owned()).font(type_::LABEL).color(if active {
                frame_active_ink()
            } else {
                frame_ink()
            }))
    };
    let mut rail = col()
        .key("raft-frame-rail")
        .w(42.0)
        .h_full()
        .fill(frame_color())
        .px(6.0)
        .py(10.0)
        .gap(8.0)
        .items_center()
        .child(
            tile(
                "rail-workspace",
                &initial,
                "Switch workspace",
                s.workspace_picker.is_some(),
            )
            .on_press(State::show_workspace_picker),
        )
        .child(tile("rail-inbox", "In", "Inbox", s.showing_inbox).on_press(State::show_inbox))
        .child(
            tile("rail-tasks", "Tk", "Tasks", s.workspace_tasks.is_some())
                .on_press(State::show_workspace_tasks),
        )
        .child(
            tile(
                "rail-artifacts",
                "Ar",
                "Artifacts",
                s.artifacts_page.is_some(),
            )
            .on_press(State::show_artifacts),
        )
        .child(
            tile("rail-members", "Mb", "Members", s.members_page.is_some())
                .on_press(State::show_members),
        )
        .child(
            tile(
                "rail-computers",
                "Cp",
                "Computers",
                s.computer_page.is_some(),
            )
            .on_press(State::show_computers),
        );
    if unread > 0 {
        let badge = if unread > 99 {
            "99+".to_owned()
        } else {
            unread.to_string()
        };
        rail = rail.child(
            el().key("rail-unread-badge")
                .px(5.0)
                .py(2.0)
                .radius(10.0)
                .fill(you_color())
                .border(1.0, sticker_ink())
                .child(text(badge).font(type_::LABEL).color(sticker_ink())),
        );
    }
    rail
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;
    use crate::{Workspace, view};

    #[test]
    fn system_theme_tracks_the_environment_and_explicit_choices_override_it() {
        let light = base_light();
        let dark = base_dark();
        assert_eq!(
            with_appearance(AppearanceMode::System, false, paper),
            light.paper
        );
        assert_eq!(
            with_appearance(AppearanceMode::System, true, paper),
            dark.paper
        );
        assert_eq!(with_appearance(AppearanceMode::Light, true, ink), light.ink);
        with_appearance(AppearanceMode::Dark, false, || {
            assert_eq!(ink(), dark.ink);
            with_appearance(AppearanceMode::Light, false, || {
                assert_eq!(ink(), light.ink)
            });
            assert_eq!(ink(), dark.ink);
        });
        assert_eq!(ink(), light.ink);
    }

    #[test]
    fn boring_gray_quiets_frame_and_sidebar_while_keeping_yellow_signals() {
        let yellow = palette_for(WorkspaceTheme::RaftYellow, false);
        let boring = palette_for(WorkspaceTheme::BoringGray, false);
        assert_ne!(yellow.frame, boring.frame);
        assert_ne!(yellow.sidebar, boring.sidebar);
        assert_eq!(yellow.selected, boring.selected);
        assert_eq!(yellow.you, boring.you);
        assert_eq!(yellow.attention, boring.attention);
        assert_eq!(yellow.danger, boring.danger);
        for theme in WorkspaceTheme::ALL {
            let l = palette_for(theme, false);
            let d = palette_for(theme, true);
            assert_eq!(l.you, yellow.you, "you token changed in {theme:?}");
            assert_eq!(l.selected, yellow.selected, "selected changed in {theme:?}");
            assert_eq!(d.you, yellow.you, "dark you token changed in {theme:?}");
        }
    }

    #[test]
    fn rune_workspace_theme_switches_persists_and_refreshes_externally() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace-theme.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let other = Workspace::open(&path).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 900.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        assert_eq!(rt.state.workspace_theme, WorkspaceTheme::RaftYellow);
        rt.update(State::open_profile);
        rt.update(|_, tx| tx.scroll_into_view("workspace-theme-space"));
        for _ in 0..24 {
            rt.frame(1.0 / 60.0);
        }
        let (x, y) = rt.find("workspace-theme-space").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace_theme, WorkspaceTheme::Space);
        assert_eq!(
            Workspace::open(&path).unwrap().workspace_theme().unwrap(),
            WorkspaceTheme::Space
        );
        other
            .set_workspace_theme(WorkspaceTheme::BoringGray)
            .unwrap();
        rt.update(|s, _| assert!(s.refresh_from_external_commit().unwrap()));
        assert_eq!(rt.state.workspace_theme, WorkspaceTheme::BoringGray);
    }

    #[test]
    fn rune_message_size_changes_the_preview_and_conversation_and_persists() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("text-size.sqlite3");
        let db = Workspace::open(&path).unwrap();
        db.set_appearance_mode(AppearanceMode::Dark).unwrap();
        let channel = db.channels().unwrap()[0].id;
        let message = db
            .post_message(channel, None, "First line\nSecond line")
            .unwrap();
        let message_key = format!("message-body-true-{message}");
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1100.0, 780.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let height = |rt: &Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key))
                .unwrap()
                .target[3]
        };
        let press = |rt: &mut Runtime<State>, key: &str| {
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        rt.frame(1.0 / 60.0);
        let medium_body = height(&rt, &message_key);
        rt.update(State::open_profile);
        rt.frame(1.0 / 60.0);
        let medium_preview = height(&rt, "message-text-preview");
        press(&mut rt, "message-text-small");
        assert_eq!(rt.state.message_text_size, MessageTextSize::Small);
        assert!(height(&rt, "message-text-preview") < medium_preview);
        press(&mut rt, "message-text-large");
        assert_eq!(rt.state.message_text_size, MessageTextSize::Large);
        let large_preview = height(&rt, "message-text-preview");
        assert!(
            large_preview > medium_preview,
            "preview heights {large_preview} and {medium_preview}"
        );
        press(&mut rt, "cancel-profile");
        assert!(height(&rt, &message_key) > medium_body);
        assert_eq!(rt.state.message_composer_font().size, 16.0);
        let reopened = Workspace::open(&path).unwrap();
        assert_eq!(
            reopened.message_text_size().unwrap(),
            MessageTextSize::Large
        );
        assert_eq!(reopened.appearance_mode().unwrap(), AppearanceMode::Dark);
        reopened.set_appearance_mode(AppearanceMode::Light).unwrap();
        assert_eq!(
            reopened.message_text_size().unwrap(),
            MessageTextSize::Large
        );
        reopened
            .set_message_text_size(MessageTextSize::Small)
            .unwrap();
        rt.update(|s, _| assert!(s.refresh_from_external_commit().unwrap()));
        rt.frame(1.0 / 60.0);
        assert!(height(&rt, &message_key) < medium_body);
    }

    #[test]
    fn rune_profile_appearance_persists_and_refreshes_from_another_window() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("theme.sqlite3");
        let db = Workspace::open(&path).unwrap();
        let other = Workspace::open(&path).unwrap();
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1000.0, 650.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        assert_eq!(rt.state.appearance_mode, AppearanceMode::System);
        rt.update(State::open_profile);
        rt.frame(1.0 / 60.0);
        let (x, y) = rt.find("appearance-dark").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.appearance_mode, AppearanceMode::Dark);
        assert_eq!(
            State::load(Workspace::open(&path).unwrap())
                .unwrap()
                .appearance_mode,
            AppearanceMode::Dark
        );
        other.set_appearance_mode(AppearanceMode::Light).unwrap();
        rt.update(|s, tx| {
            assert!(s.refresh_from_external_commit().unwrap());
            s.sync_window_appearance(tx);
        });
        assert_eq!(rt.state.appearance_mode, AppearanceMode::Light);
        assert_eq!(rt.state.window_appearance, Some(AppearanceMode::Light));
    }
}
