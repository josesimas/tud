//! State and key handling. Drawing is in `ui.rs`.

use std::path::Path;

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;

use crate::config::{COMPILE_FILE, CompileModels, LlmConfig, ProviderKind, Workspace};
use crate::logins::{self, Active, Login, LoginChange, Logins};
use crate::store::{CacheRow, OpInfo, Store};
use crate::{agent, cache, llm};

pub const TABS: [&str; 4] = ["Overview", "Logins", "History", "Cache"];
pub const OVERVIEW: usize = 0;
pub const LOGINS: usize = 1;
pub const HISTORY: usize = 2;
pub const CACHE: usize = 3;

/// The database in the current directory, if there is one.
pub struct Db {
    pub ws: Workspace,
    pub store: Store,
    pub name: String,
    pub description: String,
    pub tables: Vec<(String, i64)>,
    pub pending: usize,
    pub ops: Vec<OpInfo>,
    /// Each cache entry with why it no longer holds (`None`: it does).
    pub cache: Vec<(CacheRow, Option<String>)>,
}

pub struct Field {
    pub label: &'static str,
    pub value: String,
    pub secret: bool,
    pub hint: String,
}

impl Field {
    fn text(label: &'static str, value: impl Into<String>, hint: impl Into<String>) -> Field {
        Field {
            label,
            value: value.into(),
            secret: false,
            hint: hint.into(),
        }
    }

    fn secret(label: &'static str, hint: impl Into<String>) -> Field {
        Field {
            secret: true,
            ..Field::text(label, "", hint)
        }
    }
}

/// What a form does on Enter.
pub enum Submit {
    Add(ProviderKind),
    Edit(String),
    /// The compile models (`~/.tud/compile.toml`).
    Compile,
}

/// What a picker's choice is for.
pub enum PickFor {
    Provider,
    /// A model for the named login.
    Model(String),
}

/// A change that needs a yes first.
pub enum Action {
    RemoveLogin(String),
    Undo {
        id: i64,
        cascade: bool,
    },
    /// Forget these cache entries (all of them if empty).
    ClearCache(Vec<i64>),
}

pub enum Modal {
    Help,
    Message {
        title: String,
        text: String,
    },
    Confirm {
        text: String,
        action: Action,
    },
    Form {
        title: String,
        fields: Vec<Field>,
        focus: usize,
        submit: Submit,
        error: Option<String>,
        shown: bool,
    },
    Pick {
        title: String,
        /// (value, what to show)
        options: Vec<(String, String)>,
        filter: String,
        at: usize,
        what: PickFor,
    },
}

impl Modal {
    /// The options a picker shows for its filter, as indices into `options`.
    pub fn visible(options: &[(String, String)], filter: &str) -> Vec<usize> {
        let f = filter.to_lowercase();
        (0..options.len())
            .filter(|&i| options[i].1.to_lowercase().contains(&f))
            .collect()
    }
}

/// Slow work that runs after the next draw, so its status shows first.
pub enum Busy {
    Models(String),
}

pub struct App {
    pub tab: usize,
    pub db: Option<Db>,
    pub logins: Logins,
    pub active: Result<Active, String>,
    pub login_state: TableState,
    pub op_state: TableState,
    pub cache_state: TableState,
    pub modal: Option<Modal>,
    pub status: Option<(String, bool)>,
    pub quit: bool,
    pub busy: Option<Busy>,
}

impl App {
    pub fn open(cwd: &Path) -> Result<App> {
        App::new(Workspace::discover(cwd).ok(), Logins::load()?)
    }

    pub fn new(ws: Option<Workspace>, logins: Logins) -> Result<App> {
        let db = match ws {
            Some(ws) => {
                let store = Store::open(&ws.db_path(), ws.snapshot_dir())?;
                Some(Db {
                    ws,
                    store,
                    name: String::new(),
                    description: String::new(),
                    tables: Vec::new(),
                    pending: 0,
                    ops: Vec::new(),
                    cache: Vec::new(),
                })
            }
            None => None,
        };
        let mut app = App {
            tab: if db.is_some() { OVERVIEW } else { LOGINS },
            db,
            logins,
            active: Err(String::new()),
            login_state: TableState::default().with_selected(0),
            op_state: TableState::default().with_selected(0),
            cache_state: TableState::default().with_selected(0),
            modal: None,
            status: None,
            quit: false,
            busy: None,
        };
        app.reload()?;
        Ok(app)
    }

    /// Re-reads what is shown from the database and the logins in memory.
    fn reload(&mut self) -> Result<()> {
        if let Some(db) = &mut self.db {
            db.name = db.store.meta("name")?.unwrap_or_default();
            db.description = db.store.meta("description")?.unwrap_or_default();
            db.tables = db
                .store
                .describe()?
                .into_iter()
                .map(|t| (t.name, t.rows))
                .collect();
            db.pending = db.store.pending_blobs()?.len();
            db.ops = db.store.list_ops(500)?;
            let system = agent::system_prompt(&db.store, &db.ws.system_override())?;
            db.cache =
                cache::entries(&db.store, &db.ws.config.cache, &cache::fingerprint(&system))?;
        }
        self.active = logins::resolve(self.db.as_ref().map(|d| &d.ws.config), &self.logins)
            .map_err(|e| format!("{e:#}"));
        clamp(&mut self.login_state, self.logins.logins.len());
        let ops = self.db.as_ref().map_or(0, |d| d.ops.len());
        clamp(&mut self.op_state, ops);
        let entries = self.db.as_ref().map_or(0, |d| d.cache.len());
        clamp(&mut self.cache_state, entries);
        Ok(())
    }

    /// Re-reads everything from disk, picking up changes made elsewhere (e.g. by `tud cli`).
    fn refresh(&mut self) -> Result<()> {
        self.logins = self.logins.reload()?;
        if let Some(db) = &mut self.db {
            db.ws = Workspace::load(&db.ws.root)?;
        }
        self.reload()
    }

    pub fn say(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), false));
    }

    pub fn fail(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), true));
    }

    /// Reports the outcome of a change and reloads.
    fn done(&mut self, result: Result<String>) {
        match result.and_then(|msg| self.reload().map(|_| msg)) {
            Ok(msg) => self.say(msg),
            Err(e) => {
                let text = format!("{e:#}");
                self.fail(text.clone());
                self.modal = Some(Modal::Message {
                    title: "That didn't work".into(),
                    text,
                });
            }
        }
    }

    pub fn in_use(&self) -> Option<&str> {
        self.active.as_ref().ok().and_then(|a| a.login.as_deref())
    }

    pub fn selected_login(&self) -> Option<&Login> {
        self.login_state
            .selected()
            .and_then(|i| self.logins.logins.get(i))
    }

    fn selected_op(&self) -> Option<&OpInfo> {
        let db = self.db.as_ref()?;
        self.op_state.selected().and_then(|i| db.ops.get(i))
    }

    pub fn key(&mut self, k: KeyEvent) {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Some(m) = self.modal.take() {
            let keep = self.modal_key(m, k);
            if self.modal.is_none() {
                self.modal = keep;
            }
            return;
        }
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Tab | KeyCode::Right => self.tab = (self.tab + 1) % TABS.len(),
            KeyCode::BackTab | KeyCode::Left => self.tab = (self.tab + TABS.len() - 1) % TABS.len(),
            KeyCode::Char(c @ '1'..='4') => self.tab = c as usize - '1' as usize,
            KeyCode::Char('r') | KeyCode::F(5) => match self.refresh() {
                Ok(()) => self.say("Reloaded"),
                Err(e) => self.fail(format!("{e:#}")),
            },
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Home | KeyCode::Char('g') => self.step(-1_000_000),
            KeyCode::End | KeyCode::Char('G') => self.step(1_000_000),
            code => match self.tab {
                OVERVIEW => self.overview_key(code),
                LOGINS => self.logins_key(code),
                HISTORY => self.history_key(code),
                CACHE => self.cache_key(code),
                _ => {}
            },
        }
    }

    fn step(&mut self, by: i64) {
        let (state, len) = match self.tab {
            LOGINS => (&mut self.login_state, self.logins.logins.len()),
            HISTORY => (
                &mut self.op_state,
                self.db.as_ref().map_or(0, |d| d.ops.len()),
            ),
            CACHE => (
                &mut self.cache_state,
                self.db.as_ref().map_or(0, |d| d.cache.len()),
            ),
            _ => return,
        };
        if len == 0 {
            return;
        }
        let at = state.selected().unwrap_or(0) as i64 + by;
        state.select(Some(at.clamp(0, len as i64 - 1) as usize));
    }

    fn logins_key(&mut self, code: KeyCode) {
        if code == KeyCode::Char('a') {
            self.modal = Some(Modal::Pick {
                title: "New login: which provider?".into(),
                options: ProviderKind::ALL
                    .iter()
                    .map(|p| {
                        (
                            p.key().to_string(),
                            format!("{:<11} {}", p.key(), p.label()),
                        )
                    })
                    .collect(),
                filter: String::new(),
                at: 0,
                what: PickFor::Provider,
            });
            return;
        }
        let Some(login) = self.selected_login().cloned() else {
            if matches!(code, KeyCode::Char(_) | KeyCode::Enter) {
                self.fail("No logins yet: press a to add one");
            }
            return;
        };
        let name = login.name.clone();
        match code {
            KeyCode::Char('e') => self.modal = Some(self.edit_form(&login)),
            KeyCode::Char('m') => {
                self.say(format!(
                    "Asking {} for its models...",
                    login.provider.label()
                ));
                self.busy = Some(Busy::Models(name));
            }
            KeyCode::Enter | KeyCode::Char('u') => {
                let result = self.use_here(&name);
                self.done(result);
            }
            KeyCode::Char('d') => {
                let result = self
                    .logins
                    .set_default(&name)
                    .and_then(|_| self.logins.save())
                    .map(|_| format!("{name} is now the default login"));
                self.done(result);
            }
            KeyCode::Char('c') => {
                let result = self.clear_choice();
                self.done(result);
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                self.modal = Some(Modal::Confirm {
                    text: format!("Remove the login {name}? Its stored key is forgotten."),
                    action: Action::RemoveLogin(name),
                });
            }
            _ => {}
        }
    }

    fn use_here(&mut self, name: &str) -> Result<String> {
        let Some(db) = &mut self.db else {
            self.logins.set_default(name)?;
            self.logins.save()?;
            return Ok(format!(
                "No database here, so {name} is now the default login"
            ));
        };
        db.ws.config.login = Some(name.to_string());
        db.ws.save()?;
        Ok(format!("This database now uses {name}"))
    }

    fn clear_choice(&mut self) -> Result<String> {
        let Some(db) = &mut self.db else {
            anyhow::bail!("No database here to clear a choice for");
        };
        db.ws.config.login = None;
        db.ws.save()?;
        Ok(if db.ws.config.llm.is_some() {
            "This database uses its own config again".into()
        } else {
            "This database uses the default login again".into()
        })
    }

    fn history_key(&mut self, code: KeyCode) {
        let cascade = match code {
            KeyCode::Char('u') => false,
            KeyCode::Char('U') => true,
            _ => return,
        };
        let Some(op) = self.selected_op() else {
            self.fail("No operation selected");
            return;
        };
        let what = if cascade {
            format!(
                "Undo #{} ({}) and every later operation that depends on it?",
                op.id, op.verb
            )
        } else {
            format!("Undo #{} ({}: {})?", op.id, op.verb, short(&op.input, 50))
        };
        self.modal = Some(Modal::Confirm {
            text: what,
            action: Action::Undo { id: op.id, cascade },
        });
    }

    fn cache_key(&mut self, code: KeyCode) {
        let Some(db) = &mut self.db else {
            if matches!(code, KeyCode::Char(_)) {
                self.fail("No database here, so no cache");
            }
            return;
        };
        let selected = self
            .cache_state
            .selected()
            .and_then(|i| db.cache.get(i))
            .map(|(r, _)| (r.id, r.request.clone()));
        match code {
            KeyCode::Char('x') | KeyCode::Delete => match selected {
                Some((id, request)) => {
                    self.modal = Some(Modal::Confirm {
                        text: format!(
                            "Forget #{id} ({})? The model is asked again next time.",
                            short(&request, 40)
                        ),
                        action: Action::ClearCache(vec![id]),
                    })
                }
                None => self.fail("Nothing cached yet"),
            },
            KeyCode::Char('X') => {
                if db.cache.is_empty() {
                    self.fail("Nothing cached yet");
                    return;
                }
                self.modal = Some(Modal::Confirm {
                    text: format!(
                        "Forget all {} cache entries? The model is asked again next time.",
                        db.cache.len()
                    ),
                    action: Action::ClearCache(Vec::new()),
                });
            }
            KeyCode::Char('p') => {
                let stale: Vec<i64> = db
                    .cache
                    .iter()
                    .filter(|(_, why)| why.is_some())
                    .map(|(r, _)| r.id)
                    .collect();
                let result = db
                    .store
                    .cache_delete(&stale)
                    .map(|n| format!("Forgot {n} stale {}", entries(n)));
                self.done(result);
            }
            KeyCode::Char('o') => {
                db.ws.config.cache.enabled = !db.ws.config.cache.enabled;
                let on = db.ws.config.cache.enabled;
                let result = db.ws.save().map(|_| {
                    if on {
                        "The cache is on for this database".to_string()
                    } else {
                        "The cache is off for this database: every request goes to the model"
                            .to_string()
                    }
                });
                self.done(result);
            }
            _ => {}
        }
    }

    fn apply(&mut self, action: Action) {
        let result = match action {
            Action::RemoveLogin(name) => self.remove_login(&name),
            Action::Undo { id, cascade } => match &self.db {
                Some(db) => db.store.undo(id, cascade).map(|m| capitalize(&m)),
                None => Err(anyhow::anyhow!("No database here")),
            },
            Action::ClearCache(ids) => match &self.db {
                Some(db) => cache::clear(&db.store, &ids, None)
                    .map(|n| format!("Forgot {n} {}", entries(n))),
                None => Err(anyhow::anyhow!("No database here")),
            },
        };
        self.done(result);
    }

    fn remove_login(&mut self, name: &str) -> Result<String> {
        self.logins.remove(name)?;
        self.logins.save()?;
        if let Some(db) = &mut self.db
            && db.ws.config.login.as_deref() == Some(name)
        {
            db.ws.config.login = None;
            db.ws.save()?;
        }
        Ok(format!("Removed {name}"))
    }

    fn add_form(&self, p: ProviderKind) -> Modal {
        let d = LlmConfig::defaults(p);
        let key_hint = if p.requires_key() {
            format!("empty: read {} from the environment", d.api_key_env)
        } else {
            "a local server usually needs none".into()
        };
        Modal::Form {
            title: format!("New {} login", p.label()),
            fields: vec![
                Field::text("Name", self.logins.suggest_name(p), "what to call it"),
                Field::secret("API key", key_hint),
                Field::text(
                    "Model",
                    d.model,
                    "m on the Logins tab lists the provider's models",
                ),
                Field::text("Base URL", "", format!("empty: {}", d.base_url)),
            ],
            focus: 1,
            submit: Submit::Add(p),
            error: None,
            shown: false,
        }
    }

    fn edit_form(&self, l: &Login) -> Modal {
        let llm = l.llm();
        let key_hint = match l.key_source() {
            "stored" => "empty: keep the stored key".to_string(),
            _ => format!("empty: keep reading {}", llm.api_key_env),
        };
        let d = LlmConfig::defaults(l.provider);
        Modal::Form {
            title: format!("Edit {}", l.name),
            fields: vec![
                Field::text("Name", &l.name, "renaming keeps it in use"),
                Field::secret("API key", key_hint),
                Field::text("Model", llm.model, "m on the Logins tab lists the models"),
                Field::text("Base URL", &l.base_url, format!("empty: {}", d.base_url)),
            ],
            focus: 0,
            submit: Submit::Edit(l.name.clone()),
            error: None,
            shown: false,
        }
    }

    fn submit(&mut self, submit: &Submit, fields: &[Field]) -> Result<String> {
        let value = |i: usize| fields[i].value.trim().to_string();
        match submit {
            Submit::Add(p) => {
                let name = value(0);
                self.logins.add(Login {
                    name: name.clone(),
                    provider: *p,
                    api_key: value(1),
                    model: value(2),
                    base_url: value(3),
                    api_key_env: String::new(),
                    in_keychain: false,
                })?;
                self.logins.save()?;
                Ok(format!("Added {name}"))
            }
            Submit::Edit(old) => {
                let name = value(0);
                let key = value(1);
                self.logins.edit(
                    old,
                    LoginChange {
                        rename: (name != *old).then(|| name.clone()),
                        model: Some(value(2)),
                        base_url: Some(value(3)),
                        api_key: (!key.is_empty()).then_some(key),
                        api_key_env: None,
                    },
                )?;
                self.logins.save()?;
                if let Some(db) = &mut self.db
                    && db.ws.config.login.as_deref() == Some(old.as_str())
                    && name != *old
                {
                    db.ws.config.login = Some(name.clone());
                    db.ws.save()?;
                }
                Ok(format!("Saved {name}"))
            }
            Submit::Compile => self.save_compile(fields),
        }
    }

    /// Where the compile models are kept: beside the logins file.
    pub fn compile_path(&self) -> std::path::PathBuf {
        self.logins
            .path()
            .parent()
            .unwrap_or(Path::new("."))
            .join(COMPILE_FILE)
    }

    /// The compile models as saved, else a fresh install's.
    pub fn compile_models(&self) -> Result<CompileModels> {
        Ok(CompileModels::load(&self.compile_path())?.unwrap_or_else(CompileModels::defaults))
    }

    fn overview_key(&mut self, code: KeyCode) {
        if code != KeyCode::Char('p') {
            return;
        }
        match self.compile_models() {
            Ok(c) => self.modal = Some(compile_form(&c)),
            Err(e) => self.fail(format!("{e:#}")),
        }
    }

    fn save_compile(&mut self, fields: &[Field]) -> Result<String> {
        let c = CompileModels::from_input(&fields[0].value, &fields[1].value)?;
        c.save(&self.compile_path())?;
        Ok(format!(
            "Compiling on {}, failover {}. Restart `tud serve --root` to use them",
            c.model,
            c.failover.as_deref().unwrap_or("none")
        ))
    }

    fn set_model(&mut self, login: &str, model: &str) -> Result<String> {
        self.logins.edit(
            login,
            LoginChange {
                model: Some(model.to_string()),
                ..LoginChange::default()
            },
        )?;
        self.logins.save()?;
        Ok(format!("{login} now uses {model}"))
    }

    pub fn run_busy(&mut self) {
        let Some(Busy::Models(name)) = self.busy.take() else {
            return;
        };
        let Some(login) = self.logins.get(&name).cloned() else {
            return;
        };
        match llm::list_models(&self.logins.llm(&login)) {
            Ok(models) if !models.is_empty() => {
                let current = login.llm().model;
                let at = models.iter().position(|m| *m == current).unwrap_or(0);
                self.say(format!("{} models", models.len()));
                self.modal = Some(Modal::Pick {
                    title: format!("Model for {name}"),
                    options: models.into_iter().map(|m| (m.clone(), m)).collect(),
                    filter: String::new(),
                    at,
                    what: PickFor::Model(name),
                });
            }
            Ok(_) => self.fail("The provider listed no models; type one with e"),
            Err(e) => {
                let text = format!("{e:#}");
                self.fail("Couldn't list the models");
                self.modal = Some(Modal::Message {
                    title: "Couldn't list the models".into(),
                    text: format!("{text}\n\nYou can still type a model name with e (edit)."),
                });
            }
        }
    }

    /// Handles a key while `m` is open, returning the modal to keep open (if any).
    fn modal_key(&mut self, m: Modal, k: KeyEvent) -> Option<Modal> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match m {
            Modal::Help | Modal::Message { .. } => None,
            Modal::Confirm { text, action } => match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.apply(action);
                    None
                }
                KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => {
                    self.say("Nothing changed");
                    None
                }
                _ => Some(Modal::Confirm { text, action }),
            },
            Modal::Form {
                title,
                mut fields,
                mut focus,
                submit,
                mut error,
                mut shown,
            } => {
                match k.code {
                    KeyCode::Esc => {
                        self.say("Nothing changed");
                        return None;
                    }
                    KeyCode::Enter => match self.submit(&submit, &fields) {
                        Ok(msg) => {
                            self.done(Ok(msg));
                            return None;
                        }
                        Err(e) => error = Some(format!("{e:#}")),
                    },
                    KeyCode::Tab | KeyCode::Down => focus = (focus + 1) % fields.len(),
                    KeyCode::BackTab | KeyCode::Up => {
                        focus = (focus + fields.len() - 1) % fields.len()
                    }
                    KeyCode::Char('r') if ctrl => shown = !shown,
                    _ => edit(&mut fields[focus].value, k),
                }
                Some(Modal::Form {
                    title,
                    fields,
                    focus,
                    submit,
                    error,
                    shown,
                })
            }
            Modal::Pick {
                title,
                options,
                mut filter,
                mut at,
                what,
            } => {
                let visible = Modal::visible(&options, &filter);
                match k.code {
                    KeyCode::Esc => {
                        self.say("Nothing changed");
                        return None;
                    }
                    KeyCode::Up => at = at.saturating_sub(1),
                    KeyCode::Down => at = (at + 1).min(visible.len().saturating_sub(1)),
                    KeyCode::PageUp => at = at.saturating_sub(10),
                    KeyCode::PageDown => at = (at + 10).min(visible.len().saturating_sub(1)),
                    KeyCode::Enter => {
                        let chosen = match visible.get(at) {
                            Some(&i) => options[i].0.clone(),
                            // A model the listing doesn't have can still be typed in full.
                            None if matches!(what, PickFor::Model(_)) && !filter.is_empty() => {
                                filter.trim().to_string()
                            }
                            None => {
                                return Some(Modal::Pick {
                                    title,
                                    options,
                                    filter,
                                    at,
                                    what,
                                });
                            }
                        };
                        return self.picked(what, &chosen);
                    }
                    _ => {
                        edit(&mut filter, k);
                        at = 0;
                    }
                }
                Some(Modal::Pick {
                    title,
                    options,
                    filter,
                    at,
                    what,
                })
            }
        }
    }

    fn picked(&mut self, what: PickFor, chosen: &str) -> Option<Modal> {
        match what {
            PickFor::Provider => {
                let p = ProviderKind::ALL.into_iter().find(|p| p.key() == chosen)?;
                Some(self.add_form(p))
            }
            PickFor::Model(login) => {
                let result = self.set_model(&login, chosen);
                self.done(result);
                None
            }
        }
    }
}

/// The form for the compile models.
fn compile_form(c: &CompileModels) -> Modal {
    Modal::Form {
        title: "Compile models (tud serve --root, prepare)".into(),
        fields: vec![
            Field::text(
                "Compile model",
                &c.model,
                "every compilation starts on this one",
            ),
            Field::text(
                "Failover model",
                c.failover.as_deref().unwrap_or("none"),
                "a second attempt the host asks for; none: no failover",
            ),
        ],
        focus: 0,
        submit: Submit::Compile,
        error: None,
        shown: false,
    }
}

/// Edits a text value: typing, Backspace, Ctrl-U clears, Ctrl-W deletes a word.
fn edit(value: &mut String, k: KeyEvent) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Backspace => {
            value.pop();
        }
        KeyCode::Char('u') if ctrl => value.clear(),
        KeyCode::Char('w') if ctrl => {
            let keep = value.trim_end().rfind(' ').map_or(0, |i| i + 1);
            value.truncate(keep);
        }
        KeyCode::Char(c) if !ctrl => value.push(c),
        _ => {}
    }
}

fn entries(n: usize) -> &'static str {
    if n == 1 {
        "cache entry"
    } else {
        "cache entries"
    }
}

fn clamp(state: &mut TableState, len: usize) {
    state.select(match (state.selected(), len) {
        (_, 0) => None,
        (Some(i), n) => Some(i.min(n - 1)),
        (None, _) => Some(0),
    });
}

pub fn short(s: &str, max: usize) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::config::Config;

    pub fn app(dir: &Path, with_db: bool) -> App {
        let ws = with_db.then(|| {
            let ws = Workspace::create(
                dir,
                Config {
                    db: "t.sqlite".into(),
                    login: None,
                    llm: None,
                    cache: Default::default(),
                },
            )
            .unwrap();
            let store = Store::open(&ws.db_path(), ws.snapshot_dir()).unwrap();
            store.init("Test-db", "a test").unwrap();
            store
                .insert_blob("hello", "command line", "text/plain", b"hello")
                .unwrap();
            ws
        });
        let logins = Logins::load_from(&dir.join("home/logins.toml")).unwrap();
        App::new(ws, logins).unwrap()
    }

    pub fn press(a: &mut App, code: KeyCode) {
        a.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    pub fn typed(a: &mut App, text: &str) {
        for c in text.chars() {
            press(a, KeyCode::Char(c));
        }
    }

    #[test]
    fn adding_a_login_picks_a_provider_then_fills_a_form() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        assert_eq!(a.tab, OVERVIEW);
        press(&mut a, KeyCode::Char('2'));
        press(&mut a, KeyCode::Char('a'));
        typed(&mut a, "router");
        press(&mut a, KeyCode::Enter);
        let Some(Modal::Form { focus, .. }) = &a.modal else {
            panic!("expected the form")
        };
        assert_eq!(*focus, 1, "the key field comes first");
        typed(&mut a, "sk-or-1");
        press(&mut a, KeyCode::Enter);
        assert!(a.modal.is_none());
        let saved = Logins::load_from(a.logins.path()).unwrap();
        let l = saved.find("openrouter").unwrap();
        assert_eq!(l.api_key, "sk-or-1");
        assert_eq!(l.model, "anthropic/claude-opus-5.5");
        // The first login is the default, so the database uses it.
        assert_eq!(a.in_use(), Some("openrouter"));
    }

    #[test]
    fn using_editing_and_removing_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        for (name, p) in [
            ("one", ProviderKind::Anthropic),
            ("two", ProviderKind::Opencode),
        ] {
            a.logins
                .add(Login {
                    name: name.into(),
                    provider: p,
                    ..Login::default()
                })
                .unwrap();
        }
        a.reload().unwrap();
        a.tab = LOGINS;
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.in_use(), Some("two"));
        assert_eq!(
            Workspace::load(dir.path()).unwrap().config.login.as_deref(),
            Some("two")
        );

        // Rename it; the database follows.
        press(&mut a, KeyCode::Char('e'));
        a.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typed(&mut a, "zen");
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.in_use(), Some("zen"));
        assert_eq!(
            Workspace::load(dir.path()).unwrap().config.login.as_deref(),
            Some("zen")
        );

        press(&mut a, KeyCode::Char('x'));
        press(&mut a, KeyCode::Char('n'));
        assert_eq!(a.logins.logins.len(), 2);
        press(&mut a, KeyCode::Char('x'));
        press(&mut a, KeyCode::Char('y'));
        assert_eq!(a.logins.logins.len(), 1);
        // The database chose it, so it falls back to the default.
        assert_eq!(a.in_use(), Some("one"));
        assert_eq!(Workspace::load(dir.path()).unwrap().config.login, None);
    }

    #[test]
    fn picking_a_model_accepts_one_the_list_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), false);
        assert_eq!(a.tab, LOGINS, "no database: start on logins");
        a.logins
            .add(Login {
                name: "local".into(),
                provider: ProviderKind::Openai,
                ..Login::default()
            })
            .unwrap();
        a.modal = Some(Modal::Pick {
            title: "Model".into(),
            options: vec![("qwen3".into(), "qwen3".into())],
            filter: String::new(),
            at: 0,
            what: PickFor::Model("local".into()),
        });
        typed(&mut a, "llama4");
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.logins.find("local").unwrap().model, "llama4");
    }

    #[test]
    fn the_cache_tab_forgets_entries_and_switches_the_cache_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        let store = &a.db.as_ref().unwrap().store;
        for q in ["all staff", "how many staff"] {
            cache::remember_answer(
                store,
                &cache::CacheConfig::default(),
                agent::Mode::Select,
                q,
                "whatever",
                &agent::Outcome::Reply("an answer".into()),
                &[],
                Default::default(),
                1,
            )
            .unwrap();
        }
        a.reload().unwrap();
        press(&mut a, KeyCode::Char('4'));
        assert_eq!(a.tab, CACHE);
        let db = a.db.as_ref().unwrap();
        assert_eq!(db.cache.len(), 2);
        assert!(
            db.cache[0].1.as_deref().unwrap().contains("instructions"),
            "made under other instructions, so stale"
        );

        press(&mut a, KeyCode::Char('x'));
        press(&mut a, KeyCode::Char('y'));
        assert_eq!(a.db.as_ref().unwrap().cache.len(), 1);
        press(&mut a, KeyCode::Char('p'));
        assert!(a.db.as_ref().unwrap().cache.is_empty());
        assert_eq!(a.status.as_ref().unwrap().0, "Forgot 1 stale cache entry");

        press(&mut a, KeyCode::Char('o'));
        assert!(!Workspace::load(dir.path()).unwrap().config.cache.enabled);
        press(&mut a, KeyCode::Char('o'));
        assert!(Workspace::load(dir.path()).unwrap().config.cache.enabled);
    }

    #[test]
    fn undo_from_history_asks_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        a.tab = HISTORY;
        assert_eq!(a.db.as_ref().unwrap().ops.len(), 1);
        press(&mut a, KeyCode::Char('u'));
        assert!(matches!(a.modal, Some(Modal::Confirm { .. })));
        press(&mut a, KeyCode::Enter);
        let (msg, err) = a.status.clone().unwrap();
        assert!(!err, "{msg}");
        assert_eq!(a.db.as_ref().unwrap().ops.len(), 2);
    }

    #[test]
    fn the_compile_models_are_seen_and_changed_on_the_overview() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), true);
        let path = dir.path().join("home").join(COMPILE_FILE);
        assert_eq!(a.compile_path(), path);
        // Nothing saved yet: a fresh install's.
        assert_eq!(a.compile_models().unwrap(), CompileModels::defaults());
        press(&mut a, KeyCode::Char('p'));
        let Some(Modal::Form { fields, .. }) = &a.modal else {
            panic!("expected the form")
        };
        assert_eq!(fields[0].value, "claude-haiku-5-5");
        assert_eq!(fields[1].value, "claude-sonnet-5-5");

        // The failover can't be the compile model; the form stays open and says why.
        press(&mut a, KeyCode::Down);
        a.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typed(&mut a, "claude-haiku-5-5");
        press(&mut a, KeyCode::Enter);
        let Some(Modal::Form { error, .. }) = &a.modal else {
            panic!("the form should still be open")
        };
        assert!(error.as_deref().unwrap().contains("differ"), "{error:?}");
        assert!(!path.exists());
        // An empty compile model isn't taken either.
        press(&mut a, KeyCode::Up);
        a.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        press(&mut a, KeyCode::Enter);
        assert!(
            matches!(&a.modal, Some(Modal::Form { error: Some(e), .. }) if e.contains("empty"))
        );

        typed(&mut a, "claude-sonnet-5-5");
        press(&mut a, KeyCode::Down);
        a.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        typed(&mut a, "none");
        press(&mut a, KeyCode::Enter);
        assert!(a.modal.is_none());
        let (msg, err) = a.status.clone().unwrap();
        assert!(!err && msg.contains("Restart `tud serve --root`"), "{msg}");
        assert_eq!(
            CompileModels::load(&path).unwrap(),
            Some(CompileModels {
                model: "claude-sonnet-5-5".into(),
                failover: None
            })
        );
        // Opened again, it shows what was saved.
        press(&mut a, KeyCode::Char('p'));
        let Some(Modal::Form { fields, .. }) = &a.modal else {
            panic!()
        };
        assert_eq!(fields[1].value, "none");
    }
}
