//! Workspace discovery, `.tud/config.toml`, credentials and database naming.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cache::CacheConfig;

pub const TUD_DIR: &str = ".tud";
pub const CONFIG_FILE: &str = "config.toml";
pub const SYSTEM_OVERRIDE: &str = "system.md";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    Anthropic,
    /// Any OpenAI-compatible chat completions endpoint (Ollama, llama.cpp, OpenAI, ...).
    Openai,
    /// OpenCode's hosted models, through their OpenAI-compatible endpoint.
    Opencode,
    /// OpenRouter, through its OpenAI-compatible endpoint.
    Openrouter,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 4] = [
        ProviderKind::Anthropic,
        ProviderKind::Openai,
        ProviderKind::Opencode,
        ProviderKind::Openrouter,
    ];

    /// The name used in config files and on the command line.
    pub fn key(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::Openai => "openai",
            ProviderKind::Opencode => "opencode",
            ProviderKind::Openrouter => "openrouter",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "Anthropic (Claude)",
            ProviderKind::Openai => "OpenAI-compatible (Ollama, llama.cpp, OpenAI, ...)",
            ProviderKind::Opencode => "OpenCode",
            ProviderKind::Openrouter => "OpenRouter",
        }
    }

    /// Hosted providers fail without a key; local OpenAI-compatible servers usually need none.
    pub fn requires_key(self) -> bool {
        self != ProviderKind::Openai
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    pub provider: ProviderKind,
    pub model: String,
    pub base_url: String,
    /// Name of the environment variable holding the API key (not the key itself).
    pub api_key_env: String,
    pub max_tokens: u32,
    pub max_turns: u32,
    /// Anthropic `output_config.effort` (low | medium | high | xhigh | max).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Anthropic server-side refusal fallbacks (`fallbacks: "default"`).
    #[serde(default)]
    pub fallbacks: bool,
    /// A key stored with a login; never written to the database's config.
    #[serde(skip)]
    pub key: Option<String>,
}

impl LlmConfig {
    pub fn defaults(provider: ProviderKind) -> Self {
        match provider {
            ProviderKind::Anthropic => LlmConfig {
                provider,
                model: "claude-opus-5-5".into(),
                base_url: "https://api.anthropic.com".into(),
                api_key_env: "ANTHROPIC_API_KEY".into(),
                max_tokens: 16000,
                max_turns: 40,
                effort: Some("medium".into()),
                fallbacks: true,
                key: None,
            },
            ProviderKind::Openai => LlmConfig {
                provider,
                model: "qwen3".into(),
                base_url: "http://localhost:11434/v1".into(),
                api_key_env: "OPENAI_API_KEY".into(),
                max_tokens: 8000,
                max_turns: 40,
                effort: None,
                fallbacks: false,
                key: None,
            },
            ProviderKind::Opencode => LlmConfig {
                provider,
                model: "claude-opus-5-5".into(),
                base_url: "https://opencode.ai/inference/openai/v1".into(),
                api_key_env: "OPENCODE_API_KEY".into(),
                max_tokens: 16000,
                max_turns: 40,
                effort: None,
                fallbacks: false,
                key: None,
            },
            ProviderKind::Openrouter => LlmConfig {
                provider,
                model: "anthropic/claude-opus-5.5".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                api_key_env: "OPENROUTER_API_KEY".into(),
                max_tokens: 16000,
                max_turns: 40,
                effort: None,
                fallbacks: false,
                key: None,
            },
        }
    }

    /// The login's stored key, else the environment, else `~/.tud/credentials.toml`.
    pub fn api_key(&self) -> Option<String> {
        if let Some(k) = &self.key {
            return Some(k.clone());
        }
        if let Ok(v) = std::env::var(&self.api_key_env)
            && !v.is_empty()
        {
            return Some(v);
        }
        let path = home_tud_dir()?.join("credentials.toml");
        let text = std::fs::read_to_string(path).ok()?;
        let creds: HashMap<String, String> = toml::from_str(&text).ok()?;
        creds.get(&self.api_key_env).cloned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Database file name, relative to the workspace root.
    pub db: String,
    /// The model login this database uses (see `tud cli logins`); wins over `llm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// A model configured for this database alone. Without it or `login`, the default login is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<LlmConfig>,
    /// Reusing the model's earlier work; see `cache.rs`.
    #[serde(default, skip_serializing_if = "CacheConfig::is_default")]
    pub cache: CacheConfig,
}

/// A directory containing `.tud/config.toml` and the database file.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub config: Config,
}

impl Workspace {
    /// Walks up from `start` looking for `.tud/config.toml`, like git does for `.git`.
    pub fn discover(start: &Path) -> Result<Workspace> {
        let mut dir = Some(start);
        while let Some(d) = dir {
            let cfg = d.join(TUD_DIR).join(CONFIG_FILE);
            if cfg.is_file() {
                return Workspace::load(d);
            }
            dir = d.parent();
        }
        bail!("no TUD database found here or in any parent directory (run `tud init` first)")
    }

    pub fn load(root: &Path) -> Result<Workspace> {
        let path = root.join(TUD_DIR).join(CONFIG_FILE);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(Workspace {
            root: root.to_path_buf(),
            config,
        })
    }

    pub fn create(root: &Path, config: Config) -> Result<Workspace> {
        let dir = root.join(TUD_DIR);
        if dir.join(CONFIG_FILE).exists() {
            bail!("a TUD database already exists in {}", root.display());
        }
        std::fs::create_dir_all(dir.join("snapshots"))?;
        std::fs::write(dir.join(".gitignore"), "snapshots/\n")?;
        let ws = Workspace {
            root: root.to_path_buf(),
            config,
        };
        ws.save()?;
        Ok(ws)
    }

    pub fn save(&self) -> Result<()> {
        let path = self.root.join(TUD_DIR).join(CONFIG_FILE);
        std::fs::write(&path, toml::to_string_pretty(&self.config)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join(&self.config.db)
    }

    pub fn snapshot_dir(&self) -> PathBuf {
        self.root.join(TUD_DIR).join("snapshots")
    }

    pub fn system_override(&self) -> PathBuf {
        self.root.join(SYSTEM_OVERRIDE)
    }
}

/// `~/.tud`, where per-user files (logins, credentials) live. `TUD_HOME` overrides it.
pub fn home_tud_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TUD_HOME").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    directories::BaseDirs::new().map(|b| b.home_dir().join(TUD_DIR))
}

/// Where the compile models are kept, beside the logins: `~/.tud/compile.toml`.
pub const COMPILE_FILE: &str = "compile.toml";

/// The models compilations (`prepare`, under `tud serve --root`) run on: the one every
/// compilation starts with, and the one a second attempt may ask for. They are model ids of
/// the server's provider; the file holds no keys. Other commands use the login or `--model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileModels {
    pub model: String,
    /// None: no failover; a request for one is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover: Option<String>,
}

impl CompileModels {
    /// A fresh install's (Anthropic): Haiku, failing over to Sonnet.
    pub fn defaults() -> CompileModels {
        CompileModels {
            model: "claude-haiku-5-5".into(),
            failover: Some("claude-sonnet-5-5".into()),
        }
    }

    /// From what a person typed: trimmed, and an empty or `none` failover is no failover.
    pub fn from_input(model: &str, failover: &str) -> Result<CompileModels> {
        let failover = failover.trim();
        let c = CompileModels {
            model: model.trim().to_string(),
            failover: (!failover.is_empty() && !failover.eq_ignore_ascii_case("none"))
                .then(|| failover.to_string()),
        };
        c.check()?;
        Ok(c)
    }

    pub fn check(&self) -> Result<()> {
        if self.model.trim().is_empty() {
            bail!("the compile model can't be empty");
        }
        match &self.failover {
            Some(f) if f.trim().is_empty() => {
                bail!("the failover model can't be empty (none: no failover)")
            }
            Some(f) if f.trim() == self.model.trim() => {
                bail!("the failover model must differ from the compile model (none: no failover)")
            }
            _ => Ok(()),
        }
    }

    /// `~/.tud/compile.toml` (`TUD_HOME` moves it).
    pub fn default_path() -> Option<PathBuf> {
        home_tud_dir().map(|d| d.join(COMPILE_FILE))
    }

    /// The models in `path`; None if there is no such file.
    pub fn load(path: &Path) -> Result<Option<CompileModels>> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let c: CompileModels =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        c.check()
            .with_context(|| format!("in {}", path.display()))?;
        Ok(Some(c))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.check()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }
}

const STOPWORDS: &[&str] = &[
    "this", "that", "is", "a", "an", "the", "of", "for", "with", "and", "or", "to", "in", "on",
    "my", "our", "database", "db", "data", "etc", "it", "be", "will", "about", "from", "some",
];

/// Derives a short name like `CRM-ERP-hrume` from the init description.
///
/// Acronyms (all-caps words) win; otherwise the first two significant words are used.
pub fn generate_name(description: &str) -> String {
    let words: Vec<&str> = description
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let acronyms: Vec<String> = words
        .iter()
        .filter(|w| {
            w.len() >= 2
                && w.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        })
        .take(3)
        .map(|w| w.to_string())
        .collect();
    let parts = if !acronyms.is_empty() {
        acronyms
    } else {
        words
            .iter()
            .filter(|w| w.len() > 2 && !STOPWORDS.contains(&w.to_lowercase().as_str()))
            .take(2)
            .map(|w| {
                let mut c = w.chars();
                let first = c.next().unwrap().to_uppercase().to_string();
                first + &c.as_str().to_lowercase()
            })
            .collect()
    };
    let stem = if parts.is_empty() {
        "tud".to_string()
    } else {
        parts.join("-")
    };
    format!("{stem}-{}", random_suffix(5))
}

fn random_suffix(len: usize) -> String {
    let mut out = String::with_capacity(len);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    let mut x = hasher.finish();
    for _ in 0..len {
        out.push((b'a' + (x % 26) as u8) as char);
        x /= 26;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_prefers_acronyms() {
        let n = generate_name("This is a CRM/ERP database with employees, customers, orders");
        assert!(n.starts_with("CRM-ERP-"), "{n}");
        assert_eq!(n.len(), "CRM-ERP-".len() + 5);
    }

    #[test]
    fn name_falls_back_to_words() {
        let n = generate_name("my recipe collection and shopping lists");
        assert!(n.starts_with("Recipe-Collection-"), "{n}");
    }

    #[test]
    fn name_without_description() {
        assert!(generate_name("").starts_with("tud-"));
    }

    #[test]
    fn hosted_gateway_defaults() {
        let oc = LlmConfig::defaults(ProviderKind::Opencode);
        assert_eq!(oc.api_key_env, "OPENCODE_API_KEY");
        assert!(oc.base_url.starts_with("https://opencode.ai/"));
        let or = LlmConfig::defaults(ProviderKind::Openrouter);
        assert_eq!(or.model, "anthropic/claude-opus-5.5");
        assert!(ProviderKind::Openrouter.requires_key());
        assert!(!ProviderKind::Openai.requires_key());
        let text = toml::to_string(&Config {
            db: "x".into(),
            login: None,
            llm: Some(or),
            cache: Default::default(),
        })
        .unwrap();
        assert!(text.contains("provider = \"openrouter\""), "{text}");
    }

    #[test]
    fn workspace_roundtrip_and_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            db: "x.sqlite".into(),
            login: Some("work".into()),
            llm: Some(LlmConfig::defaults(ProviderKind::Anthropic)),
            cache: Default::default(),
        };
        Workspace::create(dir.path(), cfg).unwrap();
        let sub = dir.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let ws = Workspace::discover(&sub).unwrap();
        assert_eq!(ws.config.db, "x.sqlite");
        assert_eq!(ws.config.llm.as_ref().unwrap().model, "claude-opus-5-5");
        assert_eq!(ws.config.login.as_deref(), Some("work"));
        assert!(Workspace::create(dir.path(), ws.config.clone()).is_err());
    }

    #[test]
    fn compile_models_round_trip_and_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("home").join(COMPILE_FILE);
        assert_eq!(CompileModels::load(&path).unwrap(), None);
        CompileModels::defaults().save(&path).unwrap();
        assert_eq!(
            CompileModels::load(&path).unwrap(),
            Some(CompileModels::defaults())
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("model = \"claude-haiku-5-5\""), "{text}");
        assert!(text.contains("failover = \"claude-sonnet-5-5\""), "{text}");

        let none = CompileModels::from_input(" m1 ", "none").unwrap();
        assert_eq!(
            (none.model.as_str(), none.failover.as_deref()),
            ("m1", None)
        );
        none.save(&path).unwrap();
        assert_eq!(CompileModels::load(&path).unwrap(), Some(none));
        assert!(CompileModels::from_input("", "x").is_err());
        assert!(CompileModels::from_input("m1", "m1").is_err());
        // Beside the logins.
        if let Some(p) = CompileModels::default_path() {
            assert!(
                p.ends_with(Path::new(TUD_DIR).join(COMPILE_FILE)) || p.ends_with(COMPILE_FILE)
            );
        }

        std::fs::write(&path, "model = \"a\"\nfailover = \"a\"\n").unwrap();
        assert!(CompileModels::load(&path).is_err());
        std::fs::write(&path, "model = \"a\"\nprovider = \"x\"\n").unwrap();
        assert!(CompileModels::load(&path).is_err());
    }
}
