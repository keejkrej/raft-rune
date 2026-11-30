use std::{
    io::{self, Cursor, Read},
    sync::{
        OnceLock,
        mpsc::{self, Receiver, Sender, SyncSender, TryRecvError},
    },
};

use calamine::{Data, DataRef, Reader, SheetType, SheetVisible, Xlsx};
use quick_xml::events::Event;
use rune::{Color, El, Waker};

use crate::{
    State, button, button_face, col, desktop_artifacts::csv_preview::cell, ink, label, line, muted,
    row, selected_color,
};

pub(super) const FILE_LIMIT: usize = 5 * 1024 * 1024;
const UNCOMPRESSED_LIMIT: u64 = 64 * 1024 * 1024;
const SHARED_STRING_BYTES: u64 = 16 * 1024 * 1024;
const SHARED_STRINGS: usize = 250_000;
const SHEET_LIMIT: usize = 5;
const ROW_LIMIT: usize = 200;
const COLUMN_LIMIT: usize = 20;
const PAGE_ROWS: usize = 60;
const INVALID: &str = "This Excel workbook could not be read.";
const TOO_LARGE: &str = "This Excel workbook is too large to preview.";

pub(crate) enum Preview {
    Loading(Receiver<Result<Workbook, &'static str>>),
    Ready(Workbook),
    Error(&'static str),
}

struct Job {
    bytes: Vec<u8>,
    reply: Sender<Result<Workbook, &'static str>>,
    wake: Option<Waker>,
}

static WORKER: OnceLock<Option<SyncSender<Job>>> = OnceLock::new();

impl Preview {
    pub(super) fn open(bytes: Vec<u8>, wake: Option<Waker>) -> Self {
        if bytes.len() > FILE_LIMIT {
            return Self::Error(TOO_LARGE);
        }
        let worker = WORKER.get_or_init(|| {
            let (send, receive) = mpsc::sync_channel::<Job>(2);
            std::thread::Builder::new()
                .name("Raft Excel preview".into())
                .spawn(move || {
                    while let Ok(job) = receive.recv() {
                        let result = std::panic::catch_unwind(|| Workbook::read(&job.bytes))
                            .unwrap_or(Err(INVALID));
                        if job.reply.send(result).is_ok()
                            && let Some(wake) = job.wake
                        {
                            wake();
                        }
                    }
                })
                .ok()
                .map(|_| send)
        });
        let (reply, receive) = mpsc::channel();
        if worker
            .as_ref()
            .is_some_and(|worker| worker.try_send(Job { bytes, wake, reply }).is_ok())
        {
            Self::Loading(receive)
        } else {
            Self::Error("The Excel preview is busy. Close it and try again.")
        }
    }

    pub(super) fn poll(&mut self) -> bool {
        let Self::Loading(receive) = self else {
            return false;
        };
        *self = match receive.try_recv() {
            Ok(Ok(book)) => Self::Ready(book),
            Ok(Err(reason)) => Self::Error(reason),
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Self::Error(INVALID),
        };
        true
    }

    pub(super) fn workbook_mut(&mut self) -> Option<&mut Workbook> {
        match self {
            Self::Ready(book) => Some(book),
            _ => None,
        }
    }

    pub(super) fn view(&self, attachment: i64) -> El {
        match self {
            Self::Loading(_) => label("Reading Excel workbook…", muted()),
            Self::Ready(book) => book.view(attachment),
            Self::Error(reason) => label(*reason, muted()),
        }
    }
}

pub(crate) struct Workbook {
    sheets: Vec<Sheet>,
    limited: bool,
    active: usize,
    page: usize,
}

struct Sheet {
    name: String,
    first_row: u32,
    first_column: u32,
    columns: usize,
    rows: Vec<Vec<String>>,
    limited: bool,
}

fn check_archive(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() > FILE_LIMIT {
        return Err(TOO_LARGE);
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| INVALID)?;
    if archive.len() > 4_096 {
        return Err(TOO_LARGE);
    }
    let mut remaining = UNCOMPRESSED_LIMIT;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|_| INVALID)?;
        let declared = entry.size();
        if declared > remaining {
            return Err(TOO_LARGE);
        }
        let shared_strings = entry
            .name()
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("sharedStrings.xml"));
        let actual = if shared_strings {
            let limit = remaining.min(SHARED_STRING_BYTES);
            let mut xml = Vec::new();
            entry
                .take(limit + 1)
                .read_to_end(&mut xml)
                .map_err(|_| INVALID)?;
            if xml.len() as u64 > limit {
                return Err(TOO_LARGE);
            }
            check_shared_strings(&xml)?;
            xml.len() as u64
        } else {
            io::copy(&mut entry.take(remaining + 1), &mut io::sink()).map_err(|_| INVALID)?
        };
        if actual > remaining {
            return Err(TOO_LARGE);
        }
        if declared != actual {
            return Err(INVALID);
        }
        remaining -= actual;
    }
    Ok(())
}

fn check_shared_strings(bytes: &[u8]) -> Result<(), &'static str> {
    let mut reader = quick_xml::Reader::from_reader(bytes);
    let mut entries = 0;
    loop {
        match reader.read_event().map_err(|_| INVALID)? {
            Event::Start(tag) | Event::Empty(tag) => match tag.local_name().as_ref() {
                "sst" => {
                    // Calamine reserves its shared string vector from this attribute.
                    for attribute in tag.attributes() {
                        let attribute = attribute.map_err(|_| INVALID)?;
                        if attribute.key.as_ref() == "uniqueCount" {
                            let count = attribute.value.parse::<usize>().map_err(|_| INVALID)?;
                            if count > SHARED_STRINGS {
                                return Err(TOO_LARGE);
                            }
                        }
                    }
                }
                "si" => {
                    entries += 1;
                    if entries > SHARED_STRINGS {
                        return Err(TOO_LARGE);
                    }
                }
                _ => (),
            },
            Event::Eof => return Ok(()),
            _ => (),
        }
    }
}

impl Workbook {
    pub(super) fn read(bytes: &[u8]) -> Result<Self, &'static str> {
        check_archive(bytes)?;
        let mut source = Xlsx::new(Cursor::new(bytes)).map_err(|_| INVALID)?;
        let names: Vec<_> = source
            .sheets_metadata()
            .iter()
            .filter(|sheet| {
                sheet.typ == SheetType::WorkSheet && sheet.visible == SheetVisible::Visible
            })
            .take(SHEET_LIMIT + 1)
            .map(|sheet| sheet.name.clone())
            .collect();
        let limited = names.len() > SHEET_LIMIT;
        let mut sheets = Vec::new();
        for name in names.into_iter().take(SHEET_LIMIT) {
            let mut cells = source.worksheet_cells_reader(&name).map_err(|_| INVALID)?;
            let dimensions = cells.dimensions();
            let (first_row, first_column) = dimensions.start;
            let mut sheet = Sheet {
                name,
                first_row,
                first_column,
                columns: 0,
                rows: Vec::new(),
                limited: dimensions.end.0.saturating_sub(first_row) >= ROW_LIMIT as u32
                    || dimensions.end.1.saturating_sub(first_column) >= COLUMN_LIMIT as u32,
            };
            while let Some(cell) = cells.next_cell().map_err(|_| INVALID)? {
                let (row, column) = cell.get_position();
                // Read cell coordinates directly so a sparse sheet cannot create a huge range.
                let (Some(row), Some(column)) =
                    (row.checked_sub(first_row), column.checked_sub(first_column))
                else {
                    continue;
                };
                let (row, column) = (row as usize, column as usize);
                if row >= ROW_LIMIT {
                    sheet.limited = true;
                    break;
                }
                if column >= COLUMN_LIMIT {
                    sheet.limited = true;
                    continue;
                }
                let value = cell_text(cell.get_value());
                if value.is_empty() {
                    continue;
                }
                sheet.columns = sheet.columns.max(column + 1);
                if sheet.rows.len() <= row {
                    sheet.rows.resize_with(row + 1, Vec::new);
                }
                if sheet.rows[row].len() <= column {
                    sheet.rows[row].resize_with(column + 1, String::new);
                }
                sheet.rows[row][column] = value;
            }
            sheets.push(sheet);
        }
        Ok(Self {
            sheets,
            limited,
            active: 0,
            page: 0,
        })
    }

    pub(super) fn select(&mut self, index: usize) {
        if index < self.sheets.len() {
            self.active = index;
            self.page = 0;
        }
    }

    pub(super) fn page(&mut self, page: usize) {
        if self
            .sheets
            .get(self.active)
            .is_some_and(|sheet| page < sheet.rows.len().div_ceil(PAGE_ROWS))
        {
            self.page = page;
        }
    }

    pub(super) fn view(&self, attachment: i64) -> El {
        let mut panel = col().key("attachment-xlsx").gap(8.0);
        let Some(sheet) = self.sheets.get(self.active) else {
            return panel.child(label("No visible worksheets.", muted()));
        };
        let mut tabs = row().gap(4.0).scroll_x().role("group").label("Worksheets");
        for (index, sheet) in self.sheets.iter().enumerate() {
            let active = index == self.active;
            tabs = tabs.child(
                button_face(format!("attachment-xlsx-sheet-{index}"), &sheet.name)
                    .role("radio")
                    .checked(active)
                    .fill(if active {
                        selected_color()
                    } else {
                        Color::TRANSPARENT
                    })
                    .on_press(move |s: &mut State| s.select_attachment_sheet(attachment, index)),
            );
        }
        panel = panel.child(tabs);
        if self.limited {
            panel = panel.child(label(
                format!("Showing the first {SHEET_LIMIT} visible worksheets."),
                muted(),
            ));
        }
        if sheet.limited {
            panel = panel.child(label(
                format!("Preview limited to {ROW_LIMIT} rows and {COLUMN_LIMIT} columns."),
                muted(),
            ));
        }
        if sheet.rows.is_empty() {
            return panel.child(label("No data in this worksheet.", muted()));
        }
        let start = self.page * PAGE_ROWS;
        let end = (start + PAGE_ROWS).min(sheet.rows.len());
        let page = self.page;
        panel = panel.child(
            row()
                .gap(8.0)
                .items_center()
                .flex_wrap()
                .child(
                    button("attachment-xlsx-prev", "Previous", move |s| {
                        s.page_attachment_sheet(attachment, page.saturating_sub(1));
                    })
                    .disabled(start == 0),
                )
                .child(label(
                    format!(
                        "Rows {}–{}",
                        sheet.first_row as usize + start + 1,
                        sheet.first_row as usize + end
                    ),
                    muted(),
                ))
                .child(
                    button("attachment-xlsx-next", "Next", move |s| {
                        s.page_attachment_sheet(attachment, page + 1);
                    })
                    .disabled(end >= sheet.rows.len()),
                ),
        );
        let row_label = |value: String| label(value, muted()).w(58.0).min_w(58.0).px(8.0);
        let mut header = row().fill(line()).child(row_label("Row".into()));
        for column in 0..sheet.columns {
            header = header.child(cell(
                &column_name(sheet.first_column + column as u32),
                muted(),
            ));
        }
        let mut table = col().child(header);
        for (offset, values) in sheet.rows[start..end].iter().enumerate() {
            let number = sheet.first_row as usize + start + offset + 1;
            let mut entry = row()
                .key(format!("attachment-xlsx-row-{number}"))
                .items_center()
                .child(row_label(number.to_string()));
            for column in 0..sheet.columns {
                entry = entry.child(cell(values.get(column).map_or("", String::as_str), ink()));
            }
            table = table.child(entry);
        }
        panel.child(table.scroll_x())
    }
}

fn column_name(mut column: u32) -> String {
    let mut letters = vec![(b'A' + (column % 26) as u8) as char];
    while column >= 26 {
        column = column / 26 - 1;
        letters.push((b'A' + (column % 26) as u8) as char);
    }
    letters.into_iter().rev().collect()
}

fn cell_text(value: &DataRef<'_>) -> String {
    let owned;
    let text: &str = match value {
        DataRef::String(s) => s,
        DataRef::SharedString(s) => s,
        DataRef::DateTime(date) if date.is_datetime() => {
            owned = date
                .as_datetime()
                .map_or_else(|| date.to_string(), |time| time.to_string());
            &owned
        }
        _ => {
            owned = Data::from(value.clone()).to_string();
            &owned
        }
    };
    let mut chars = text.chars();
    let mut preview: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rune::{Env, Runtime};
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::{Workspace, view, workspace::PendingAttachment};

    fn workbook_fixture() -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, xml) in [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Inventory" sheetId="1" r:id="rId1"/><sheet name="Totals" sheetId="2" r:id="rId2"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="B5:XFD1048576"/><sheetData><row r="5"><c r="B5" t="inlineStr"><is><t>Apples</t></is></c><c r="D5"><f>1+2</f><v>3</v></c></row><row r="65"><c r="C65" t="inlineStr"><is><t>Second page</t></is></c></row><row r="1048576"><c r="XFD1048576"><v>500</v></c></row></sheetData></worksheet>"#,
            ),
            (
                "xl/worksheets/sheet2.xml",
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1"/><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Grand total</t></is></c></row></sheetData></worksheet>"#,
            ),
        ] {
            archive
                .start_file(path, SimpleFileOptions::default())
                .unwrap();
            archive.write_all(xml.as_bytes()).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn xlsx_keeps_coordinates_and_cached_formula_values_with_sparse_bounds() {
        let book = Workbook::read(&workbook_fixture()).unwrap();
        assert_eq!(book.sheets.len(), 2);
        let sheet = &book.sheets[0];
        assert_eq!((sheet.first_row, sheet.first_column), (4, 1));
        assert_eq!(sheet.rows[0], ["Apples", "", "3"]);
        assert_eq!(sheet.rows.len(), 61);
        assert!(sheet.limited);
        assert_eq!(column_name(26), "AA");
        assert_eq!(
            check_shared_strings(b"<sst uniqueCount=\"250001\"/>"),
            Err(TOO_LARGE)
        );
        assert!(matches!(Workbook::read(b"broken"), Err(INVALID)));
        assert!(matches!(
            Workbook::read(&vec![0; FILE_LIMIT + 1]),
            Err(TOO_LARGE)
        ));
    }

    #[test]
    fn rune_opens_an_xlsx_attachment_and_switches_rows_and_worksheets() {
        let db = Workspace::open(":memory:").unwrap();
        let channel = db.channels().unwrap()[0].id;
        db.send_with_attachments(
            channel,
            None,
            "Inventory",
            &[PendingAttachment {
                name: "report.XLSX".into(),
                bytes: workbook_fixture(),
            }],
            false,
        )
        .unwrap();
        let attachment = db.channel_files(channel).unwrap()[0].attachment.id;
        let mut rt = Runtime::new(
            State::load(db).unwrap(),
            view,
            (1150.0, 850.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        let press = |rt: &mut Runtime<State>, key: &str| {
            for _ in 0..24 {
                rt.frame(1.0 / 60.0);
            }
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let visible = |rt: &Runtime<State>, expected: &str| {
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some(expected))
        };
        press(&mut rt, &format!("export-true-{attachment}-preview"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.find("attachment-xlsx").is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "Workbook preview did not load"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
            rt.update(|s, _| {
                s.poll_attachment_previews();
            });
            rt.frame(1.0 / 60.0);
        }
        assert!(visible(&rt, "Apples"));
        press(&mut rt, "attachment-xlsx-next");
        assert!(visible(&rt, "Second page"));
        press(&mut rt, "attachment-xlsx-sheet-1");
        assert!(visible(&rt, "Grand total"));
        press(&mut rt, "attachment-xlsx-sheet-0");
        assert!(visible(&rt, "Apples"));
        assert!(!visible(&rt, "Second page"));
    }
}
