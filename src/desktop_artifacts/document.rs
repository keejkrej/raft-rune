use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, Options, Parser, Tag};
use raft_rune::{
    artifacts::{ArtifactFile, valid_path},
    references,
    workspace::Workspace,
};
use rune::{El, Image, ImageCache, ImageLimits, Tx};
use rune_kit::{Markdown, MarkdownStyle};

use super::{State, ink, is_preview_image, label, muted, type_};

const MAX_IMAGES: usize = 32;
const MAX_IMAGE_BYTES: usize = 48 * 1024 * 1024;
const MAX_HTML_NODES: usize = 8_000;
const MAX_HTML_DEPTH: usize = 96;

pub(super) struct Page {
    pub source: String,
    pub showing_source: bool,
    rendered: Rendered,
    images: Rc<HashMap<String, Image>>,
}

enum Rendered {
    Markdown,
    Html(Option<String>),
}

impl Page {
    pub(super) fn load(
        db: &Workspace,
        cache: &ImageCache,
        member: i64,
        location: (i64, i64),
        files: &[ArtifactFile],
        path: &str,
        source: String,
    ) -> Self {
        let rendered = if is_html(path) {
            Rendered::Html(html_markdown(&source))
        } else {
            Rendered::Markdown
        };
        let mut assets = HashMap::new();
        let mut seen = HashSet::new();
        let mut remaining = MAX_IMAGE_BYTES;
        for event in Parser::new_ext(
            rendered.text(&source).unwrap_or_default(),
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
        ) {
            let Event::Start(Tag::Image { dest_url, .. }) = event else {
                continue;
            };
            let Some(image_path) = bundled_path(path, &dest_url) else {
                continue;
            };
            let Some(file) = files.iter().find(|file| file.path == image_path) else {
                continue;
            };
            if !seen.insert(&file.path) {
                continue;
            }
            if seen.len() > MAX_IMAGES {
                break;
            }
            if usize::try_from(file.size).map_or(true, |size| size > remaining) {
                continue;
            }
            if let Ok(bytes) = db.artifact_file(member, location.0, location.1, &image_path)
                && bytes.len() <= remaining
            {
                remaining -= bytes.len();
                if let Some(image) = preview_picture(cache, &image_path, bytes) {
                    assets.insert(image_path, image);
                }
            }
        }
        Self {
            source,
            showing_source: false,
            rendered,
            images: Rc::new(assets),
        }
    }

    pub(super) fn render(&self, id: i64, revision: i64, path: &str) -> El {
        let (key, html) = match self.rendered {
            Rendered::Markdown => ("artifact-markdown-page", false),
            Rendered::Html(_) => ("artifact-html-page", true),
        };
        let Some(body) = self.rendered.text(&self.source) else {
            return label(
                "HTML preview unavailable. Open the source or save the file.",
                muted(),
            )
            .key(key);
        };
        if html && body.trim().is_empty() {
            return label("This HTML file has no readable page content.", muted()).key(key);
        }
        let base = path.to_owned();
        let link_base = base.clone();
        let images = self.images.clone();
        let style = MarkdownStyle::neutral(crate::desktop_theme::is_dark())
            .text(ink())
            .body_font(type_::BODY);
        Markdown::new(references::linkify(body, 0, &[], &[]))
            .images(move |src| images.get(&bundled_path(&base, src)?).cloned())
            .selectable(true)
            .on_link_tx(move |s: &mut State, url, tx: &mut Tx| {
                s.open_artifact_document_link(id, revision, &link_base, url, tx)
            })
            .render(&style)
            .min_w(0.0)
            .key(key)
    }

    pub(super) fn source_key(&self) -> &'static str {
        match self.rendered {
            Rendered::Markdown => "artifact-markdown-source",
            Rendered::Html(_) => "artifact-html-source",
        }
    }

    pub(super) fn source_toggle(&self) -> &'static str {
        match (&self.rendered, self.showing_source) {
            (_, true) => "Rendered page",
            (Rendered::Markdown, false) => "Markdown source",
            (Rendered::Html(_), false) => "HTML source",
        }
    }
}

impl Rendered {
    fn text<'a>(&'a self, source: &'a str) -> Option<&'a str> {
        match self {
            Self::Markdown => Some(source),
            Self::Html(markdown) => markdown.as_deref(),
        }
    }
}

fn html_markdown(source: &str) -> Option<String> {
    let converter = htmd::HtmlToMarkdown::builder()
        // Keep the authors' static fallback when a page provides one.
        .scripting_enabled(false)
        .skip_tags(vec![
            "head", "script", "style", "template", "iframe", "object", "embed", "canvas", "svg",
            "button", "input", "select", "textarea",
        ])
        .build();
    let tree = converter.html_to_tree(source).ok()?;
    fn previewable(node: &htmd::node::Node<'_>, depth: usize, remaining: &mut usize) -> bool {
        if depth >= MAX_HTML_DEPTH || *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        node.children()
            .iter()
            .all(|child| previewable(&child, depth + 1, remaining))
    }
    let mut remaining = MAX_HTML_NODES;
    if !previewable(&tree.root(), 0, &mut remaining) {
        return None;
    }
    converter.convert(&tree).ok()
}

pub(super) fn is_html(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
    })
}

pub(super) fn is_markdown(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
    })
}

pub(super) fn is_svg(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("svg"))
}

pub(super) fn preview_picture(cache: &ImageCache, path: &str, bytes: Vec<u8>) -> Option<Image> {
    if is_preview_image(&bytes) {
        let limits = ImageLimits::new()
            .with_max_pixels(20_000_000)
            .with_max_alloc(80_000_000);
        return Some(cache.load_scaled_with_limits(bytes, 640.0, 2.0, limits));
    }
    if is_svg(path) {
        return Some(cache.svg(bytes, 640.0, 2.0));
    }
    None
}

pub(super) fn bundled_path(base: &str, reference: &str) -> Option<String> {
    bundled_location(base, reference).filter(|path| !path.is_empty())
}

pub(super) fn bundled_link(base: &str, reference: &str, files: &[ArtifactFile]) -> Option<String> {
    let mut location = bundled_location(base, reference)?;
    if files.iter().any(|file| file.path == location) {
        return Some(location);
    }
    if !location.is_empty() {
        location.push('/');
    }
    ["index.html", "index.htm"]
        .into_iter()
        .map(|entry| format!("{location}{entry}"))
        .find(|path| files.iter().any(|file| file.path == *path))
}

fn bundled_location(base: &str, reference: &str) -> Option<String> {
    let path = reference.split(['?', '#']).next()?;
    let decoded = percent_decode_str(path).decode_utf8().ok()?;
    if decoded.is_empty() || decoded.starts_with("//") || decoded.contains(['\\', ':']) {
        return None;
    }
    let (mut parts, path) = if let Some(rest) = decoded.strip_prefix('/') {
        (Vec::new(), rest)
    } else {
        (
            base.rsplit_once('/')
                .map_or_else(Vec::new, |(directory, _)| directory.split('/').collect()),
            decoded.as_ref(),
        )
    };
    for part in path.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    let resolved = parts.join("/");
    (resolved.is_empty() || valid_path(&resolved)).then_some(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deeply_nested_html_remains_available_as_source() {
        let html = "<div>".repeat(MAX_HTML_DEPTH + 1) + "Leaf";
        assert!(html_markdown(&html).is_none());
    }

    #[test]
    fn bundled_paths_resolve_inside_the_artifact_only() {
        let from = "docs/guide.md";
        assert_eq!(
            bundled_path(from, "../assets/chart%20one.png").as_deref(),
            Some("assets/chart one.png")
        );
        assert_eq!(
            bundled_path(from, "./topics/setup.md#install").as_deref(),
            Some("docs/topics/setup.md")
        );
        assert_eq!(
            bundled_path(from, "/help.md?source=guide").as_deref(),
            Some("help.md")
        );
        for outside in [
            "../../secret.png",
            "%2e%2e/%2e%2e/secret",
            "%2F%2Fhost/pic.png",
            "https://example.com/pic.png",
            "data:image/png;base64,AA",
            "file:///C:/file.png",
            "C%3a%5cfile.png",
            "../.git/config",
            "#same-page",
        ] {
            assert!(bundled_path(from, outside).is_none(), "{outside}");
        }
    }
}
