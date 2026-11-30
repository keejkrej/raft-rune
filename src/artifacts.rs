pub mod checkout;
mod comment_images;

pub use comment_images::{
    ArtifactCommentImage, CommentImageUpload, MAX_COMMENT_IMAGE_BYTES, MAX_COMMENT_IMAGES,
    MAX_REVIEW_IMAGE_BYTES, MAX_REVIEW_IMAGES,
};

use serde::{Deserialize, Serialize};

use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    path::Path,
};

pub const MAX_FILES: usize = 500;
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const STATE_FILE: &str = ".raft-artifact.json";

#[derive(Deserialize, PartialEq, Eq, Serialize)]
pub struct ArtifactCheckout {
    pub workspace: String,
    pub artifact: i64,
    pub version: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtifactReference {
    pub id: i64,
    pub revision: Option<i64>,
}

impl ArtifactReference {
    pub fn parse(reference: &str) -> Option<Self> {
        let target = reference.strip_prefix("artifact:")?;
        let (id, revision) = match target.split_once(":v") {
            Some((id, revision)) => (id, Some(reference_number(revision)?)),
            None => (target, None),
        };
        Some(Self {
            id: reference_number(id)?,
            revision,
        })
    }
}

impl std::fmt::Display for ArtifactReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "artifact:{}", self.id)?;
        if let Some(revision) = self.revision {
            write!(f, ":v{revision}")?;
        }
        Ok(())
    }
}

fn reference_number(value: &str) -> Option<i64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|id| *id > 0)
}

pub struct Artifact {
    pub id: i64,
    pub channel: i64,
    pub title: String,
    pub description: String,
    pub latest: i64,
    pub settlement: Option<ArtifactSettlement>,
    pub workspace_wide: bool,
}

pub struct ArtifactSettlement {
    pub revision: i64,
    pub author: String,
}

impl Artifact {
    pub fn is_settled(&self) -> bool {
        self.settlement
            .as_ref()
            .is_some_and(|settlement| settlement.revision == self.latest)
    }

    pub fn status(&self) -> &'static str {
        if self.is_settled() {
            "Settled"
        } else if self.settlement.is_some() {
            "Working again"
        } else {
            "Working"
        }
    }
}

pub struct ArtifactVersion {
    pub number: i64,
    pub entry: String,
    pub note: String,
    pub label: String,
    pub created_at: i64,
    pub author: String,
}

pub struct ArtifactFile {
    pub path: String,
    pub size: i64,
}

pub struct ArtifactFileData {
    pub path: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
pub enum ArtifactTarget {
    Create(i64),
    Revise { id: i64, base: i64 },
}

pub struct ArtifactPublication<'a> {
    pub target: ArtifactTarget,
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
    pub entry: Option<&'a str>,
    pub note: &'a str,
    pub label: &'a str,
    pub files: &'a [ArtifactFileData],
    pub delete: &'a [String],
}

pub struct PublishedArtifact {
    pub id: i64,
    pub version: i64,
    pub merged: bool,
}

pub enum ArtifactPublishOutcome {
    Published(PublishedArtifact),
    FeedbackHeld(ArtifactFeedbackHold),
}

pub struct ArtifactFeedbackHold {
    pub artifact: i64,
    pub comments: Vec<UnreadArtifactComment>,
    pub more: bool,
}

pub enum ArtifactDiscussionOutcome<T> {
    Written(T),
    Held(ArtifactDiscussionHold),
}

pub struct ArtifactDiscussionHold {
    pub feedback: ArtifactFeedbackHold,
    pub versions: Vec<ArtifactVersion>,
    pub more_versions: bool,
}

pub struct UnreadArtifactComment {
    pub id: i64,
    pub revision: i64,
    pub author: String,
    pub path: Option<String>,
    pub body: String,
    pub lines: Option<ArtifactAnchor>,
    pub images: Vec<ArtifactCommentImage>,
}

impl ArtifactFeedbackHold {
    pub fn summary(&self) -> &'static str {
        "UNSEEN_CHANGES. Review unread artifact feedback before publishing."
    }
}

pub const MAX_COMMENT_CHARS: usize = 8000;
pub const MAX_REVIEW_COMMENTS: usize = 50;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ArtifactRange {
    pub start: u32,
    pub end: u32,
    #[serde(default, skip_serializing_if = "ArtifactRangeKind::is_lines")]
    pub kind: ArtifactRangeKind,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactRangeKind {
    #[default]
    Lines,
    Rows,
    PdfText {
        page: u32,
    },
}

impl ArtifactRangeKind {
    fn is_lines(&self) -> bool {
        *self == Self::Lines
    }

    pub fn name(self, plural: bool) -> &'static str {
        match (self, plural) {
            (Self::Lines, false) => "line",
            (Self::Lines, true) => "lines",
            (Self::Rows, false) => "row",
            (Self::Rows, true) => "rows",
            (Self::PdfText { .. }, _) => "pdf-text",
        }
    }

    pub(crate) fn pdf_page(self) -> u32 {
        match self {
            Self::PdfText { page } => page,
            _ => 0,
        }
    }

    pub(crate) fn from_storage(csv_rows: bool, pdf_page: u32) -> Self {
        if pdf_page != 0 {
            Self::PdfText { page: pdf_page }
        } else if csv_rows {
            Self::Rows
        } else {
            Self::Lines
        }
    }
}

impl ArtifactRange {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        let value = value.trim();
        let (start, end) = value.split_once('-').unwrap_or((value, value));
        let error = "Enter a positive line number or range, such as 5 or 5-8.";
        let range = Self {
            start: start.trim().parse().map_err(|_| error)?,
            end: end.trim().parse().map_err(|_| error)?,
            kind: ArtifactRangeKind::Lines,
        };
        if range.start == 0 || range.end < range.start {
            return Err(error);
        }
        Ok(range)
    }

    pub fn parse_rows(value: &str) -> Result<Self, &'static str> {
        let mut range = Self::parse(value)
            .map_err(|_| "Enter a positive row number or range, such as 3 or 3-5.")?;
        range.kind = ArtifactRangeKind::Rows;
        Ok(range)
    }

    pub fn parse_pdf_text(value: &str) -> Result<Self, &'static str> {
        let error = "Enter a PDF page and character range, such as 2:5-12.";
        let (page, range) = value.split_once(':').ok_or(error)?;
        let page = page.trim().parse().map_err(|_| error)?;
        if page == 0 {
            return Err(error);
        }
        let mut range = Self::parse(range).map_err(|_| error)?;
        range.kind = ArtifactRangeKind::PdfText { page };
        Ok(range)
    }

    pub fn location(self) -> String {
        match self.kind {
            ArtifactRangeKind::PdfText { page } => format!("PDF page {page}"),
            kind => format!("{} {self}", kind.name(self.start != self.end)),
        }
    }
}

impl std::fmt::Display for ArtifactRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let ArtifactRangeKind::PdfText { page } = self.kind {
            write!(f, "{page}:")?;
        }
        write!(f, "{}", self.start)?;
        if self.end != self.start {
            write!(f, "-{}", self.end)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct ArtifactAnchor {
    pub range: ArtifactRange,
    pub quote: String,
}

pub fn artifact_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.chars()
        .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        .then_some(text)
}

pub fn is_csv_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("csv"))
}

pub fn artifact_csv(bytes: &[u8]) -> csv::Reader<&[u8]> {
    csv::ReaderBuilder::new().flexible(true).from_reader(bytes)
}

#[derive(Serialize)]
pub struct ArtifactFeedback<'a> {
    pub body: &'a str,
    pub path: Option<&'a str>,
    pub reply_to: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<ArtifactRange>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub images: &'a [CommentImageUpload],
}

#[derive(Serialize)]
pub struct ArtifactReview<'a> {
    pub revision: Option<i64>,
    pub summary: Option<&'a str>,
    pub comments: &'a [ArtifactFeedback<'a>],
    pub request_key: Option<&'a str>,
}

pub struct ArtifactReviewDraft {
    pub id: i64,
    pub generation: i64,
    pub summary: String,
    pub comments: Vec<ArtifactReviewDraftComment>,
}

impl ArtifactReviewDraft {
    pub fn token(&self) -> (i64, i64) {
        (self.id, self.generation)
    }
}

pub struct ArtifactReviewDraftComment {
    pub id: i64,
    pub body: String,
    pub path: Option<String>,
    pub reply_to: Option<i64>,
    pub lines: Option<ArtifactRange>,
    pub images: Vec<CommentImageUpload>,
}

impl ArtifactReviewDraftComment {
    pub fn feedback(&self) -> ArtifactFeedback<'_> {
        ArtifactFeedback {
            body: &self.body,
            path: self.path.as_deref(),
            reply_to: self.reply_to,
            lines: self.lines,
            images: &self.images,
        }
    }
}

pub struct ArtifactComment {
    pub id: i64,
    pub thread: i64,
    pub reply_to: Option<i64>,
    pub review: Option<i64>,
    pub revision: i64,
    pub author: String,
    pub author_id: i64,
    pub edited: bool,
    pub deleted: bool,
    pub unread: bool,
    pub body: String,
    pub path: Option<String>,
    pub lines: Option<ArtifactAnchor>,
    pub resolved_by: Option<String>,
    pub images: Vec<ArtifactCommentImage>,
}

pub struct ArtifactReviewSummary {
    pub id: i64,
    pub revision: i64,
    pub author: String,
    pub body: String,
}

#[derive(Default)]
pub struct ArtifactDiscussion {
    pub comments: Vec<ArtifactComment>,
    pub reviews: Vec<ArtifactReviewSummary>,
}

pub struct ArtifactNotice {
    pub id: i64,
    pub artifact: i64,
    pub revision: i64,
    pub title: String,
    pub author: String,
    pub kind: String,
    pub reason: String,
    pub comment: Option<i64>,
    pub review: Option<i64>,
}

pub const ARTIFACT_BACKLINK_PAGE: usize = 50;

pub struct ArtifactBacklinks {
    pub documents: Vec<Artifact>,
    pub messages: Vec<ArtifactBacklinkMessage>,
    pub more_documents: bool,
    pub more_messages: bool,
}

pub struct ArtifactBacklinkMessage {
    pub id: i64,
    pub channel: i64,
    pub parent: Option<i64>,
    pub author: String,
    pub excerpt: String,
}

pub fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && !path.eq_ignore_ascii_case(STATE_FILE)
        && path.split('/').all(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            !part.is_empty()
                && !part.ends_with([' ', '.'])
                && !part.contains(|c: char| c.is_control() || "\\:*?\"<>|".contains(c))
                && !part.eq_ignore_ascii_case(".git")
                && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| {
                        matches!(
                            n,
                            "0" | "1"
                                | "2"
                                | "3"
                                | "4"
                                | "5"
                                | "6"
                                | "7"
                                | "8"
                                | "9"
                                | "¹"
                                | "²"
                                | "³"
                        )
                    })
        })
}

pub fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub fn read_artifact_dir(
    root: &Path,
    include_hidden: bool,
    known: &[ArtifactFile],
) -> io::Result<Vec<ArtifactFileData>> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(io::Error::other("Select a regular artifact directory."));
    }
    let mut pending = vec![(root.to_owned(), String::new())];
    let mut result = Vec::new();
    let mut total = 0;
    while let Some((folder, prefix)) = pending.pop() {
        for item in fs::read_dir(folder)? {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| io::Error::other("Artifact paths must be UTF-8."))?;
            let path = format!("{prefix}{name}");
            if path.eq_ignore_ascii_case(STATE_FILE)
                || name.eq_ignore_ascii_case(".git")
                || name == "node_modules"
            {
                continue;
            }
            if !include_hidden && name.starts_with('.') {
                let prefix = format!("{path}/");
                if !known
                    .iter()
                    .any(|file| file.path == path || file.path.starts_with(&prefix))
                {
                    continue;
                }
            }
            let metadata = fs::symlink_metadata(item.path())?;
            if is_link(&metadata) {
                continue;
            }
            if !valid_path(&path) {
                return Err(io::Error::other(format!(
                    "Unsupported artifact path {path:?}."
                )));
            }
            if metadata.is_dir() {
                pending.push((item.path(), format!("{path}/")));
            } else if metadata.is_file() {
                if result.len() >= MAX_FILES {
                    return Err(io::Error::other(
                        "An artifact version can contain up to 500 files.",
                    ));
                }
                let remaining = MAX_FILE_BYTES.min(MAX_UPLOAD_BYTES - total);
                let mut bytes = Vec::new();
                fs::File::open(item.path())?
                    .take(remaining as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > remaining {
                    return Err(io::Error::other(
                        "An artifact publish can contain up to 64 MiB across files, and 16 MiB per file.",
                    ));
                }
                total += bytes.len();
                result.push(ArtifactFileData { path, bytes });
            }
        }
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}
/// Serializes checkout changes while its directory is backed up or replaced.
pub fn lock_checkout(directory: &Path) -> io::Result<fs::File> {
    let identity = match directory.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = directory
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let name = directory
                .file_name()
                .ok_or_else(|| io::Error::other("Choose a named checkout directory."))?;
            parent.canonicalize()?.join(name)
        }
        Err(error) => return Err(error),
    };
    let identity = identity.to_string_lossy();
    let hash = if cfg!(windows) {
        blake3::hash(identity.to_lowercase().as_bytes())
    } else {
        blake3::hash(identity.as_bytes())
    };
    let directory = std::env::temp_dir().join("raft-artifact-checkouts");
    fs::create_dir_all(&directory)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(directory.join(format!("{hash}.lock")))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Another Raft operation is using this artifact checkout.",
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

pub fn read_checkout(directory: &Path) -> Result<Option<ArtifactCheckout>, Box<dyn Error>> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err("Choose a regular artifact directory.".into());
    }
    let path = directory.join(STATE_FILE);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(metadata) if metadata.is_file() && !is_link(&metadata) => {
            let mut bytes = Vec::new();
            fs::File::open(path)?.take(4097).read_to_end(&mut bytes)?;
            if bytes.len() > 4096 {
                return Err("The artifact checkout file is too large.".into());
            }
            Ok(Some(serde_json::from_slice(&bytes)?))
        }
        Ok(_) => Err("The artifact checkout must be a regular file.".into()),
        Err(error) => Err(error.into()),
    }
}

pub fn write_checkout(directory: &Path, checkout: &ArtifactCheckout) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut file, checkout)?;
    file.write_all(b"\n")?;
    file.persist(directory.join(STATE_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}
