//! `tud tui`: a full-screen interface for people. It works on the same logins file, database
//! config and store as `tud cli`, in-process.

mod app;
mod ui;

use std::path::Path;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyEventKind};

use app::App;

pub fn run(cwd: &Path) -> Result<()> {
    let mut app = App::open(cwd)?;
    // `init` also installs a panic hook that restores the terminal.
    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        while !app.quit {
            terminal.draw(|f| ui::draw(f, &mut app))?;
            // A slow action runs after its "busy" status has been drawn.
            if app.busy.is_some() {
                app.run_busy();
                continue;
            }
            if let Event::Key(k) = event::read()? {
                // Windows reports key releases too.
                if k.kind == KeyEventKind::Press {
                    app.key(k);
                }
            }
        }
        Ok(())
    })();
    ratatui::restore();
    result
}
