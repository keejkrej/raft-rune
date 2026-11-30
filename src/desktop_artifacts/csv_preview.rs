use raft_rune::artifacts::{ArtifactRange, ArtifactRangeKind, artifact_csv};

use super::{Color, El, State, button, col, ink, label, line, muted, row};
use crate::{button_face, selected_color};

const PAGE_ROWS: u32 = 60;
const MAX_COLUMNS: usize = 64;

pub(crate) struct Table {
    bytes: Vec<u8>,
    pub showing_source: bool,
    start: u32,
    headers: csv::StringRecord,
    rows: Vec<csv::StringRecord>,
    has_more: bool,
}

impl Table {
    pub(crate) fn new(bytes: Vec<u8>) -> csv::Result<Self> {
        let mut table = Self {
            bytes,
            showing_source: false,
            start: 1,
            headers: csv::StringRecord::new(),
            rows: Vec::new(),
            has_more: false,
        };
        table.load_page(1)?;
        Ok(table)
    }

    pub(super) fn source(&self) -> Option<String> {
        super::text_preview(&self.bytes, 16 * 1024)
    }

    pub(crate) fn load_page_at(&mut self, row: u32) -> csv::Result<()> {
        let start = row.saturating_sub(1) / PAGE_ROWS * PAGE_ROWS + 1;
        self.load_page(start)
    }

    fn load_page(&mut self, start: u32) -> csv::Result<()> {
        let mut reader = artifact_csv(&self.bytes);
        let headers = reader.headers()?.clone();
        let mut rows = reader
            .records()
            .skip(start as usize - 1)
            .take(PAGE_ROWS as usize + 1)
            .collect::<csv::Result<Vec<_>>>()?;
        let has_more = rows.len() > PAGE_ROWS as usize;
        rows.truncate(PAGE_ROWS as usize);
        self.headers = headers;
        self.rows = rows;
        self.start = start;
        self.has_more = has_more;
        Ok(())
    }

    pub(super) fn view(&self, path: &str, selection: Option<ArtifactRange>, editable: bool) -> El {
        self.table_view(path, selection, editable, State::page_artifact_csv)
    }

    pub(crate) fn attachment_view(&self, attachment: i64) -> El {
        self.table_view("", None, false, move |s, row| {
            s.page_attachment_csv(attachment, row)
        })
    }

    fn table_view(
        &self,
        path: &str,
        selection: Option<ArtifactRange>,
        editable: bool,
        page: impl Fn(&mut State, u32) + Copy + 'static,
    ) -> El {
        let columns = self
            .rows
            .iter()
            .map(csv::StringRecord::len)
            .max()
            .unwrap_or(0)
            .max(self.headers.len());
        let mut header = row()
            .fill(line())
            .child(label("Row", muted()).w(58.0).px(8.0));
        for column in 0..columns.min(MAX_COLUMNS) {
            header = header.child(cell(self.headers.get(column).unwrap_or(""), muted()));
        }
        let mut grid = col().child(header);
        for (offset, record) in self.rows.iter().enumerate() {
            let number = self.start + offset as u32;
            let selected = selection.is_some_and(|range| {
                range.kind == ArtifactRangeKind::Rows && (range.start..=range.end).contains(&number)
            });
            let marker = if editable {
                let path = path.to_owned();
                button_face(format!("comment-on-csv-row-{number}"), &number.to_string())
                    .label(format!("Comment on row {number}"))
                    .on_press_tx(move |s: &mut State, tx| s.comment_on_csv_row(&path, number, tx))
                    .w(58.0)
            } else {
                label(number.to_string(), muted()).w(58.0).px(8.0)
            };
            let mut line = row()
                .items_center()
                .fill(if selected {
                    selected_color()
                } else {
                    Color::TRANSPARENT
                })
                .key(format!("artifact-csv-row-{number}"))
                .child(marker);
            for column in 0..columns.min(MAX_COLUMNS) {
                line = line.child(cell(record.get(column).unwrap_or(""), ink()));
            }
            grid = grid.child(line);
        }
        let mut panel = col()
            .key("artifact-csv-table")
            .gap(6.0)
            .child(grid.scroll_x());
        if columns > MAX_COLUMNS {
            panel = panel.child(label(
                format!("Showing the first {MAX_COLUMNS} columns"),
                muted(),
            ));
        }
        if self.rows.is_empty() {
            return panel.child(label("No data rows.", muted()));
        }
        let end = self.start + self.rows.len() as u32 - 1;
        let previous = self.start.saturating_sub(PAGE_ROWS).max(1);
        let next = end.saturating_add(1);
        panel.child(
            row()
                .gap(8.0)
                .items_center()
                .child(
                    button("artifact-csv-previous", "Previous", move |s| {
                        page(s, previous)
                    })
                    .disabled(self.start == 1),
                )
                .child(label(format!("Rows {}–{end}", self.start), muted()))
                .child(
                    button("artifact-csv-next", "Next", move |s| page(s, next))
                        .disabled(!self.has_more),
                ),
        )
    }
}

pub(crate) fn cell(value: &str, color: Color) -> El {
    let mut chars = value.chars();
    let mut visible: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        visible.push('…');
    }
    let visible = visible.replace("\r\n", " ⏎ ").replace(['\r', '\n'], " ⏎ ");
    label(visible, color)
        .w(150.0)
        .min_w(150.0)
        .px(8.0)
        .truncate()
}
