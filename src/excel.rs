//! Spreadsheets in and out. Each sheet of an Excel or OpenDocument file is read as a CSV, so the
//! rest of TUD (previews, `bulk_load`, remembered layouts) treats it like any other; and query
//! results can be written as an `.xlsx` file.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use calamine::{Data, Range, Reader};
use rusqlite::types::Value;

use crate::store::QueryResult;

/// Extensions read as spreadsheets.
pub const EXTS: &[&str] = &["xlsx", "xlsm", "xls", "xlsb", "ods"];

/// Excel's limit, header row included.
const MAX_ROWS: usize = 1_048_576;
/// Excel's limit on the text in one cell.
const MAX_CELL: usize = 32_767;

pub fn is_spreadsheet(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTS.contains(&e.to_lowercase().as_str()))
}

/// Every sheet that has something in it, as `(sheet name, CSV)`.
pub fn sheets(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut book = calamine::open_workbook_auto(path)
        .with_context(|| format!("opening {} as a spreadsheet", path.display()))?;
    let mut out = Vec::new();
    for name in book.sheet_names() {
        let range = book
            .worksheet_range(&name)
            .with_context(|| format!("reading sheet {name:?} of {}", path.display()))?;
        if let Some(csv) = to_csv(&range)? {
            out.push((name, csv));
        }
    }
    Ok(out)
}

/// A sheet as CSV, without empty rows, title lines above the header, or trailing empty columns;
/// `None` if it is empty.
fn to_csv(range: &Range<Data>) -> Result<Option<Vec<u8>>> {
    let mut rows: Vec<Vec<String>> = range
        .rows()
        .map(|r| r.iter().map(cell_text).collect::<Vec<_>>())
        .filter(|r| r.iter().any(|c| !c.is_empty()))
        .collect();
    // The header is the first row at least half as full as the fullest of the first few; a
    // title or note above it ("Q1 orders") would otherwise be taken for the column names.
    let filled = |r: &Vec<String>| r.iter().filter(|c| !c.is_empty()).count();
    let fullest = rows.iter().take(10).map(filled).max().unwrap_or(0);
    if fullest >= 2
        && let Some(header) = rows.iter().position(|r| filled(r) * 2 >= fullest)
    {
        rows.drain(..header);
    }
    let width = rows
        .iter()
        .filter_map(|r| r.iter().rposition(|c| !c.is_empty()))
        .max();
    let Some(width) = width else {
        return Ok(None);
    };
    let mut w = csv::Writer::from_writer(Vec::new());
    for r in &rows {
        w.write_record(&r[..=width])?;
    }
    Ok(Some(w.into_inner().map_err(|e| e.into_error())?))
}

/// A cell as text: dates as ISO-8601, booleans as 1/0, whole numbers without `.0`.
fn cell_text(cell: &Data) -> String {
    match cell {
        Data::Empty | Data::Error(_) => String::new(),
        Data::String(s) => s.trim().to_string(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => number(*f),
        Data::Bool(b) => if *b { "1" } else { "0" }.into(),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::DateTime(d) if d.is_duration() => clock(d.as_f64()),
        Data::DateTime(d) => {
            // A time of day alone is a fraction of a day with no date part.
            if d.as_f64() < 1.0 {
                return clock(d.as_f64());
            }
            let (y, mo, da, h, mi, s, _) = d.to_ymd_hms_milli();
            if (h, mi, s) == (0, 0, 0) {
                format!("{y:04}-{mo:02}-{da:02}")
            } else {
                format!("{y:04}-{mo:02}-{da:02}T{h:02}:{mi:02}:{s:02}")
            }
        }
    }
}

fn number(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// A number of days as `H:MM:SS`.
fn clock(days: f64) -> String {
    let secs = (days * 86_400.0).round() as i64;
    format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
}

/// Writes a query result as a one-sheet `.xlsx` workbook: a bold, frozen header row, numbers
/// as numbers, ISO dates as real dates, and columns sized to fit.
pub fn write_xlsx(result: &QueryResult, out: &mut dyn Write) -> Result<()> {
    use rust_xlsxwriter::{ExcelDateTime, Format, Workbook};

    if result.rows.len() + 1 > MAX_ROWS {
        bail!(
            "{} rows don't fit in an Excel sheet (at most {}); save as CSV instead",
            result.rows.len(),
            MAX_ROWS - 1
        );
    }
    let mut book = Workbook::new();
    let sheet = book.add_worksheet();
    sheet.set_name("Results")?;
    let bold = Format::new().set_bold();
    let date = Format::new().set_num_format("yyyy-mm-dd");
    let stamp = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
    for (c, name) in result.columns.iter().enumerate() {
        sheet.write_string_with_format(0, c as u16, name, &bold)?;
    }
    for (r, row) in result.rows.iter().enumerate() {
        let r = r as u32 + 1;
        for (c, v) in row.iter().enumerate() {
            let c = c as u16;
            match v {
                Value::Null => {}
                // Beyond 2^53 a number loses digits in Excel; keep those exact as text.
                Value::Integer(i) if i.unsigned_abs() > 1 << 53 => {
                    sheet.write_string(r, c, i.to_string())?;
                }
                Value::Integer(i) => {
                    sheet.write_number(r, c, *i as f64)?;
                }
                Value::Real(f) => {
                    sheet.write_number(r, c, *f)?;
                }
                Value::Text(s) => match iso_date(s) {
                    Some(fmt) => match ExcelDateTime::parse_from_str(s) {
                        Ok(d) => {
                            let fmt = if fmt == IsoKind::Date { &date } else { &stamp };
                            sheet.write_datetime_with_format(r, c, &d, fmt)?;
                        }
                        Err(_) => {
                            sheet.write_string(r, c, s)?;
                        }
                    },
                    None => {
                        let text: String = s.chars().take(MAX_CELL).collect();
                        sheet.write_string(r, c, text)?;
                    }
                },
                Value::Blob(b) => {
                    sheet.write_string(r, c, format!("({} bytes)", b.len()))?;
                }
            }
        }
    }
    sheet.set_freeze_panes(1, 0)?;
    sheet.autofit();
    out.write_all(&book.save_to_buffer()?)?;
    Ok(())
}

#[derive(PartialEq)]
enum IsoKind {
    Date,
    DateTime,
}

/// Whether text is exactly an ISO date (`2026-11-30`) or date and time (`2026-11-30T09:15:00`,
/// also with a space), the forms TUD stores dates in.
fn iso_date(s: &str) -> Option<IsoKind> {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let date = b.len() >= 10
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10);
    match b.len() {
        10 if date => Some(IsoKind::Date),
        19 if date
            && matches!(b[10], b'T' | b' ')
            && digits(11..13)
            && b[13] == b':'
            && digits(14..16)
            && b[16] == b':'
            && digits(17..19) =>
        {
            Some(IsoKind::DateTime)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_workbooks_read_back_as_csv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xlsx");
        let result = QueryResult {
            columns: vec![
                "name".into(),
                "joined".into(),
                "salary".into(),
                "note".into(),
            ],
            rows: vec![
                vec![
                    Value::Text("Bob".into()),
                    Value::Text("2026-11-30".into()),
                    Value::Real(1234.5),
                    Value::Null,
                ],
                vec![
                    Value::Text("Mary".into()),
                    Value::Text("2025-01-02T09:15:00".into()),
                    Value::Integer(2000),
                    Value::Text("not a date: 2025-1-2".into()),
                ],
            ],
            truncated: false,
        };
        let mut f = std::fs::File::create(&path).unwrap();
        write_xlsx(&result, &mut f).unwrap();
        drop(f);

        let sheets = sheets(&path).unwrap();
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].0, "Results");
        assert_eq!(
            String::from_utf8(sheets[0].1.clone()).unwrap(),
            "name,joined,salary,note\n\
             Bob,2026-11-30,1234.5,\n\
             Mary,2025-01-02T09:15:00,2000,not a date: 2025-1-2\n"
        );
    }

    #[test]
    fn cells_become_text() {
        assert_eq!(cell_text(&Data::Float(3.0)), "3");
        assert_eq!(cell_text(&Data::Float(2.5)), "2.5");
        assert_eq!(cell_text(&Data::Bool(true)), "1");
        assert_eq!(cell_text(&Data::String("  x ".into())), "x");
        assert_eq!(clock(0.5), "12:00:00");
        assert!(iso_date("2026-11-30").is_some());
        assert!(iso_date("2026-11-30 10:00:00").is_some());
        assert!(iso_date("2026-11-3").is_none());
        assert!(is_spreadsheet(Path::new("A.XLSX")));
    }

    #[test]
    fn every_sheet_with_data_is_read_with_real_dates() {
        use rust_xlsxwriter::{ExcelDateTime, Format, Workbook};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        let mut book = Workbook::new();
        let dates = Format::new().set_num_format("dd/mm/yyyy");
        let s = book.add_worksheet();
        s.set_name("Orders").unwrap();
        s.write_string(0, 0, "Q1 orders").unwrap(); // a title above blank rows
        s.write_string(2, 0, "customer").unwrap();
        s.write_string(2, 1, "ordered").unwrap();
        s.write_string(2, 2, "paid").unwrap();
        s.write_string(3, 0, "Acme").unwrap();
        let d = ExcelDateTime::from_ymd(2026, 3, 1).unwrap();
        s.write_datetime_with_format(3, 1, &d, &dates).unwrap();
        s.write_boolean(3, 2, true).unwrap();
        book.add_worksheet().set_name("Empty").unwrap();
        let s = book.add_worksheet();
        s.set_name("Rates").unwrap();
        s.write_string(0, 0, "currency").unwrap();
        s.write_string(0, 1, "rate").unwrap();
        s.write_string(1, 0, "USD").unwrap();
        s.write_number(1, 1, 1.08).unwrap();
        book.save(&path).unwrap();

        let sheets = sheets(&path).unwrap();
        let names: Vec<&str> = sheets.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Orders", "Rates"], "the empty sheet is skipped");
        let text = |i: usize| String::from_utf8(sheets[i].1.clone()).unwrap();
        assert_eq!(
            text(0),
            "customer,ordered,paid\nAcme,2026-03-01,1\n",
            "the title above the header is dropped"
        );
        assert_eq!(text(1), "currency,rate\nUSD,1.08\n");
    }

    #[test]
    fn empty_rows_and_columns_are_dropped() {
        let mut range = Range::new((0, 0), (3, 3));
        range.set_value((1, 0), Data::String("a".into()));
        range.set_value((1, 1), Data::String("b".into()));
        range.set_value((3, 0), Data::Int(1));
        let csv = to_csv(&range).unwrap().unwrap();
        assert_eq!(String::from_utf8(csv).unwrap(), "a,b\n1,\n");
        assert!(
            to_csv(&Range::<Data>::new((0, 0), (1, 1)))
                .unwrap()
                .is_none()
        );
    }
}
