use std::path::{Path, PathBuf};

/// Directory layout for an Ariadne runtime home (`--home` or `DD_HOME`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AriadneHome {
    root: PathBuf,
}

impl AriadneHome {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve from `DD_HOME`, falling back to `~/ariadne` (or `%USERPROFILE%\ariadne` on Windows).
    pub fn default_home() -> PathBuf {
        if let Some(val) = std::env::var_os("DD_HOME")
            && !val.is_empty()
        {
            return PathBuf::from(val);
        }
        #[cfg(windows)]
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile).join("ariadne");
        }
        #[cfg(not(windows))]
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("ariadne");
        }
        PathBuf::from("ariadne-home")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.yaml")
    }

    pub fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn learn(&self) -> PathBuf {
        self.root.join("learn")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn skills(&self) -> PathBuf {
        self.root.join("skills")
    }

    pub fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    pub fn sessions(&self) -> PathBuf {
        self.state().join("sessions")
    }

    pub fn providers_file(&self) -> PathBuf {
        self.state().join("providers.json")
    }

    pub fn cron(&self) -> PathBuf {
        self.root.join("cron")
    }

    pub fn gateway(&self) -> PathBuf {
        self.root.join("gateway")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_expected_subdirectories() {
        let h = AriadneHome::new("/opt/ariadne");
        assert_eq!(h.config_file(), PathBuf::from("/opt/ariadne/config.yaml"));
        assert_eq!(h.learn(), PathBuf::from("/opt/ariadne/learn"));
        assert_eq!(h.skills(), PathBuf::from("/opt/ariadne/skills"));
        assert_eq!(h.state(), PathBuf::from("/opt/ariadne/state"));
        assert_eq!(h.logs(), PathBuf::from("/opt/ariadne/logs"));
        assert_eq!(h.cache(), PathBuf::from("/opt/ariadne/cache"));
    }
}
