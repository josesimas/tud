//! Turns query results into a terminal table, CSV, TSV, JSON or an Excel workbook.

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
    }
    Ok(())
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
}
