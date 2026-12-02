//! Turns query results into a terminal table, CSV, TSV, JSON, XML or an Excel workbook.

use std::io::Write;
use std::path::Path;

use anyhow::Result;
use comfy_table::{ContentArrangement, Table, presets};
use rusqlite::types::Value;

use crate::store::{QueryResult, value_to_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Table,
    Csv,
    Tsv,
    Json,
    Xml,
    /// An Excel workbook; only to a file.
    Xlsx,
}

impl Format {
    /// Picks a format from a file extension; tables don't belong in files, so CSV is the default.
    pub fn for_path(path: &Path) -> Format {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .as_deref()
        {
            Some("json") => Format::Json,
            Some("tsv") => Format::Tsv,
            Some("xml") => Format::Xml,
            Some("xlsx") => Format::Xlsx,
            _ => Format::Csv,
        }
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Text(s) => s.clone(),
        Value::Blob(b) => format!("<blob {} bytes>", b.len()),
    }
}

pub fn render(r: &QueryResult, format: Format, out: &mut dyn Write) -> Result<()> {
    match format {
        Format::Xlsx => crate::excel::write_xlsx(r, out)?,
        Format::Table => {
            if r.rows.is_empty() {
                writeln!(out, "(no rows)")?;
                return Ok(());
            }
            let mut t = Table::new();
            t.load_style(presets::UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic)
                .set_header(&r.columns);
            for row in &r.rows {
                t.add_row(row.iter().map(text));
            }
            writeln!(out, "{t}")?;
        }
        Format::Csv | Format::Tsv => {
            let delimiter = if format == Format::Tsv { b'\t' } else { b',' };
            let mut w = csv::WriterBuilder::new()
                .delimiter(delimiter)
                .from_writer(out);
            w.write_record(&r.columns)?;
            for row in &r.rows {
                w.write_record(row.iter().map(text))?;
            }
            w.flush()?;
        }
        Format::Json => {
            let rows: Vec<serde_json::Value> = r
                .rows
                .iter()
                .map(|row| {
                    let obj = r
                        .columns
                        .iter()
                        .cloned()
                        .zip(row.iter().map(value_to_json))
                        .collect();
                    serde_json::Value::Object(obj)
                })
                .collect();
            serde_json::to_writer_pretty(&mut *out, &rows)?;
            writeln!(out)?;
        }
        Format::Xml => {
            // The layout `mysql --xml` uses: column names are attributes, since many (`COUNT(*)`,
            // `first name`) aren't valid element names.
            writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
            writeln!(
                out,
                "<resultset xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">"
            )?;
            for row in &r.rows {
                writeln!(out, "  <row>")?;
                for (column, value) in r.columns.iter().zip(row) {
                    let name = xml_escape(column, true);
                    match value {
                        Value::Null => {
                            writeln!(out, "    <field name=\"{name}\" xsi:nil=\"true\"/>")?
                        }
                        v => writeln!(
                            out,
                            "    <field name=\"{name}\">{}</field>",
                            xml_escape(&text(v), false)
                        )?,
                    }
                }
                writeln!(out, "  </row>")?;
            }
            writeln!(out, "</resultset>")?;
        }
    }
    Ok(())
}

/// Writes the plain replies of a command ("Inserted", an answer in words) as a `tud_message`
/// list, in JSON or XML; in any other format they are just lines of text.
pub fn messages(messages: &[String], format: Format, out: &mut dyn Write) -> Result<()> {
    match format {
        Format::Json => {
            serde_json::to_writer_pretty(
                &mut *out,
                &serde_json::json!({ "tud_message": messages }),
            )?;
            writeln!(out)?;
        }
        Format::Xml => {
            writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
            writeln!(out, "<tud_message>")?;
            for m in messages {
                writeln!(out, "  <message>{}</message>", xml_escape(m, false))?;
            }
            writeln!(out, "</tud_message>")?;
        }
        _ => {
            for m in messages {
                writeln!(out, "{m}")?;
            }
        }
    }
    Ok(())
}

/// Escapes text for XML. Characters XML 1.0 can't hold at all (most control characters) are
/// dropped; in an attribute, quotes and whitespace other than a space are escaped too, so a
/// parser gives them back unchanged.
fn xml_escape(s: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\t' | '\n' if attribute => out.push_str(&format!("&#{};", c as u32)),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(c),
            c if (c as u32) < 0x20 || matches!(c, '\u{FFFE}' | '\u{FFFF}') => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_and_json() {
        let r = QueryResult {
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![Value::Integer(1), Value::Text("Bob, Jr".into())]],
            truncated: false,
        };
        let mut buf = Vec::new();
        render(&r, Format::Csv, &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "id,name\n1,\"Bob, Jr\"\n");
        let mut buf = Vec::new();
        render(&r, Format::Json, &mut buf).unwrap();
        assert!(
            String::from_utf8(buf)
                .unwrap()
                .contains("\"name\": \"Bob, Jr\"")
        );
        assert_eq!(Format::for_path(Path::new("a.JSON")), Format::Json);
        assert_eq!(Format::for_path(Path::new("r.xlsx")), Format::Xlsx);
    }

    #[test]
    fn xml() {
        let r = QueryResult {
            columns: vec!["id".into(), "COUNT(*) \"n\"".into(), "note".into()],
            rows: vec![vec![
                Value::Integer(1),
                Value::Text("Smith & <Sons>\u{1}".into()),
                Value::Null,
            ]],
            truncated: false,
        };
        let mut buf = Vec::new();
        render(&r, Format::Xml, &mut buf).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <resultset xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n  <row>\n    \
             <field name=\"id\">1</field>\n    \
             <field name=\"COUNT(*) &quot;n&quot;\">Smith &amp; &lt;Sons&gt;</field>\n    \
             <field name=\"note\" xsi:nil=\"true\"/>\n  </row>\n</resultset>\n"
        );
        assert_eq!(Format::for_path(Path::new("a.xml")), Format::Xml);
    }

    #[test]
    fn replies_are_a_tud_message_list() {
        let said = ["Inserted".to_string(), "Tom & Jerry".to_string()];
        let mut buf = Vec::new();
        messages(&said, Format::Json, &mut buf).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "tud_message": ["Inserted", "Tom & Jerry"] })
        );
        let mut buf = Vec::new();
        messages(&said, Format::Xml, &mut buf).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tud_message>\n  \
             <message>Inserted</message>\n  <message>Tom &amp; Jerry</message>\n</tud_message>\n"
        );
    }
}
