#![cfg(unix)]
//! Wave 8 #32 Group F — shell_quote / is_flag_token / format_command: pure String-returning
//! seams (exposed for issue #32 exactly like watch_loop). Every assertion compares returned
//! Strings; no captured output is involved anywhere.

use ariadne_limbo::spawn::Launch;
use ariadne_limbo::stack::{format_command, is_flag_token, shell_quote};

/// The safe charset ^[A-Za-z0-9@%+=:,./_-]+$ passes through unquoted — note '-' IS safe, so
/// flag-shaped tokens are not forced into quotes here.
#[test]
fn safe_charset_left_unquoted() {
    for s in [
        "llama-server",
        "/home/x/models--org--name/model.gguf",
        "a@b%c+d=e:f,g.h/i_j-k",
        "-temperature",
        "Z9",
        "...",
        "0",
    ] {
        assert_eq!(shell_quote(s), s, "{s} is in the safe charset and must pass through");
    }
}

/// Everything else is single-quote wrapped; an embedded ' becomes '"'"' (close, escaped quote,
/// reopen). Empty string quotes to '' — it is never "safe".
#[test]
fn unsafe_tokens_single_quoted_with_quote_escaping() {
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("my model.gguf"), "'my model.gguf'");
    // The quote-switching idiom: close ', emit "'", reopen ' — the C++ shell escape.
    assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
    assert_eq!(shell_quote("a\nb"), "'a\nb'", "newlines stay literal inside the quotes");
    assert_eq!(shell_quote("echo $HOME"), "'echo $HOME'");
    assert_eq!(shell_quote("café.gguf"), "'café.gguf'", "non-ASCII is not in the safe charset");
}

/// ^--?[a-z]: a dash (optionally doubled) then a LOWERCASE letter. "-1" is a value, "-A"/"--3"
/// are not flags, "---x" is not — faithful to the C++ regex's quirk.
#[test]
fn flag_token_shape() {
    for t in ["-x", "-m", "--model", "--port", "-temperature"] {
        assert!(is_flag_token(t), "{t} should read as a flag token");
    }
    for t in ["", "abc", "-1", "--3", "-A", "--", "---x", "/usr/bin/llama-server"] {
        assert!(!is_flag_token(t), "{t} should not read as a flag token");
    }
}

/// An empty argv formats to the empty string: nothing to launch, nothing to print.
#[test]
fn empty_launch_formats_to_empty_string() {
    let l = Launch::default();
    assert_eq!(format_command(&l), "");
    let l = Launch {
        model: "unused".to_string(),
        ..Launch::default()
    };
    assert_eq!(format_command(&l), "");
}

/// The full shape: env KEY=VALUE prefix on the first line, one option per line joined with
/// " \\", option and its value kept together; a lone argv ends with a bare newline.
#[test]
fn launch_line_options_per_line_with_env_prefix() {
    let l = Launch {
        model: "/m/model.gguf".to_string(),
        argv: vec![
            "llama-server".to_string(),
            "-m".to_string(),
            "/m/model.gguf".to_string(),
            "--port".to_string(),
            "8081".to_string(),
        ],
        env: vec![("GGML_CUDA_ENABLE_UNIFIED_MEMORY".to_string(), "1".to_string())],
        cwd: String::new(),
    };
    assert_eq!(
        format_command(&l),
        "GGML_CUDA_ENABLE_UNIFIED_MEMORY=1 llama-server \\\n  -m /m/model.gguf \\\n  --port 8081\n"
    );

    let solo = Launch {
        argv: vec!["llama-server".to_string()],
        ..Launch::default()
    };
    assert_eq!(format_command(&solo), "llama-server\n");
}

/// Values that look like flags stay attached to their own option (the next token being a flag
/// means the current option takes no value); "-1" is NOT a flag, so it becomes the value.
#[test]
fn flag_like_values_stay_attached_or_take_values() {
    let l = Launch {
        argv: vec!["srv".into(), "--model".into(), "--fast".into()],
        ..Launch::default()
    };
    assert_eq!(format_command(&l), "srv \\\n  --model \\\n  --fast\n");

    let l = Launch {
        argv: vec!["srv".into(), "--port".into(), "-1".into()],
        ..Launch::default()
    };
    assert_eq!(format_command(&l), "srv \\\n  --port -1\n");
}

/// Env prefix order follows the Vec (deterministic), values are quoted when unsafe, and an
/// unsafe argv[0] is quoted on the first line.
#[test]
fn env_prefix_ordering_and_quoting() {
    let l = Launch {
        argv: vec!["/opt/my dir/srv".into(), "--port".into(), "1".into()],
        env: vec![("A".into(), "1".into()), ("B".into(), "two words".into())],
        ..Launch::default()
    };
    assert_eq!(
        format_command(&l),
        "A=1 B='two words' '/opt/my dir/srv' \\\n  --port 1\n"
    );
}