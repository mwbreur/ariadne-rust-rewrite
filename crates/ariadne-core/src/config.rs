use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid YAML config: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub model: ModelConfig,
    pub agent: AgentConfig,
    pub desktop: DesktopConfig,
    pub memory: MemoryConfig,
    pub learn: LearnConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    pub base_url: String,
    pub name: String,
    pub api_key: String,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8088/v1".to_owned(),
            name: "ariadne".to_owned(),
            api_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub max_iterations: usize,
    pub retry: RetryConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 64,
            retry: RetryConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryConfig {
    pub attempts: usize,
    pub budget_ms: u64,
    pub retry_after_cap_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            attempts: 3,
            budget_ms: 60_000,
            retry_after_cap_ms: 30_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
    pub enabled: bool,
    pub socket_path: String,
    /// Optional TCP address (e.g. `127.0.0.1:19443`) for Windows/remote SSH-forwarded `desktopd`.
    pub tcp_addr: String,
    pub timeout_ms: u64,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socket_path: "~/.local/share/ariadne-desktop/run/desktop.sock".to_owned(),
            tcp_addr: String::new(),
            timeout_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub mazemaker_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnConfig {
    pub enabled: bool,
    pub shared: bool,
}

impl Default for LearnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shared: true,
        }
    }
}

impl Config {
    pub fn from_yaml_str(text: &str) -> Result<Self, ConfigError> {
        let cfg: Self = serde_yaml_ng::from_str(text)?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_yaml_str(&text)
    }

    /// Load `path` if it exists; return `Config::default()` if not found.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_yaml_str(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_yaml_with_defaults() {
        let cfg = Config::from_yaml_str(
            r#"
model:
  base_url: "http://127.0.0.1:9000/v1"
desktop:
  enabled: true
  tcp_addr: "127.0.0.1:19443"
"#,
        )
        .unwrap();
        assert_eq!(cfg.model.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(cfg.model.name, "ariadne");
        assert_eq!(cfg.agent.max_iterations, 64);
        assert!(cfg.desktop.enabled);
        assert_eq!(cfg.desktop.tcp_addr, "127.0.0.1:19443");
        assert!(cfg.learn.enabled && cfg.learn.shared);
    }

    #[test]
    fn parses_starter_example_config() {
        let text = include_str!("../../../examples/config.yaml");
        let cfg = Config::from_yaml_str(text).unwrap();
        assert_eq!(cfg.model.base_url, "http://127.0.0.1:8088/v1");
        assert_eq!(cfg.desktop.timeout_ms, 10_000);
    }
}
