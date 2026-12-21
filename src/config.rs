//! Runtime configuration.
//! File: $UU_CONFIG, else $XDG_CONFIG_HOME/uuremote/config.json, else ~/.config/uuremote/config.json.
//! Environment variables override file values. Keep the file private (chmod 600).

use std::path::PathBuf;
use std::sync::OnceLock;

/// Returns the platform-appropriate base directory for `uuremote` config files.
pub fn base_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".config").into_os_string()))
    {
        return PathBuf::from(dir).join("uuremote");
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("uuremote")
}

pub fn path() -> PathBuf {
    if let Some(p) = std::env::var_os("UU_CONFIG") {
        return PathBuf::from(p);
    }
    base_dir().join("config.json")
}

pub fn read_fresh() -> Result<Option<serde_json::Value>, String> {
    let p = path();
    match std::fs::read(&p) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("invalid config {}: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read config {}: {e}", p.display())),
    }
}

pub fn file() -> Result<Option<&'static serde_json::Value>, String> {
    static FILE: OnceLock<Result<Option<serde_json::Value>, String>> = OnceLock::new();
    FILE.get_or_init(read_fresh)
        .as_ref()
        .map(|v| v.as_ref())
        .map_err(Clone::clone)
}

pub fn client_version() -> String {
    std::env::var("UU_CLIENT_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            file()
                .ok()
                .flatten()
                .and_then(|f| f.get("client_version"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "4.45.0.4318".into())
}

pub fn version_code() -> String {
    std::env::var("UU_VERSION_CODE")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            file()
                .ok()
                .flatten()
                .and_then(|f| f.get("version_code"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "4318".into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseUrlError {
    InvalidEnv,
    InvalidConfig,
    EnvNotUtf8,
    ConfigNotString,
    ConfigFile(String),
}

impl std::fmt::Display for BaseUrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidEnv => "UU_BASE_URL must be an http(s) URL with a host and no query or fragment",
            Self::InvalidConfig => "config base_url must be an http(s) URL with a host and no query or fragment",
            Self::EnvNotUtf8 => "UU_BASE_URL is not valid UTF-8",
            Self::ConfigNotString => "config base_url must be a string",
            Self::ConfigFile(e) => e,
        })
    }
}

impl From<BaseUrlError> for String {
    fn from(e: BaseUrlError) -> Self {
        e.to_string()
    }
}

fn parse_base_url(raw: &str, invalid: BaseUrlError) -> Result<Option<String>, BaseUrlError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let url = reqwest::Url::parse(raw).map_err(|_| invalid.clone())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid);
    }
    Ok(Some(url.as_str().trim_end_matches('/').to_owned()))
}

fn custom_base_url_from(
    env: Option<&std::ffi::OsStr>,
    cfg: Result<Option<&serde_json::Value>, String>,
) -> Result<Option<String>, BaseUrlError> {
    if let Some(env) = env {
        let env = env.to_str().ok_or(BaseUrlError::EnvNotUtf8)?;
        if let Some(url) = parse_base_url(env, BaseUrlError::InvalidEnv)? {
            return Ok(Some(url));
        }
    }
    match cfg.map_err(BaseUrlError::ConfigFile)?.and_then(|f| f.get("base_url")) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => parse_base_url(s, BaseUrlError::InvalidConfig),
        Some(_) => Err(BaseUrlError::ConfigNotString),
    }
}

pub fn custom_base_url() -> Result<Option<String>, BaseUrlError> {
    custom_base_url_from(std::env::var_os("UU_BASE_URL").as_deref(), file())
}

pub fn custom_base_url_in(file: Option<&serde_json::Value>) -> Result<Option<String>, BaseUrlError> {
    custom_base_url_from(std::env::var_os("UU_BASE_URL").as_deref(), Ok(file))
}
