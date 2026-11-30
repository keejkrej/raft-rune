use rusqlite::{OptionalExtension, Result};

use super::Workspace;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS desktop_appearance (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        mode TEXT NOT NULL CHECK (mode IN ('system', 'light', 'dark'))
    );";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessageTextSize {
    Small,
    #[default]
    Medium,
    Large,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceTheme {
    #[default]
    RaftYellow,
    BoringGray,
    Bots,
    Critters,
    Space,
    Desk,
    Food,
    Quest,
    Weather,
    Plants,
    Spooky,
}

impl WorkspaceTheme {
    pub const ALL: [Self; 11] = [
        Self::RaftYellow,
        Self::BoringGray,
        Self::Bots,
        Self::Critters,
        Self::Space,
        Self::Desk,
        Self::Food,
        Self::Quest,
        Self::Weather,
        Self::Plants,
        Self::Spooky,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RaftYellow => "yellow",
            Self::BoringGray => "boring",
            Self::Bots => "bots",
            Self::Critters => "critters",
            Self::Space => "space",
            Self::Desk => "desk",
            Self::Food => "food",
            Self::Quest => "quest",
            Self::Weather => "weather",
            Self::Plants => "plants",
            Self::Spooky => "spooky",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::RaftYellow => "Raft Yellow",
            Self::BoringGray => "Boring Gray",
            Self::Bots => "Bots",
            Self::Critters => "Critters",
            Self::Space => "Space",
            Self::Desk => "Desk",
            Self::Food => "Food",
            Self::Quest => "Quest",
            Self::Weather => "Weather",
            Self::Plants => "Plants",
            Self::Spooky => "Spooky",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "yellow" | "raft-yellow" | "raft_yellow" | "default" => Some(Self::RaftYellow),
            "boring" | "boring-gray" | "boring_gray" | "gray" => Some(Self::BoringGray),
            "bots" => Some(Self::Bots),
            "critters" => Some(Self::Critters),
            "space" => Some(Self::Space),
            "desk" => Some(Self::Desk),
            "food" => Some(Self::Food),
            "quest" => Some(Self::Quest),
            "weather" => Some(Self::Weather),
            "plants" => Some(Self::Plants),
            "spooky" => Some(Self::Spooky),
            _ => None,
        }
    }
}

impl Workspace {
    pub fn appearance_mode(&self) -> Result<AppearanceMode> {
        self.0
            .query_row(
                "SELECT mode FROM desktop_appearance WHERE singleton = 1",
                [],
                |row| {
                    Ok(match row.get_ref(0)?.as_str()? {
                        "light" => AppearanceMode::Light,
                        "dark" => AppearanceMode::Dark,
                        _ => AppearanceMode::System,
                    })
                },
            )
            .optional()
            .map(Option::unwrap_or_default)
    }

    pub fn set_appearance_mode(&self, mode: AppearanceMode) -> Result<()> {
        let mode = match mode {
            AppearanceMode::System => "system",
            AppearanceMode::Light => "light",
            AppearanceMode::Dark => "dark",
        };
        self.0.execute(
            "INSERT INTO desktop_appearance(singleton, mode) VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET mode = excluded.mode",
            [mode],
        )?;
        Ok(())
    }

    pub fn message_text_size(&self) -> Result<MessageTextSize> {
        self.0
            .query_row(
                "SELECT message_text_size FROM desktop_appearance WHERE singleton = 1",
                [],
                |row| {
                    Ok(match row.get_ref(0)?.as_str()? {
                        "small" => MessageTextSize::Small,
                        "large" => MessageTextSize::Large,
                        _ => MessageTextSize::Medium,
                    })
                },
            )
            .optional()
            .map(Option::unwrap_or_default)
    }

    pub fn set_message_text_size(&self, size: MessageTextSize) -> Result<()> {
        let size = match size {
            MessageTextSize::Small => "small",
            MessageTextSize::Medium => "medium",
            MessageTextSize::Large => "large",
        };
        self.0.execute(
            "INSERT INTO desktop_appearance(singleton, mode, message_text_size) VALUES (1, 'system', ?1)
             ON CONFLICT(singleton) DO UPDATE SET message_text_size = excluded.message_text_size",
            [size],
        )?;
        Ok(())
    }

    pub fn workspace_theme(&self) -> Result<WorkspaceTheme> {
        self.0
            .query_row(
                "SELECT theme FROM desktop_appearance WHERE singleton = 1",
                [],
                |row| Ok(WorkspaceTheme::parse(row.get_ref(0)?.as_str()?).unwrap_or_default()),
            )
            .optional()
            .map(Option::unwrap_or_default)
    }

    pub fn set_workspace_theme(&self, theme: WorkspaceTheme) -> Result<()> {
        self.0.execute(
            "INSERT INTO desktop_appearance(singleton, mode, theme) VALUES (1, 'system', ?1)
             ON CONFLICT(singleton) DO UPDATE SET theme = excluded.theme",
            [theme.as_str()],
        )?;
        Ok(())
    }
}
