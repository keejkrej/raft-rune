use std::panic::{AssertUnwindSafe, catch_unwind};

use hayro::{
    hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, RenderContent, SoftMask, font::GlyphRun,
        hayro_cmap::BfString, interpret_page, util::TransformExt,
    },
    hayro_syntax::Pdf,
    kurbo::{BezPath, Point, Rect, Vec2},
};

const MAX_TEXT_BYTES: usize = 32 * 1024;

pub fn page_text(pdf: &Pdf, number: u32) -> Option<String> {
    let page = pdf.pages().get(number.checked_sub(1)? as usize)?;
    let (width, height) = page.render_dimensions();
    let mut text = TextDevice::default();
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
        &cache,
        page.xref(),
        InterpreterSettings {
            render_content: RenderContent::PAGE,
            ..InterpreterSettings::default()
        },
    );
    interpret_page(page, &mut context, &mut text);
    Some(text.text.trim().to_owned())
}

pub(crate) fn excerpt(bytes: Vec<u8>, page: u32, start: u32, end: u32) -> Option<String> {
    let text =
        catch_unwind(AssertUnwindSafe(|| page_text(&Pdf::new(bytes).ok()?, page))).ok()??;
    quote(&text, start, end)
}

pub fn quote(text: &str, start: u32, end: u32) -> Option<String> {
    let range = byte_range(text, start, end)?;
    let selected = text.get(range)?;
    if selected.trim().is_empty() {
        return None;
    }
    let mut chars = selected.chars();
    let mut quote: String = chars.by_ref().take(400).collect();
    if chars.next().is_some() {
        quote.push('…');
    }
    Some(quote)
}

fn byte_range(text: &str, start: u32, end: u32) -> Option<std::ops::Range<usize>> {
    if start == 0 || end < start {
        return None;
    }
    let mut offsets = text
        .char_indices()
        .map(|(offset, _)| offset)
        .chain([text.len()]);
    let from = offsets.nth(start as usize - 1)?;
    let to = offsets.nth((end - start) as usize)?;
    Some(from..to)
}

#[derive(Default)]
struct TextDevice {
    text: String,
    previous: Option<(Point, Vec2, f64)>,
}

impl<'a> Device<'a> for TextDevice {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            if self.text.len() >= MAX_TEXT_BYTES {
                return;
            }
            let Some(value) = glyph.as_unicode() else {
                continue;
            };
            let transform = props.transform * glyph.transform();
            let [a, b, _, _, x, y] = transform.as_coeffs();
            let location = Point::new(x, y);
            let horizontal = Vec2::new(a, b);
            let length = horizontal.hypot();
            if !length.is_finite() || length == 0.0 || !x.is_finite() || !y.is_finite() {
                continue;
            }
            let axis = horizontal / length;
            let em = length * 1_000.0;
            if let Some((previous, axis, em)) = self.previous {
                let shift = location - previous;
                let along = shift.dot(axis);
                let across = shift.cross(axis).abs();
                if across > em * 0.65 || along < -em * 0.75 {
                    if !self.text.ends_with('\n') {
                        self.text.push('\n');
                    }
                } else if along > em * 1.05 && !self.text.ends_with(char::is_whitespace) {
                    self.text.push(' ');
                }
            }
            self.previous = Some((location, axis, em));
            match value {
                BfString::Char(ch) => self.push(ch),
                BfString::String(text) => {
                    for ch in text.chars() {
                        self.push(ch);
                    }
                }
            }
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

impl TextDevice {
    fn push(&mut self, ch: char) {
        if self.text.len() + ch.len_utf8() > MAX_TEXT_BYTES {
            return;
        }
        if ch.is_whitespace() {
            if !self.text.ends_with(char::is_whitespace) {
                self.text.push(' ');
            }
        } else if !ch.is_control() {
            self.text.push(ch);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn extracts_character_ranges_without_splitting_utf8() {
        let text = "A雨éZ";
        assert_eq!(&text[super::byte_range(text, 2, 3).unwrap()], "雨é");
        assert_eq!(&text[super::byte_range(text, 4, 4).unwrap()], "Z");
        assert!(super::byte_range(text, 2, 5).is_none());
    }
}
