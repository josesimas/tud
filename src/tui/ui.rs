//! Drawing only; state lives in `app.rs`.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, List, ListState, Paragraph, Row, Table, Tabs, Wrap,
};

use super::app::{App, CACHE, HISTORY, LOGINS, Modal, OVERVIEW, TABS, short};

const ACCENT: Color = Color::Cyan;

const HELP: &str = "\
tud tui manages the model logins TUD uses and the database in this folder.

A login is a provider, a key and a model, kept in ~/.tud/logins.toml with
its key in the OS keychain. A database uses the login it picked (Enter on
the Logins tab), else its own config, else the default login (d).

Everywhere
  Tab ←/→ 1-4   switch tabs        ↑/↓ j/k PgUp/PgDn g/G   move
  r F5          reload             ?  help        q Esc  quit

Logins
  a  add a login                   e  edit (name, key, model, URL)
  m  pick a model from the provider's list
  Enter  use for this database     d  make it the default
  c  stop this database picking its own   x  remove

Overview
  p  the compile models: what `tud serve --root` compiles (prepare) on,
     and the failover a second attempt runs on (restart the server after)

History
  u  undo the selected operation   U  undo a schema change and what followed

Cache (answers and file layouts reused instead of asking the model again)
  x  forget the selected entry     X  forget all of them
  p  forget the stale ones         o  switch the cache on or off here

In a form: Tab/↑↓ move, Enter save, Esc cancel, Ctrl-R show the key,
Ctrl-U clear the field. Agents can do all of this with `tud cli`.";

pub fn draw(f: &mut Frame, app: &mut App) {
    let [top, body, foot] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(2),
    ])
    .areas(f.area());

    let place = match &app.db {
        Some(db) => format!(" tud · {} ", db.name),
        None => " tud · no database here ".into(),
    };
    let titles: Vec<String> = TABS
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{} {t}", i + 1))
        .collect();
    // Each tab is padded by a space either side, with a divider between tabs.
    let tabs_width = titles.iter().map(|t| t.chars().count() + 3).sum::<usize>() as u16;
    let tabs = Tabs::new(titles)
        .select(app.tab)
        .highlight_style(Style::new().fg(ACCENT).add_modifier(Modifier::BOLD));
    // The tabs and the database name share the one line above the rule. (A title on the block
    // would take that line for itself and leave the tabs no room.)
    let bar = Block::new().borders(Borders::BOTTOM);
    let [tabs_area, place_area] =
        Layout::horizontal([Constraint::Min(tabs_width), Constraint::Fill(1)])
            .areas(bar.inner(top));
    f.render_widget(bar, top);
    f.render_widget(tabs, tabs_area);
    f.render_widget(
        Paragraph::new(Line::from(place).right_aligned()),
        place_area,
    );

    match app.tab {
        OVERVIEW => overview(f, app, body),
        LOGINS => logins(f, app, body),
        HISTORY => history(f, app, body),
        _ => cache_tab(f, app, body),
    }
    footer(f, app, foot);

    if let Some(m) = &app.modal {
        modal(f, m, f.area());
    }
}

fn footer(f: &mut Frame, app: &App, area: Rect) {
    let keys = match app.tab {
        LOGINS => "a add  e edit  m model  Enter use here  d default  c clear  x remove",
        HISTORY => "u undo  U undo with what followed",
        CACHE => "x forget  X forget all  p forget stale  o on/off",
        _ => "p compile models  Tab switch tabs",
    };
    let hints = Line::from(vec![
        Span::styled(keys, Style::new().fg(ACCENT)),
        Span::styled(
            "   r reload  ? help  q quit",
            Style::new().fg(Color::DarkGray),
        ),
    ]);
    let status = match &app.status {
        Some((text, true)) => Line::from(text.as_str()).fg(Color::Red),
        Some((text, false)) => Line::from(text.as_str()).fg(Color::Green),
        None => Line::default(),
    };
    f.render_widget(Paragraph::new(vec![hints, status]), area);
}

fn overview(f: &mut Frame, app: &App, area: Rect) {
    let label = |s: &'static str| Span::styled(format!("{s:>10}  "), Style::new().fg(ACCENT));
    let mut lines = Vec::new();
    match &app.db {
        Some(db) => {
            lines.push(Line::from(vec![label("Database"), db.name.clone().bold()]));
            if !db.description.is_empty() {
                lines.push(Line::from(vec![label(""), db.description.clone().into()]));
            }
            lines.push(Line::from(vec![
                label("File"),
                db.ws.db_path().display().to_string().into(),
            ]));
            lines.push(Line::from(vec![
                label("Pending"),
                format!("{} insert(s) waiting to be organized", db.pending).into(),
            ]));
        }
        None => lines.push(Line::from(vec![
            label("Database"),
            "none here; run `tud init` in a folder to create one".dark_gray(),
        ])),
    }
    lines.push(Line::default());
    match &app.active {
        Ok(a) => {
            let from = match (&a.login, a.source.key()) {
                (Some(l), "database") => format!("login {l}, chosen for this database"),
                (Some(l), _) => format!("login {l}, the default"),
                (None, _) => "this database's own config".into(),
            };
            lines.push(Line::from(vec![label("Model"), a.llm.model.clone().bold()]));
            lines.push(Line::from(vec![
                label("Provider"),
                a.llm.provider.label().into(),
            ]));
            lines.push(Line::from(vec![label("From"), from.into()]));
            let key = crate::logins::key_source(&a.llm);
            lines.push(Line::from(vec![
                label("Key"),
                match key {
                    "none" if a.llm.provider.requires_key() => {
                        format!("none (set {})", a.llm.api_key_env).red()
                    }
                    k => k.to_string().green(),
                },
            ]));
        }
        Err(e) => lines.push(Line::from(vec![label("Model"), e.clone().red()])),
    }
    lines.push(Line::default());
    match app.compile_models() {
        Ok(c) => {
            lines.push(Line::from(vec![label("Compile"), c.model.bold()]));
            lines.push(Line::from(vec![
                label("Failover"),
                match c.failover {
                    Some(f) => f.into(),
                    None => "none".dark_gray(),
                },
            ]));
        }
        Err(e) => lines.push(Line::from(vec![label("Compile"), format!("{e:#}").red()])),
    }
    if let Some(db) = &app.db {
        lines.push(Line::default());
        if db.tables.is_empty() {
            lines.push(Line::from(vec![label("Tables"), "none yet".dark_gray()]));
        }
        for (i, (name, rows)) in db.tables.iter().enumerate() {
            let l = if i == 0 { label("Tables") } else { label("") };
            lines.push(Line::from(vec![
                l,
                format!("{name} ").into(),
                format!("{rows} row(s)").dark_gray(),
            ]));
        }
    }
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Overview ")),
        area,
    );
}

fn table<'a>(
    rows: Vec<Row<'a>>,
    widths: &[Constraint],
    header: &[&'a str],
    title: String,
) -> Table<'a> {
    Table::new(rows, widths.to_vec())
        .header(
            Row::new(header.to_vec()).style(Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
        )
        // White text: the columns shown in dark gray would vanish on the dark gray bar.
        .row_highlight_style(
            Style::new()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ")
        .block(Block::bordered().title(title))
}

fn logins(f: &mut Frame, app: &mut App, area: Rect) {
    if app.logins.logins.is_empty() {
        f.render_widget(
            Paragraph::new("No logins yet. Press a to add one.")
                .block(Block::bordered().title(" Logins ")),
            area,
        );
        return;
    }
    let in_use = app.in_use().map(String::from);
    let rows: Vec<Row> = app
        .logins
        .logins
        .iter()
        .map(|l| {
            let mark = match (
                in_use.as_deref() == Some(&l.name),
                app.logins.is_default(&l.name),
            ) {
                (true, true) => "●★",
                (true, false) => "● ",
                (false, true) => " ★",
                _ => "  ",
            };
            let llm = l.llm();
            let key = match l.key_source() {
                "none" if l.provider.requires_key() => Cell::from("none").red(),
                "none" => Cell::from("none").dark_gray(),
                k => Cell::from(k).green(),
            };
            Row::new(vec![
                Cell::from(mark).fg(ACCENT),
                Cell::from(l.name.clone()),
                Cell::from(l.provider.key()),
                Cell::from(llm.model),
                key,
                Cell::from(llm.base_url).dark_gray(),
            ])
        })
        .collect();
    let t = table(
        rows,
        &[
            Constraint::Length(2),
            Constraint::Length(16),
            Constraint::Length(11),
            Constraint::Min(18),
            Constraint::Length(11),
            Constraint::Min(10),
        ],
        &["", "name", "provider", "model", "key", "endpoint"],
        format!(
            " Logins ({}) · ● in use here  ★ default ",
            app.logins.logins.len()
        ),
    );
    f.render_stateful_widget(t, area, &mut app.login_state);
}

fn history(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(db) = &app.db else {
        f.render_widget(
            Paragraph::new("No database here, so no history.")
                .block(Block::bordered().title(" History ")),
            area,
        );
        return;
    };
    let rows: Vec<Row> = db
        .ops
        .iter()
        .map(|o| {
            let status = if o.had_ddl {
                format!("{} (schema)", o.status)
            } else {
                o.status.clone()
            };
            let status = match o.status.as_str() {
                "committed" => Cell::from(status),
                "undone" | "failed" => Cell::from(status).dark_gray(),
                _ => Cell::from(status).yellow(),
            };
            Row::new(vec![
                Cell::from(format!("#{}", o.id)),
                Cell::from(o.ts.clone()).dark_gray(),
                Cell::from(o.verb.clone()),
                status,
                Cell::from(short(&o.input, 60)),
                Cell::from(short(o.summary.as_deref().unwrap_or(""), 80)).dark_gray(),
            ])
        })
        .collect();
    let t = table(
        rows,
        &[
            Constraint::Length(6),
            Constraint::Length(19),
            Constraint::Length(9),
            Constraint::Length(18),
            Constraint::Min(16),
            Constraint::Min(16),
        ],
        &["id", "when", "verb", "status", "request", "result"],
        format!(" History ({}) ", db.ops.len()),
    );
    f.render_stateful_widget(t, area, &mut app.op_state);
}

fn cache_tab(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(db) = &app.db else {
        f.render_widget(
            Paragraph::new("No database here, so no cache.")
                .block(Block::bordered().title(" Cache ")),
            area,
        );
        return;
    };
    let cfg = &db.ws.config.cache;
    let title = format!(
        " Cache ({}) · {} · entries expire after {} ",
        db.cache.len(),
        if cfg.enabled { "on" } else { "OFF" },
        if cfg.max_age_days == 0 {
            "no age limit".to_string()
        } else {
            format!("{} days", cfg.max_age_days)
        }
    );
    if db.cache.is_empty() {
        f.render_widget(
            Paragraph::new(
                "Nothing cached yet. Answers to selects, and how files were loaded, are kept here \
                 and reused while the data they depend on is unchanged.",
            )
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(title)),
            area,
        );
        return;
    }
    let rows: Vec<Row> = db
        .cache
        .iter()
        .map(|(r, why)| {
            let depends = if r.data.is_some() {
                format!("{} + rows", r.tables.join(", "))
            } else {
                r.tables.join(", ")
            };
            let state = match why {
                Some(w) => Cell::from(format!("stale: {w}")).yellow(),
                None => Cell::from("ok").green(),
            };
            Row::new(vec![
                Cell::from(format!("#{}", r.id)),
                Cell::from(r.kind.clone()),
                Cell::from(short(&r.request, 50)),
                Cell::from(short(&depends, 30)).dark_gray(),
                Cell::from(r.hits.to_string()),
                Cell::from(r.last_used_at.clone().unwrap_or_else(|| "never".into())).dark_gray(),
                state,
            ])
        })
        .collect();
    let t = table(
        rows,
        &[
            Constraint::Length(5),
            Constraint::Length(7),
            Constraint::Min(20),
            Constraint::Min(12),
            Constraint::Length(5),
            Constraint::Length(19),
            Constraint::Min(10),
        ],
        &[
            "id",
            "kind",
            "request",
            "depends on",
            "uses",
            "last used",
            "state",
        ],
        title,
    );
    f.render_stateful_widget(t, area, &mut app.cache_state);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn boxed(f: &mut Frame, area: Rect, title: &str, color: Color, lines: Vec<Line>) {
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .title(format!(" {title} "))
                .border_style(Style::new().fg(color)),
        ),
        area,
    );
}

fn modal(f: &mut Frame, m: &Modal, area: Rect) {
    let dim = Style::new().fg(Color::DarkGray);
    match m {
        Modal::Help => {
            let lines: Vec<Line> = HELP.lines().map(Line::from).collect();
            let h = lines.len() as u16 + 2;
            // As wide as its longest line: one that wrapped would push the last line out.
            let w = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 2;
            boxed(
                f,
                centered(area, w, h),
                "Help · any key closes",
                ACCENT,
                lines,
            );
        }
        Modal::Message { title, text } => {
            let mut lines: Vec<Line> = text.lines().map(Line::from).collect();
            lines.push(Line::default());
            lines.push(Line::styled("any key closes", dim));
            let h = lines.len() as u16 + 6;
            boxed(f, centered(area, 72, h), title, Color::Red, lines);
        }
        Modal::Confirm { text, .. } => {
            let lines = vec![
                Line::from(text.as_str()),
                Line::default(),
                Line::styled("y / Enter: do it    n / Esc: cancel", dim),
            ];
            boxed(
                f,
                centered(area, 64, 7),
                "Are you sure?",
                Color::Yellow,
                lines,
            );
        }
        Modal::Form {
            title,
            fields,
            focus,
            error,
            shown,
            ..
        } => {
            let mut lines = Vec::new();
            for (i, field) in fields.iter().enumerate() {
                let value = if field.secret && !shown {
                    "•".repeat(field.value.chars().count())
                } else {
                    field.value.clone()
                };
                let here = i == *focus;
                let label = Span::styled(
                    format!("{:>9}: ", field.label),
                    if here {
                        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(ACCENT)
                    },
                );
                let mut spans = vec![label, Span::raw(value)];
                if here {
                    spans.push(Span::raw("▏"));
                }
                lines.push(Line::from(spans));
                if here {
                    lines.push(Line::styled(format!("           {}", field.hint), dim));
                }
            }
            lines.push(Line::default());
            if let Some(e) = error {
                lines.push(Line::from(e.as_str()).yellow());
            }
            lines.push(Line::styled(
                "Tab/↑↓ move  Enter save  Esc cancel  Ctrl-R show key  Ctrl-U clear",
                dim,
            ));
            let h = lines.len() as u16 + 4;
            boxed(f, centered(area, 76, h), title, ACCENT, lines);
        }
        Modal::Pick {
            title,
            options,
            filter,
            at,
            ..
        } => {
            let visible = Modal::visible(options, filter);
            let r = centered(area, 72, 20);
            f.render_widget(Clear, r);
            let block = Block::bordered()
                .title(format!(" {title} "))
                .title_bottom(Line::styled(
                    " type to filter  ↑↓ move  Enter choose  Esc cancel ",
                    dim,
                ))
                .border_style(Style::new().fg(ACCENT));
            let inner = block.inner(r);
            f.render_widget(block, r);
            let [filter_area, list_area] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("filter: ", dim),
                    Span::raw(filter.as_str()),
                    Span::raw("▏"),
                ])),
                filter_area,
            );
            if visible.is_empty() {
                let note = if filter.is_empty() {
                    "nothing to choose".to_string()
                } else {
                    format!("no match; Enter uses {filter:?} as typed")
                };
                f.render_widget(Paragraph::new(Line::styled(note, dim)), list_area);
                return;
            }
            let items: Vec<String> = visible.iter().map(|&i| options[i].1.clone()).collect();
            let list = List::new(items)
                .highlight_style(
                    Style::new()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▶ ");
            let mut state = ListState::default().with_selected(Some(*at));
            f.render_stateful_widget(list, list_area, &mut state);
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;

    use super::super::app::tests::{app, press};
    use super::super::app::{Action, Field, PickFor, Submit};
    use super::*;
    use crate::config::ProviderKind;
    use crate::logins::Login;

    fn render(a: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, a)).unwrap();
        format!("{:?}", t.backend().buffer())
    }

    fn modals() -> Vec<Modal> {
        vec![
            Modal::Help,
            Modal::Message {
                title: "Oops".into(),
                text: "it broke\nbadly".into(),
            },
            Modal::Confirm {
                text: "Remove x?".into(),
                action: Action::RemoveLogin("x".into()),
            },
            Modal::Form {
                title: "New login".into(),
                fields: vec![Field {
                    label: "API key",
                    value: "sk-hidden".into(),
                    secret: true,
                    hint: "a hint".into(),
                }],
                focus: 0,
                submit: Submit::Add(ProviderKind::Anthropic),
                error: Some("bad".into()),
                shown: false,
            },
            Modal::Pick {
                title: "Model".into(),
                options: vec![("a".into(), "a".into()), ("b".into(), "b".into())],
                filter: String::new(),
                at: 1,
                what: PickFor::Provider,
            },
            Modal::Pick {
                title: "Model".into(),
                options: vec![],
                filter: "zz".into(),
                at: 0,
                what: PickFor::Provider,
            },
        ]
    }

    #[test]
    fn every_tab_and_box_draws_at_any_size() {
        let dir = tempfile::tempdir().unwrap();
        for with_db in [true, false] {
            let sub = dir.path().join(with_db.to_string());
            std::fs::create_dir_all(&sub).unwrap();
            let mut a = app(&sub, with_db);
            a.logins
                .add(Login {
                    name: "work".into(),
                    provider: ProviderKind::Openrouter,
                    ..Login::default()
                })
                .unwrap();
            for tab in 0..TABS.len() {
                a.tab = tab;
                for m in modals().into_iter().map(Some).chain([None]) {
                    a.modal = m;
                    for (w, h) in [(120, 40), (30, 8), (1, 1)] {
                        render(&mut a, w, h);
                    }
                }
            }
        }
    }

    #[test]
    fn the_tabs_are_on_the_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        for width in [100, 50] {
            let mut t = Terminal::new(TestBackend::new(width, 30)).unwrap();
            t.draw(|f| draw(f, &mut a)).unwrap();
            let buffer = t.backend().buffer();
            let first: String = (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
            for (i, tab) in TABS.iter().enumerate() {
                assert!(first.contains(&format!("{} {tab}", i + 1)), "{first}");
            }
            if width == 100 {
                assert!(first.trim_end().ends_with("tud · Test-db"), "{first}");
            }
        }
    }

    #[test]
    fn the_help_fits_in_its_box() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        a.modal = Some(Modal::Help);
        let screen = render(&mut a, 120, 40);
        // The last line is there, and no line was cut in two to make room.
        assert!(
            screen.contains("Agents can do all of this with `tud cli`."),
            "{screen}"
        );
        assert!(
            screen.contains("undo a schema change and what followed"),
            "{screen}"
        );
    }

    #[test]
    fn the_selected_row_can_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        press(&mut a, KeyCode::Char('3'));
        let mut t = Terminal::new(TestBackend::new(120, 12)).unwrap();
        t.draw(|f| draw(f, &mut a)).unwrap();
        let buffer = t.backend().buffer();
        let row = (0..12)
            .find(|&y| (0..120).any(|x| buffer[(x, y)].symbol() == "▶"))
            .expect("a selected row");
        // The time and the result are dark gray elsewhere, which is also the bar's colour.
        let text: String = (0..120).map(|x| buffer[(x, row)].symbol()).collect();
        assert!(text.contains("insert"), "{text}");
        for x in 0..120 {
            let cell = &buffer[(x, row)];
            let hidden = cell.bg == Color::DarkGray && cell.fg == Color::DarkGray;
            assert!(!hidden, "column {x} of {text:?}");
        }
    }

    #[test]
    fn the_cache_tab_shows_entries_and_why_they_are_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        crate::cache::remember_answer(
            &a.db.as_ref().unwrap().store,
            &Default::default(),
            crate::agent::Mode::Select,
            "all the staff",
            "other instructions",
            &crate::agent::Outcome::Reply("Ann and Ben".into()),
            &[],
            Default::default(),
            1,
        )
        .unwrap();
        press(&mut a, KeyCode::Char('r'));
        press(&mut a, KeyCode::Char('4'));
        let screen = render(&mut a, 160, 20);
        assert!(screen.contains("all the staff"), "{screen}");
        assert!(screen.contains("stale: the instructions"), "{screen}");
        assert!(screen.contains("Cache (1)"), "{screen}");
        assert!(screen.contains("x forget"), "{screen}");
    }

    #[test]
    fn the_overview_names_the_model_and_secrets_stay_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        let screen = render(&mut a, 100, 30);
        assert!(screen.contains("Test-db"), "{screen}");
        assert!(screen.contains("no model configured"), "{screen}");
        assert!(screen.contains("1 insert(s) waiting"), "{screen}");
        assert!(screen.contains("claude-haiku-5-5"), "{screen}");
        assert!(screen.contains("claude-sonnet-5-5"), "{screen}");
        assert!(screen.contains("p compile models"), "{screen}");

        a.modal = modals().into_iter().nth(3);
        let screen = render(&mut a, 100, 30);
        assert!(!screen.contains("sk-hidden") && screen.contains("•••"));

        a.modal = None;
        press(&mut a, KeyCode::Char('2'));
        assert!(render(&mut a, 100, 30).contains("No logins yet"));
    }
}
