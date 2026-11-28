//! Model logins: a named provider, key and model, kept per user in `~/.tud/logins.toml`.
//!
//! A database uses the login its config names, else its own `[llm]` table, else the default
//! login. Keys go in the OS keychain (Windows Credential Manager, macOS Keychain, Secret
//! Service on Linux); the file only notes that a login has one. With `TUD_NO_KEYCHAIN=1` keys
//! are kept in the file instead. Either way they never reach a database's config or any output.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Config, LlmConfig, ProviderKind, home_tud_dir};

pub const LOGINS_FILE: &str = "logins.toml";
const KEYCHAIN_SERVICE: &str = "tud";

/// True when `TUD_NO_KEYCHAIN` is set (to anything but 0).
fn keychain_off() -> bool {
    std::env::var("TUD_NO_KEYCHAIN").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
}

/// Where stored keys live.
#[derive(Clone, Default)]
enum Keys {
    /// In `logins.toml` itself.
    #[default]
    File,
    Keychain,
    #[cfg(test)]
    Memory(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>),
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Keys {
    fn name(&self) -> &'static str {
        match self {
            Keys::File => "file",
            Keys::Keychain => "keychain",
            #[cfg(test)]
            Keys::Memory(_) => "memory",
        }
    }

    fn entry(login: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(KEYCHAIN_SERVICE, login)?)
    }

    fn get(&self, login: &str) -> Result<Option<String>> {
        match self {
            Keys::File => Ok(None),
            Keys::Keychain => match Keys::entry(login)?.get_password() {
                Ok(k) => Ok(Some(k).filter(|k| !k.is_empty())),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(e.into()),
            },
            #[cfg(test)]
            Keys::Memory(m) => Ok(m.lock().unwrap().get(login).cloned()),
        }
    }

    fn set(&self, login: &str, key: &str) -> Result<()> {
        match self {
            Keys::File => unreachable!("file keys are kept on the login"),
            Keys::Keychain => Keys::entry(login)?.set_password(key).context(
                "storing the key in the OS keychain (TUD_NO_KEYCHAIN=1 keeps keys in logins.toml)",
            ),
            #[cfg(test)]
            Keys::Memory(m) => {
                m.lock().unwrap().insert(login.into(), key.into());
                Ok(())
            }
        }
    }

    fn delete(&self, login: &str) -> Result<()> {
        match self {
            Keys::File => Ok(()),
            Keys::Keychain => match Keys::entry(login)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(e.into()),
            },
            #[cfg(test)]
            Keys::Memory(m) => {
                m.lock().unwrap().remove(login);
                Ok(())
            }
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Login {
    pub name: String,
    pub provider: ProviderKind,
    /// Empty: the provider's usual model.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Empty: the provider's usual endpoint.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// The key itself, only when keys are kept in the file (`TUD_NO_KEYCHAIN`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// The key is in the OS keychain, under service `tud` and the login's name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_keychain: bool,
    /// Empty: the provider's usual variable (e.g. `ANTHROPIC_API_KEY`), used when no key is stored.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key_env: String,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("name", &self.name)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &(!self.api_key.is_empty()))
            .field("in_keychain", &self.in_keychain)
            .field("api_key_env", &self.api_key_env)
            .finish()
    }
}

impl Login {
    /// The login's settings. A key in the keychain isn't read here; see [`Logins::llm`].
    pub fn llm(&self) -> LlmConfig {
        let mut llm = LlmConfig::defaults(self.provider);
        if !self.model.is_empty() {
            llm.model = self.model.clone();
        }
        if !self.base_url.is_empty() {
            llm.base_url = self.base_url.clone();
        }
        if !self.api_key_env.is_empty() {
            llm.api_key_env = self.api_key_env.clone();
        }
        if !self.api_key.is_empty() {
            llm.key = Some(self.api_key.clone());
        }
        llm
    }

    /// Where the key comes from: "stored", "environment" or "none". Never the key itself.
    pub fn key_source(&self) -> &'static str {
        if self.in_keychain {
            "stored"
        } else {
            key_source(&self.llm())
        }
    }
}

pub fn key_source(llm: &LlmConfig) -> &'static str {
    if llm.key.is_some() {
        "stored"
    } else if llm.api_key().is_some() {
        "environment"
    } else {
        "none"
    }
}

/// Changes to a login; `None` keeps the current value.
#[derive(Debug, Default)]
pub struct LoginChange {
    pub rename: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Logins {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, rename = "login")]
    pub logins: Vec<Login>,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    keys: Keys,
}

impl Logins {
    /// Loads `~/.tud/logins.toml`, keeping keys in the OS keychain unless `TUD_NO_KEYCHAIN`.
    pub fn load() -> Result<Logins> {
        let dir = home_tud_dir().context("can't find the home directory (set TUD_HOME)")?;
        let mut logins = Logins::load_from(&dir.join(LOGINS_FILE))?;
        if !keychain_off() {
            logins.keys = Keys::Keychain;
            logins.migrate();
        }
        Ok(logins)
    }

    /// Loads the file again, keeping where keys live.
    pub fn reload(&self) -> Result<Logins> {
        let mut logins = Logins::load_from(&self.path)?;
        logins.keys = self.keys.clone();
        logins.migrate();
        Ok(logins)
    }

    /// Moves keys still written in the file into the keychain. Best effort: a key that can't
    /// be moved stays in the file and keeps working.
    fn migrate(&mut self) {
        if matches!(self.keys, Keys::File) {
            return;
        }
        let mut moved = false;
        for login in &mut self.logins {
            if !login.api_key.is_empty() && self.keys.set(&login.name, &login.api_key).is_ok() {
                login.api_key.clear();
                login.in_keychain = true;
                moved = true;
            }
        }
        if moved {
            let _ = self.save();
        }
    }

    /// Where stored keys live: "keychain" or "file".
    pub fn key_store(&self) -> &'static str {
        self.keys.name()
    }

    /// The login's settings with its stored key, reading the keychain if that's where it is.
    pub fn llm(&self, login: &Login) -> LlmConfig {
        let mut llm = login.llm();
        if login.in_keychain {
            llm.key = self.keys.get(&login.name).ok().flatten();
        }
        llm
    }

    /// Stores (or, if empty, forgets) the key of login `idx`.
    fn store_key(&mut self, idx: usize, key: String) -> Result<()> {
        let login = &mut self.logins[idx];
        if key.is_empty() {
            if login.in_keychain {
                self.keys.delete(&login.name)?;
            }
            login.api_key.clear();
            login.in_keychain = false;
        } else if matches!(self.keys, Keys::File) {
            login.api_key = key;
            login.in_keychain = false;
        } else {
            self.keys.set(&login.name, &key)?;
            login.api_key.clear();
            login.in_keychain = true;
        }
        Ok(())
    }

    /// Loads `path`, or an empty set if it doesn't exist yet. Keys stay in the file.
    pub fn load_from(path: &Path) -> Result<Logins> {
        let mut logins: Logins = match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Logins::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        logins.path = path.to_path_buf();
        Ok(logins)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.path, toml::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Login> {
        self.logins.iter().find(|l| l.name == name)
    }

    pub fn find(&self, name: &str) -> Result<&Login> {
        match self.get(name) {
            Some(l) => Ok(l),
            None => bail!("no login named {name:?}"),
        }
    }

    pub fn is_default(&self, name: &str) -> bool {
        self.default.as_deref() == Some(name)
    }

    /// Adds a login. The first one becomes the default.
    pub fn add(&mut self, mut login: Login) -> Result<()> {
        check_name(&login.name)?;
        if self.get(&login.name).is_some() {
            bail!("a login named {:?} already exists", login.name);
        }
        let key = std::mem::take(&mut login.api_key);
        login.in_keychain = false;
        let name = login.name.clone();
        self.logins.push(login);
        if let Err(e) = self.store_key(self.logins.len() - 1, key) {
            self.logins.pop();
            return Err(e);
        }
        if self.logins.len() == 1 {
            self.default = Some(name);
        }
        Ok(())
    }

    pub fn edit(&mut self, name: &str, change: LoginChange) -> Result<()> {
        if let Some(new) = &change.rename
            && new != name
        {
            check_name(new)?;
            if self.get(new).is_some() {
                bail!("a login named {new:?} already exists");
            }
        }
        let Some(idx) = self.logins.iter().position(|l| l.name == name) else {
            bail!("no login named {name:?}");
        };
        if let Some(new) = &change.rename
            && new != name
            && self.logins[idx].in_keychain
            && let Some(key) = self.keys.get(name)?
        {
            self.keys.set(new, &key)?;
            self.keys.delete(name)?;
        }
        let login = &mut self.logins[idx];
        if let Some(v) = change.model {
            login.model = v;
        }
        if let Some(v) = change.base_url {
            login.base_url = v;
        }
        if let Some(v) = change.api_key_env {
            login.api_key_env = v;
        }
        if let Some(new) = change.rename {
            login.name = new.clone();
            if self.is_default(name) {
                self.default = Some(new);
            }
        }
        if let Some(key) = change.api_key {
            self.store_key(idx, key)?;
        }
        Ok(())
    }

    /// Removes a login. If it was the default, the first remaining one takes over.
    pub fn remove(&mut self, name: &str) -> Result<Login> {
        self.find(name)?;
        let idx = self.logins.iter().position(|l| l.name == name).unwrap();
        let removed = self.logins.remove(idx);
        if removed.in_keychain {
            self.keys.delete(name)?;
        }
        if self.is_default(name) {
            self.default = self.logins.first().map(|l| l.name.clone());
        }
        Ok(removed)
    }

    pub fn set_default(&mut self, name: &str) -> Result<()> {
        self.find(name)?;
        self.default = Some(name.to_string());
        Ok(())
    }

    /// A free name like `anthropic`, `anthropic-2`, ... for a new login.
    pub fn suggest_name(&self, provider: ProviderKind) -> String {
        let base = provider.key();
        (1..)
            .map(|i| {
                if i == 1 {
                    base.to_string()
                } else {
                    format!("{base}-{i}")
                }
            })
            .find(|n| self.get(n).is_none())
            .unwrap()
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name != name.trim() {
        bail!("a login needs a name without surrounding spaces");
    }
    Ok(())
}

/// Where the model a database uses comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The login named in the database's config.
    Database,
    /// The database's own `[llm]` table.
    Config,
    /// The default login.
    Default,
}

impl Source {
    pub fn key(self) -> &'static str {
        match self {
            Source::Database => "database",
            Source::Config => "config",
            Source::Default => "default",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Active {
    pub llm: LlmConfig,
    pub login: Option<String>,
    pub source: Source,
}

/// The model a database (or, with no database, a new one) would use.
pub fn resolve(config: Option<&Config>, logins: &Logins) -> Result<Active> {
    if let Some(name) = config.and_then(|c| c.login.as_deref()) {
        let login = logins.get(name).with_context(|| {
            format!("no login named {name:?} (this database's config names it; pick another)")
        })?;
        return Ok(Active {
            llm: logins.llm(login),
            login: Some(name.to_string()),
            source: Source::Database,
        });
    }
    if let Some(llm) = config.and_then(|c| c.llm.clone()) {
        return Ok(Active {
            llm,
            login: None,
            source: Source::Config,
        });
    }
    if let Some(name) = &logins.default
        && let Some(login) = logins.get(name)
    {
        return Ok(Active {
            llm: logins.llm(login),
            login: Some(name.clone()),
            source: Source::Default,
        });
    }
    bail!("no model configured: add a login with `tud tui` or `tud cli logins add`")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(name: &str, provider: ProviderKind) -> Login {
        Login {
            name: name.into(),
            provider,
            ..Login::default()
        }
    }

    #[test]
    fn first_login_is_default_and_removal_hands_it_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Logins::load_from(&dir.path().join(LOGINS_FILE)).unwrap();
        l.add(login("a", ProviderKind::Anthropic)).unwrap();
        l.add(login("b", ProviderKind::Openrouter)).unwrap();
        assert!(l.add(login("a", ProviderKind::Openai)).is_err());
        assert_eq!(l.default.as_deref(), Some("a"));
        l.remove("a").unwrap();
        assert_eq!(l.default.as_deref(), Some("b"));
        assert!(l.remove("zz").unwrap_err().to_string().starts_with("no "));
    }

    #[test]
    fn saves_and_loads_without_leaking_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOGINS_FILE);
        let mut l = Logins::load_from(&path).unwrap();
        l.add(Login {
            api_key: "sk-secret".into(),
            model: "m1".into(),
            ..login("work", ProviderKind::Anthropic)
        })
        .unwrap();
        l.edit(
            "work",
            LoginChange {
                rename: Some("job".into()),
                model: Some("m2".into()),
                ..LoginChange::default()
            },
        )
        .unwrap();
        l.save().unwrap();
        let back = Logins::load_from(&path).unwrap();
        let job = back.find("job").unwrap();
        assert_eq!(back.default.as_deref(), Some("job"));
        assert_eq!(job.llm().model, "m2");
        assert_eq!(job.llm().key.as_deref(), Some("sk-secret"));
        assert_eq!(job.key_source(), "stored");
        assert!(!format!("{job:?}").contains("sk-secret"));
        // The database config never carries the key.
        let cfg = Config {
            db: "x".into(),
            login: None,
            llm: Some(job.llm()),
            cache: Default::default(),
        };
        assert!(!toml::to_string(&cfg).unwrap().contains("sk-secret"));
    }

    #[test]
    fn keychain_keys_stay_out_of_the_file_and_follow_the_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOGINS_FILE);
        // A file from before the keychain, with a key written in it.
        std::fs::write(
            &path,
            "[[login]]\nname = \"old\"\nprovider = \"anthropic\"\napi_key = \"sk-old\"\n",
        )
        .unwrap();
        let store = std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
        let mut l = Logins::load_from(&path).unwrap();
        l.keys = Keys::Memory(store.clone());
        l.migrate();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("sk-old") && text.contains("in_keychain = true"),
            "{text}"
        );
        assert_eq!(l.llm(l.find("old").unwrap()).key.as_deref(), Some("sk-old"));

        l.add(Login {
            api_key: "sk-new".into(),
            ..login("new", ProviderKind::Openrouter)
        })
        .unwrap();
        l.save().unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("sk-new"));
        assert_eq!(l.find("new").unwrap().key_source(), "stored");

        l.edit(
            "new",
            LoginChange {
                rename: Some("newer".into()),
                ..LoginChange::default()
            },
        )
        .unwrap();
        assert_eq!(
            store.lock().unwrap().get("newer").map(String::as_str),
            Some("sk-new")
        );
        assert!(!store.lock().unwrap().contains_key("new"));

        l.edit(
            "newer",
            LoginChange {
                api_key: Some(String::new()),
                ..LoginChange::default()
            },
        )
        .unwrap();
        assert!(!l.find("newer").unwrap().in_keychain);
        assert!(!store.lock().unwrap().contains_key("newer"));

        l.remove("old").unwrap();
        assert!(store.lock().unwrap().is_empty());
    }

    #[test]
    fn resolution_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Logins::load_from(&dir.path().join(LOGINS_FILE)).unwrap();
        assert!(resolve(None, &l).is_err());
        l.add(login("def", ProviderKind::Openrouter)).unwrap();
        l.add(login("mine", ProviderKind::Opencode)).unwrap();
        let mut cfg = Config {
            db: "x".into(),
            login: None,
            llm: None,
            cache: Default::default(),
        };
        let a = resolve(Some(&cfg), &l).unwrap();
        assert_eq!(
            (a.source, a.login.as_deref()),
            (Source::Default, Some("def"))
        );
        cfg.llm = Some(LlmConfig::defaults(ProviderKind::Openai));
        assert_eq!(resolve(Some(&cfg), &l).unwrap().source, Source::Config);
        cfg.login = Some("mine".into());
        let a = resolve(Some(&cfg), &l).unwrap();
        assert_eq!(a.llm.provider, ProviderKind::Opencode);
        cfg.login = Some("gone".into());
        assert!(resolve(Some(&cfg), &l).is_err());
    }
}
