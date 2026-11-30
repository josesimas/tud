//! Progress lines on stderr for slow work. Quick jobs stay silent; a large one (or one that
//! turns out slow) reports about once a second, overwriting one line on a terminal.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

/// Inputs at least this big announce themselves up front.
pub const LARGE: u64 = 8 << 20;
const EVERY: Duration = Duration::from_secs(1);
/// A small job that still runs this long starts reporting.
const SLOW: Duration = Duration::from_secs(2);

pub struct Progress {
    label: String,
    total: u64,
    started: Instant,
    last: Instant,
    loud: bool,
    tty: bool,
    /// A progress line is on screen without its newline.
    open: bool,
}

impl Progress {
    /// Starts tracking `label` over `total` bytes, announcing it if it's large.
    pub fn new(label: impl Into<String>, total: u64) -> Progress {
        let now = Instant::now();
        let p = Progress {
            label: label.into(),
            total,
            started: now,
            last: now,
            loud: total >= LARGE,
            tty: std::io::stderr().is_terminal(),
            open: false,
        };
        if p.loud {
            eprintln!("tud: {} ({})...", p.label, size(total));
        }
        p
    }

    /// Reports `rows` done after `bytes` of the input, at most once a second.
    pub fn tick(&mut self, rows: u64, bytes: u64) {
        let now = Instant::now();
        if now - self.last < EVERY || (!self.loud && now - self.started < SLOW) {
            return;
        }
        self.last = now;
        let pct = (bytes * 100)
            .checked_div(self.total)
            .map_or(String::new(), |p| format!(" ({}%)", p.min(100)));
        let line = format!(
            "tud:   {}: {} rows{pct}, {}s",
            self.label,
            thousands(rows),
            self.started.elapsed().as_secs()
        );
        if self.tty {
            eprint!("\r\x1b[K{line}");
            let _ = std::io::stderr().flush();
            self.open = true;
        } else {
            eprintln!("{line}");
        }
    }

    /// Ends the job, clearing its progress line (the caller says how it went).
    pub fn done(&mut self) {
        if self.open {
            eprint!("\r\x1b[K");
            let _ = std::io::stderr().flush();
            self.open = false;
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.open {
            eprintln!();
        }
    }
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// A duration for people: `0.4s`, `12.3s`, `2m 05s`, `1h 02m`.
pub fn duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{:.1}s", d.as_secs_f64())
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, secs % 3600 / 60)
    }
}

pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(size(512), "512 bytes");
        assert_eq!(size(3 << 20), "3.0 MB");
        assert_eq!(duration(Duration::from_millis(400)), "0.4s");
        assert_eq!(duration(Duration::from_secs(125)), "2m 05s");
        assert_eq!(duration(Duration::from_secs(3720)), "1h 02m");
    }
}
