use std::{io, io::Cursor, path::Path};

use rusqlite::{Connection, params};

use super::{LOCAL_MEMBER_ID, Workspace};
use crate::artifacts::{CommentImageUpload, MAX_COMMENT_IMAGE_BYTES};

pub(super) const PROFILE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS workspace_profile (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        name TEXT CHECK(name IS NULL OR length(trim(name)) BETWEEN 1 AND 64),
        avatar BLOB CHECK(avatar IS NULL OR length(avatar) <= 512000)
    );
    INSERT OR IGNORE INTO workspace_profile(id) VALUES (1);";

#[derive(Clone)]
pub struct WorkspaceProfile {
    pub name: String,
    pub avatar: Option<Vec<u8>>,
}

pub struct WorkspaceAvatar(Vec<u8>);

impl WorkspaceAvatar {
    pub fn read(path: &Path) -> io::Result<Self> {
        let upload = CommentImageUpload::read(path, MAX_COMMENT_IMAGE_BYTES)?;
        let image = image::load_from_memory(upload.bytes()).map_err(io::Error::other)?;
        let mut png = Cursor::new(Vec::new());
        image
            .thumbnail(256, 256)
            .into_rgba8()
            .write_to(&mut png, image::ImageFormat::Png)
            .map_err(io::Error::other)?;
        Ok(Self(png.into_inner()))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

pub enum WorkspaceAvatarChange<'a> {
    Keep,
    Replace(&'a WorkspaceAvatar),
    Remove,
}

impl Workspace {
    pub fn workspace_profile(&self) -> rusqlite::Result<WorkspaceProfile> {
        self.0.query_row(
            "SELECT name, avatar FROM workspace_profile WHERE id = 1",
            [],
            |row| {
                Ok(WorkspaceProfile {
                    name: row.get::<_, Option<String>>(0)?.unwrap_or_else(|| {
                        WorkspaceProfile::fallback_name(self.file_path()).to_owned()
                    }),
                    avatar: row.get(1)?,
                })
            },
        )
    }

    pub fn update_workspace_profile(
        &self,
        actor: i64,
        name: Option<&str>,
        avatar: WorkspaceAvatarChange<'_>,
    ) -> rusqlite::Result<()> {
        let invalid = |message: &str| rusqlite::Error::InvalidParameterName(message.to_owned());
        if actor != LOCAL_MEMBER_ID {
            return Err(invalid(
                "Only the local workspace owner can update its profile.",
            ));
        }
        let name = name.map(str::trim);
        if name.is_some_and(|name| {
            name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control)
        }) {
            return Err(invalid(
                "Enter a workspace name between 1 and 64 characters.",
            ));
        }
        let (change_avatar, bytes) = match avatar {
            WorkspaceAvatarChange::Keep => (false, None),
            WorkspaceAvatarChange::Replace(image) => (true, Some(image.bytes())),
            WorkspaceAvatarChange::Remove => (true, None),
        };
        self.0.execute(
            "UPDATE workspace_profile SET name = coalesce(?1, name),
                    avatar = CASE WHEN ?2 THEN ?3 ELSE avatar END WHERE id = 1",
            params![name, change_avatar, bytes],
        )?;
        Ok(())
    }
}

impl WorkspaceProfile {
    pub fn fallback_name(path: Option<&Path>) -> &str {
        path.and_then(Path::file_stem)
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.eq_ignore_ascii_case("workspace") && !stem.is_empty())
            .unwrap_or("Workspace")
    }

    pub fn name_at(path: &Path) -> String {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|db| {
                db.query_row(
                    "SELECT name FROM workspace_profile WHERE id = 1",
                    [],
                    |row| row.get::<_, Option<String>>(0),
                )
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| Self::fallback_name(Some(path)).to_owned())
    }
}
