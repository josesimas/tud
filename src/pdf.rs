//! PDFs in: the text of each page, with page markers, stored as a text blob that the model
//! organizes like any other text. Scanned PDFs have no text layer and are refused.

use std::path::Path;

use anyhow::{Result, anyhow, bail};

pub fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// The text of every page, each under a `--- page N of M ---` line.
pub fn text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    text_of(&bytes)
}

fn text_of(bytes: &[u8]) -> Result<String> {
    // The extractor can panic on malformed files; that is an error for this file, not a crash.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let pages = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(bytes));
    std::panic::set_hook(hook);
    let pages = match pages {
        Ok(Ok(pages)) => pages,
        Ok(Err(e)) => bail!("not a readable PDF: {e}"),
        Err(_) => return Err(anyhow!("not a readable PDF (the text extractor gave up)")),
    };
    let n = pages.len();
    let mut out = String::new();
    for (i, page) in pages.iter().enumerate() {
        out.push_str(&format!("--- page {} of {n} ---\n", i + 1));
        out.push_str(&tidy(page));
        out.push('\n');
    }
    if pages.iter().all(|p| p.trim().is_empty()) {
        bail!(
            "the PDF has no text to read; it is probably a scan, and TUD can't read scanned \
             pages (export the text or a table from it instead)"
        );
    }
    Ok(out)
}

/// Trims line ends and squeezes runs of blank lines to one.
fn tidy(page: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in page.lines().map(str::trim_end) {
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim_matches('\n').to_string()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A minimal PDF with one page per string, each drawn in Helvetica.
    pub fn make_pdf(pages: &[&str]) -> Vec<u8> {
        let n = pages.len();
        let mut objs: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {n} >>",
                (0..n)
                    .map(|i| format!("{} 0 R", 4 + 2 * i))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        for (i, text) in pages.iter().enumerate() {
            let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
            objs.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                5 + 2 * i
            ));
            objs.push(format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            ));
        }
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn pages_are_marked_and_tidied() {
        let text = text_of(&make_pdf(&["Invoice 42", "Total due 99.50"])).unwrap();
        assert!(text.starts_with("--- page 1 of 2 ---\n"), "{text}");
        assert!(text.contains("Invoice 42"), "{text}");
        assert!(
            text.contains("--- page 2 of 2 ---\nTotal due 99.50"),
            "{text}"
        );
        assert_eq!(tidy("a  \n\n\n\nb\n"), "a\n\nb");
        assert!(is_pdf(Path::new("x.PDF")));
    }

    #[test]
    fn scans_and_junk_are_refused() {
        let scan = text_of(&make_pdf(&[""])).unwrap_err();
        assert!(scan.to_string().contains("scan"), "{scan}");
        assert!(text_of(b"not a pdf at all").is_err());
    }
}
