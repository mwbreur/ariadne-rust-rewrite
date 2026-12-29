//! Persistent OpenAI-compatible provider profiles (`<home>/state/providers.json`)
//! so users can add and switch providers/models without editing `config.yaml`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::ModelConfig;

fn default_true() -> bool {
    true
}

/// Saved OpenAI-compatible provider profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    /// Literal API key or environment variable reference (`$VAR` or `${VAR}`).
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_true")]
    pub vision: bool,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub app_title: String,
}

impl ProviderProfile {
    /// Resolve `api_key`, expanding `$VAR` / `${VAR}` from the environment.
    pub fn resolve_api_key(&self) -> String {
        let trimmed = self.api_key.trim();
        if let Some(rest) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            return std::env::var(rest).unwrap_or_default();
        }
        if let Some(var) = trimmed.strip_prefix('$')
            && !var.is_empty()
            && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return std::env::var(var).unwrap_or_default();
        }
        trimmed.to_owned()
    }

    /// Safe display representation of `api_key` (never exposes literal secrets).
    pub fn masked_api_key(&self) -> String {
        let k = self.api_key.trim();
        if k.is_empty() {
            return "none".to_owned();
        }
        if k.starts_with('$') {
            return k.to_owned();
        }
        let chars: Vec<char> = k.chars().collect();
        if chars.len() <= 6 {
            return "***".to_owned();
        }
        let head: String = chars[..2].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    }

    /// Apply this profile onto a `ModelConfig` (preserving untouched defaults when fields are empty).
    pub fn apply_to_model_config(&self, cfg: &mut ModelConfig) {
        cfg.base_url = self.base_url.trim().trim_end_matches('/').to_owned();
        if !self.model.trim().is_empty() {
            cfg.name = self.model.trim().to_owned();
        }
        cfg.api_key = self.resolve_api_key();
        cfg.vision = self.vision;
        if !self.reasoning_effort.trim().is_empty() {
            cfg.reasoning_effort = self.reasoning_effort.trim().to_owned();
        }
        if !self.referer.trim().is_empty() {
            cfg.referer = self.referer.trim().to_owned();
        }
        if !self.app_title.trim().is_empty() {
            cfg.app_title = self.app_title.trim().to_owned();
        }
    }
}

/// Persistent store of saved provider profiles and the currently selected profile name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStore {
    /// Active profile name, or `None` to use `config.yaml` defaults.
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default)]
    pub providers: Vec<ProviderProfile>,
}

impl ProviderStore {
    /// Load `providers.json` if present; return empty store if missing.
    pub fn load_or_default(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str::<Self>(&text)
                .map_err(|e| format!("invalid providers.json ({}): {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("failed reading {}: {e}", path.display())),
        }
    }

    /// Atomically persist `providers.json` (with `0o600` permissions on Unix).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed serializing providers: {e}"))?;
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        std::fs::write(&tmp, body.as_bytes())
            .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("failed replacing {}: {e}", path.display()));
        }
        Ok(())
    }

    /// Validate and normalize a provider profile name (`[a-z0-9._-]`, 1..=48, not `"default"`).
    pub fn validate_name(name: &str) -> Result<String, String> {
        let norm = name.trim().to_ascii_lowercase();
        if norm.is_empty() || norm.len() > 48 {
            return Err("provider name must be 1..=48 characters".to_owned());
        }
        if norm == "default" {
            return Err("'default' is reserved for config.yaml".to_owned());
        }
        if !norm
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err("provider name may only contain letters, digits, '.', '_', '-'".to_owned());
        }
        Ok(norm)
    }

    /// Insert or update a saved provider profile.
    pub fn upsert(&mut self, mut profile: ProviderProfile) -> Result<(), String> {
        profile.name = Self::validate_name(&profile.name)?;
        let url = profile.base_url.trim().trim_end_matches('/').to_owned();
        if url.is_empty() {
            return Err("base_url is required".to_owned());
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("base_url must start with http:// or https://".to_owned());
        }
        if url.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("base_url contains control characters".to_owned());
        }
        if profile.api_key.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("api_key contains control characters".to_owned());
        }
        profile.base_url = url;
        profile.model = profile.model.trim().to_owned();
        profile.api_key = profile.api_key.trim().to_owned();

        if let Some(existing) = self
            .providers
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&profile.name))
        {
            *existing = profile;
        } else {
            self.providers.push(profile);
        }
        Ok(())
    }

    /// Remove a saved provider profile by name. Clears `active` if it matched.
    pub fn remove(&mut self, name: &str) -> bool {
        let needle = name.trim().to_ascii_lowercase();
        let before = self.providers.len();
        self.providers
            .retain(|p| p.name.to_ascii_lowercase() != needle);
        let removed = self.providers.len() < before;
        if removed
            && self
                .active
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&needle))
        {
            self.active = None;
        }
        removed
    }

    /// Select the active provider (`None` or `"default"` uses `config.yaml`).
    pub fn set_active(&mut self, name: Option<&str>) -> Result<(), String> {
        match name.map(str::trim) {
            None | Some("") | Some("default") => {
                self.active = None;
                Ok(())
            }
            Some(target) => {
                let Some(found) = self
                    .providers
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(target))
                else {
                    return Err(format!("unknown provider '{target}'"));
                };
                self.active = Some(found.name.clone());
                Ok(())
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&ProviderProfile> {
        self.providers
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
    }

    pub fn active_profile(&self) -> Option<&ProviderProfile> {
        let name = self.active.as_deref()?;
        self.get(name)
    }

    /// Update the active saved profile's default model name, if one is active.
    pub fn set_active_model(&mut self, model: &str) -> bool {
        let Some(name) = self.active.clone() else {
            return false;
        };
        if let Some(p) = self
            .providers
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&name))
        {
            p.model = model.trim().to_owned();
            true
        } else {
            false
        }
    }
}

/// Built-in presets for fast onboarding in the Add Provider form and CLI.
pub fn builtin_provider_presets() -> Vec<ProviderProfile> {
    vec![
        ProviderProfile {
            name: "limbo".to_owned(),
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            model: String::new(),
            api_key: String::new(),
            vision: true,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
        },
        ProviderProfile {
            name: "ollama".to_owned(),
            base_url: "http://127.0.0.1:11434/v1".to_owned(),
            model: String::new(),
            api_key: String::new(),
            vision: true,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
        },
        ProviderProfile {
            name: "lmstudio".to_owned(),
            base_url: "http://127.0.0.1:1234/v1".to_owned(),
            model: String::new(),
            api_key: String::new(),
            vision: true,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
        },
        ProviderProfile {
            name: "openrouter".to_owned(),
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            model: String::new(),
            api_key: "$OPENROUTER_API_KEY".to_owned(),
            vision: true,
            reasoning_effort: String::new(),
            referer: "https://github.com/ITERFORM/Ariadne".to_owned(),
            app_title: "Ariadne".to_owned(),
        },
        ProviderProfile {
            name: "openai".to_owned(),
            base_url: "https://api.openai.com/v1".to_owned(),
            model: String::new(),
            api_key: "$OPENAI_API_KEY".to_owned(),
            vision: true,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_store_crud_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "ariadne-providers-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("providers.json");

        let mut store = ProviderStore::load_or_default(&path).unwrap();
        assert!(store.active.is_none());
        assert!(store.providers.is_empty());

        store
            .upsert(ProviderProfile {
                name: "Local_Limbo".to_owned(),
                base_url: "http://127.0.0.1:8080/v1/".to_owned(),
                model: "qwen4".to_owned(),
                api_key: String::new(),
                vision: true,
                reasoning_effort: String::new(),
                referer: String::new(),
                app_title: String::new(),
            })
            .unwrap();
        store.set_active(Some("local_limbo")).unwrap();
        assert!(store.set_active_model("qwen4-35b"));
        store.save(&path).unwrap();

        let loaded = ProviderStore::load_or_default(&path).unwrap();
        assert_eq!(loaded.active.as_deref(), Some("local_limbo"));
        let p = loaded.active_profile().unwrap();
        assert_eq!(p.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(p.model, "qwen4-35b");

        let mut mcfg = ModelConfig::default();
        p.apply_to_model_config(&mut mcfg);
        assert_eq!(mcfg.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(mcfg.name, "qwen4-35b");

        let mut loaded = loaded;
        assert!(loaded.remove("local_limbo"));
        assert!(loaded.active.is_none());
        assert!(loaded.providers.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_names_urls_and_masks_keys() {
        assert!(ProviderStore::validate_name("default").is_err());
        assert!(ProviderStore::validate_name("bad name").is_err());
        assert_eq!(ProviderStore::validate_name("OpenRouter-1").unwrap(), "openrouter-1");

        let mut store = ProviderStore::default();
        assert!(
            store
                .upsert(ProviderProfile {
                    name: "bad".to_owned(),
                    base_url: "ftp://example.com".to_owned(),
                    model: String::new(),
                    api_key: String::new(),
                    vision: true,
                    reasoning_effort: String::new(),
                    referer: String::new(),
                    app_title: String::new(),
                })
                .is_err()
        );
        assert!(
            store
                .upsert(ProviderProfile {
                    name: "ctl".to_owned(),
                    base_url: "https://example.com/v1".to_owned(),
                    model: String::new(),
                    api_key: "sk-abc\n".to_owned(),
                    vision: true,
                    reasoning_effort: String::new(),
                    referer: String::new(),
                    app_title: String::new(),
                })
                .is_err()
        );

        let lit = ProviderProfile {
            name: "x".to_owned(),
            base_url: "https://example.com/v1".to_owned(),
            model: String::new(),
            api_key: "sk-1234567890abcd".to_owned(),
            vision: true,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
        };
        assert_eq!(lit.masked_api_key(), "sk…abcd");
        let env_ref = ProviderProfile {
            api_key: "$OPENROUTER_API_KEY".to_owned(),
            ..lit.clone()
        };
        assert_eq!(env_ref.masked_api_key(), "$OPENROUTER_API_KEY");
        let empty = ProviderProfile {
            api_key: String::new(),
            ..lit
        };
        assert_eq!(empty.masked_api_key(), "none");
    }
}
