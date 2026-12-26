//! Cross-platform shell execution with secret environment filtering.

use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::ToolEntry;

/// Matches the expanded secret filter list from `ITERFORM/Ariadne@23b7bf6`.
pub fn is_secret_env_name(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    matches!(
        u.as_str(),
        "DD_API_KEY"
            | "API_KEY"
            | "TOKEN"
            | "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "GITHUB_PAT"
            | "GIT_ASKPASS"
            | "SSH_AUTH_SOCK"
            | "DATABASE_URL"
            | "PGPASS"
            | "PGPASSWORD"
            | "KUBECONFIG"
            | "DOCKER_AUTH_CONFIG"
            | "GOOGLE_APPLICATION_CREDENTIALS"
    ) || u.ends_with("_API_KEY")
        || u.ends_with("_TOKEN")
        || u.ends_with("_PRIVATE_KEY")
        || u.ends_with("_PAT")
        || u.contains("SECRET")
        || u.contains("PASSWORD")
        || u.contains("PASSWD")
        || u.contains("CREDENTIAL")
}

pub fn run_shell(cmd: &str) -> Result<Value, String> {
    if cmd.trim().is_empty() {
        return Err("command is required".to_owned());
    }

    #[cfg(windows)]
    let mut proc = {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    };
    #[cfg(not(windows))]
    let mut proc = {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };

    for (k, _) in std::env::vars() {
        if is_secret_env_name(&k) {
            proc.env_remove(k);
        }
    }

    let out = proc
        .output()
        .map_err(|e| format!("failed to spawn shell command: {e}"))?;
    Ok(json!({
        "exit_code": out.status.code().unwrap_or(-1),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    }))
}

pub fn shell_tool_entries() -> Vec<ToolEntry> {
    vec![ToolEntry {
        name: "run_terminal".to_owned(),
        toolset: "shell".to_owned(),
        description: "Run a shell command with secret environment variables stripped".to_owned(),
        handler: Some(Arc::new(|args: &Value| {
            let cmd = args
                .get("cmd")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'cmd'".to_owned())?;
            let res = run_shell(cmd)?;
            Ok(res.to_string())
        })),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_secret_env_names() {
        assert!(is_secret_env_name("OPENAI_API_KEY"));
        assert!(is_secret_env_name("aws_secret_access_key"));
        assert!(is_secret_env_name("MY_SERVICE_TOKEN"));
        assert!(is_secret_env_name("GOOGLE_APPLICATION_CREDENTIALS"));
        assert!(!is_secret_env_name("PATH"));
        assert!(!is_secret_env_name("HOME"));
    }

    #[test]
    fn runs_simple_echo() {
        let res = run_shell("echo ariadne-ok").unwrap();
        assert_eq!(res["exit_code"], 0);
        assert!(res["stdout"].as_str().unwrap().contains("ariadne-ok"));
    }
}
