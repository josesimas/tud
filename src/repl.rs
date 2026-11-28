//! `tud -i`: an interactive prompt, like Python's.
//!
//! Each line is a tud command without the `tud` and without quoting: `select all employees with
//! surname Smith, smiths.csv`, `undo 5`, `cache clear --match smith`. A line that doesn't start
//! with a command is a free-form request. Lines read from a pipe (`tud < steps.txt`) run one
//! after another (`tud -i < steps.txt`), stopping at the first that fails.

use std::io::{BufRead, IsTerminal};

use anyhow::Result;
use clap::{CommandFactory, Parser};
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{Context, Editor, Helper, Highlighter, Hinter, Validator};

use crate::config::{Workspace, home_tud_dir};
use crate::logins::{self, Logins};
use crate::{Cli, run};

/// Commands whose words after the verb are one request, taken as typed.
const REQUESTS: &[&str] = &["select", "delete", "correct"];
/// Global options that take a value, so the value isn't mistaken for the request.
const VALUE_FLAGS: &[&str] = &["-o", "--output", "--format"];

const HELP: &str = "\
Type a command without `tud` in front, and without quotes:
  select all employees with surname Smith, smiths.csv
  insert Bob Smith joined sales today        insert people.csv
  delete employees named Smith               correct I meant only Bob
  load dumps/                                organize
  history                                    undo 5
  cache                                      cache clear --match smith
  optimise                                   config
  init my recipes                            tui
Anything else is a free-form request: who are my top customers?
Options go in front: -v select ...  --explain select ...  --no-cache select ...

Here only:  cd <folder>  change folder (and so database)   help  this text
            exit, quit or Ctrl-D  leave                    Tab completes commands
                                                           and file names";

pub fn main(base_flags: Vec<String>) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        return piped(&base_flags);
    }
    banner();
    let mut ed: Editor<TudHelper, DefaultHistory> = Editor::new()?;
    ed.set_helper(Some(TudHelper {
        files: FilenameCompleter::new(),
        commands: commands(),
    }));
    let history = home_tud_dir().map(|d| d.join("history.txt"));
    if let Some(h) = &history {
        let _ = ed.load_history(h);
    }
    loop {
        match ed.readline(&prompt()) {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let _ = ed.add_history_entry(line);
                match line_kind(line) {
                    Line::Exit => break,
                    Line::Help => println!("{HELP}"),
                    Line::Cd(dir) => {
                        if let Err(e) = std::env::set_current_dir(dir) {
                            eprintln!("tud: can't go to {dir}: {e}");
                        } else if let Some(name) = database_name() {
                            println!("database {name}");
                        } else {
                            println!("no database here (init creates one)");
                        }
                    }
                    Line::Command => {
                        if let Err(e) = execute(&base_flags, line) {
                            eprintln!("tud: {e:#}");
                        }
                    }
                }
            }
            Err(ReadlineError::Interrupted) => println!("(Ctrl-D or exit leaves)"),
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(h) = &history {
        if let Some(dir) = h.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = ed.save_history(h);
    }
    Ok(())
}

/// Runs the lines of a pipe or file, stopping at the first that fails.
fn piped(base_flags: &[String]) -> Result<()> {
    for (n, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line_kind(line) {
            Line::Exit => break,
            Line::Help => println!("{HELP}"),
            Line::Cd(dir) => std::env::set_current_dir(dir)?,
            Line::Command => {
                execute(base_flags, line).map_err(|e| e.context(format!("line {}", n + 1)))?
            }
        }
    }
    Ok(())
}

enum Line<'a> {
    Exit,
    Help,
    Cd(&'a str),
    Command,
}

fn line_kind(line: &str) -> Line<'_> {
    match line {
        "exit" | "quit" | "\\q" => Line::Exit,
        "help" | "?" => Line::Help,
        _ => match line.strip_prefix("cd ") {
            Some(dir) => Line::Cd(dir.trim()),
            None => Line::Command,
        },
    }
}

fn execute(base_flags: &[String], line: &str) -> Result<()> {
    let argv = argv(base_flags, line);
    match Cli::try_parse_from(&argv) {
        Ok(cli) => run(cli, true),
        // --help, --version and mistakes: clap says what it has to say.
        Err(e) => {
            let _ = e.print();
            Ok(())
        }
    }
}

/// The command line a typed line stands for.
pub fn argv(base_flags: &[String], line: &str) -> Vec<String> {
    let mut out = vec!["tud".to_string()];
    out.extend(base_flags.iter().cloned());
    // Typing `tud` out of habit is fine.
    let line = line.strip_prefix("tud ").unwrap_or(line).trim();
    let rest = peel_flags(line, &mut out);
    let (verb, tail) = first_word(rest);
    let commands = commands();
    if REQUESTS.contains(&verb) {
        out.push(verb.into());
        let tail = peel_flags(tail, &mut out);
        if !tail.is_empty() {
            out.push(tail.into());
        }
    } else if verb == "insert" {
        out.push(verb.into());
        let tail = peel_flags(tail, &mut out);
        // Files are given one per word; anything else is a piece of text.
        match shlex::split(tail) {
            Some(words)
                if !words.is_empty() && words.iter().all(|w| std::path::Path::new(w).is_file()) =>
            {
                out.extend(words)
            }
            _ if !tail.is_empty() => out.push(tail.into()),
            _ => {}
        }
    } else if commands.iter().any(|c| c == verb) {
        out.push(verb.into());
        // Quotes are allowed here (`cache clear --match "bob smith"`); an apostrophe that
        // doesn't close falls back to plain words.
        out.extend(
            shlex::split(tail)
                .unwrap_or_else(|| tail.split_whitespace().map(String::from).collect()),
        );
    } else if !rest.is_empty() {
        // Free-form: the whole line is the request.
        out.push(rest.into());
    }
    out
}

/// Moves leading options (and the values of those that take one) into `out`.
fn peel_flags<'a>(mut text: &'a str, out: &mut Vec<String>) -> &'a str {
    loop {
        let (word, tail) = first_word(text);
        if !word.starts_with('-') || word.len() < 2 {
            return text;
        }
        out.push(word.into());
        text = tail;
        if VALUE_FLAGS.contains(&word) {
            let (value, tail) = first_word(text);
            out.push(value.into());
            text = tail;
        }
    }
}

fn first_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    match text.find(char::is_whitespace) {
        Some(i) => (&text[..i], text[i..].trim_start()),
        None => (text, ""),
    }
}

/// Subcommand names and aliases.
fn commands() -> Vec<String> {
    let cmd = Cli::command();
    let mut out: Vec<String> = cmd
        .get_subcommands()
        .flat_map(|c| {
            std::iter::once(c.get_name().to_string()).chain(c.get_all_aliases().map(String::from))
        })
        .filter(|n| n != "help")
        .collect();
    out.extend(["help", "exit", "quit", "cd"].map(String::from));
    out.sort();
    out
}

fn database_name() -> Option<String> {
    let ws = Workspace::discover(&std::env::current_dir().ok()?).ok()?;
    Some(
        std::path::Path::new(&ws.config.db)
            .file_stem()?
            .to_string_lossy()
            .to_string(),
    )
}

fn prompt() -> String {
    match database_name() {
        Some(name) => format!("{name}> "),
        None => "tud> ".into(),
    }
}

fn banner() {
    println!(
        "TUD {}. Type a command or just ask; help lists the commands, Ctrl-D leaves.",
        env!("CARGO_PKG_VERSION")
    );
    let ws = std::env::current_dir()
        .ok()
        .and_then(|d| Workspace::discover(&d).ok());
    let model = Logins::load()
        .ok()
        .and_then(|l| logins::resolve(ws.as_ref().map(|w| &w.config), &l).ok())
        .map(|a| format!("{} via {}", a.llm.model, a.llm.provider.key()));
    match (database_name(), model) {
        (Some(db), Some(m)) => println!("Database {db}, model {m}."),
        (Some(db), None) => println!("Database {db}; no model set up yet (try tui)."),
        (None, _) => println!("No database in this folder: init creates one, cd goes elsewhere."),
    }
}

#[derive(Helper, Hinter, Validator, Highlighter)]
struct TudHelper {
    files: FilenameCompleter,
    commands: Vec<String>,
}

impl Completer for TudHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let before = &line[..pos];
        if !before.contains(char::is_whitespace) {
            let found = self
                .commands
                .iter()
                .filter(|c| c.starts_with(before))
                .map(|c| Pair {
                    display: c.clone(),
                    replacement: format!("{c} "),
                })
                .collect();
            return Ok((0, found));
        }
        // File names after commands that take them, or after `cd`.
        let (verb, _) = first_word(before);
        if matches!(verb, "load" | "insert" | "cd") {
            return self.files.complete(line, pos, ctx);
        }
        let _ = ctx;
        Ok((pos, Vec::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        argv(&[], line)[1..].to_vec()
    }

    #[test]
    fn lines_become_command_lines() {
        assert_eq!(
            args("select all employees with surname Smith, smiths.csv"),
            ["select", "all employees with surname Smith, smiths.csv"]
        );
        assert_eq!(
            args("-v --format csv select who's here"),
            ["-v", "--format", "csv", "select", "who's here"]
        );
        assert_eq!(
            args("select -o out.csv all"),
            ["select", "-o", "out.csv", "all"]
        );
        assert_eq!(args("tud undo 5 --cascade"), ["undo", "5", "--cascade"]);
        assert_eq!(
            args("cache clear --match \"bob smith\""),
            ["cache", "clear", "--match", "bob smith"]
        );
        assert_eq!(args("init Bob's recipes"), ["init", "Bob's", "recipes"]);
        assert_eq!(
            args("who are my top customers?"),
            ["who are my top customers?"]
        );
        assert_eq!(
            args("insert Bob Smith joined"),
            ["insert", "Bob Smith joined"]
        );
    }

    #[test]
    fn every_line_parses() {
        for line in [
            "select all employees",
            "insert Bob Smith joined sales",
            "who are my top customers?",
            "undo 5 --cascade",
            "cache clear --match smith",
            "load dumps -r",
            "optimize --dry-run",
            "history 5",
            "-v --explain select x",
        ] {
            assert!(Cli::try_parse_from(argv(&[], line)).is_ok(), "{line}");
        }
    }

    #[test]
    fn special_lines() {
        assert!(matches!(line_kind("exit"), Line::Exit));
        assert!(matches!(line_kind("?"), Line::Help));
        assert!(matches!(line_kind("cd ../other"), Line::Cd("../other")));
        assert!(matches!(line_kind("select x"), Line::Command));
    }
}
