//! Model logins: a named provider, key and model, kept per user in `~/.tud/logins.toml`.
//!
//! A database uses the login its config names, else its own `[llm]` table, else the default
//! login. Keys stored here never reach a database's config or any command's output.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Config, LlmConfig, ProviderKind, home_tud_dir};

pub const LOGINS_FILE: &str = "logins.toml";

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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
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
            .field("api_key_env", &self.api_key_env)
            .finish()
    }
}

impl Login {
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
        key_source(&self.llm())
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
}

impl Logins {
    pub fn load() -> Result<Logins> {
        let dir = home_tud_dir().context("can't find the home directory (set TUD_HOME)")?;
        Logins::load_from(&dir.join(LOGINS_FILE))
    }

    /// Loads `path`, or an empty set if it doesn't exist yet.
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

    fn find_mut(&mut self, name: &str) -> Result<&mut Login> {
        match self.logins.iter_mut().find(|l| l.name == name) {
            Some(l) => Ok(l),
            None => bail!("no login named {name:?}"),
        }
    }

    pub fn is_default(&self, name: &str) -> bool {
        self.default.as_deref() == Some(name)
    }

    /// Adds a login. The first one becomes the default.
    pub fn add(&mut self, login: Login) -> Result<()> {
        check_name(&login.name)?;
        if self.get(&login.name).is_some() {
            bail!("a login named {:?} already exists", login.name);
        }
        if self.logins.is_empty() {
            self.default = Some(login.name.clone());
        }
        self.logins.push(login);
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
        let login = self.find_mut(name)?;
        if let Some(v) = change.model {
            login.model = v;
        }
        if let Some(v) = change.base_url {
            login.base_url = v;
        }
        if let Some(v) = change.api_key {
            login.api_key = v;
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
        Ok(())
    }

    /// Removes a login. If it was the default, the first remaining one takes over.
    pub fn remove(&mut self, name: &str) -> Result<Login> {
        self.find(name)?;
        let idx = self.logins.iter().position(|l| l.name == name).unwrap();
        let removed = self.logins.remove(idx);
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
            llm: login.llm(),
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
            llm: login.llm(),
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
        };
        assert!(!toml::to_string(&cfg).unwrap().contains("sk-secret"));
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
