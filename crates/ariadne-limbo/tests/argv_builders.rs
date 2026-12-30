#![cfg(unix)]
//! Wave 8 #32 Group C — argv-builder tables against temp-dir stack.conf fixtures: the dense KV
//! rule, the draft-mtp fallback spec for a missing draft file (the warn text itself is not
//! capturable under libtest's default capture — documented in that test), a3b budget and batch
//! defaults, strata interpreter choice, limbo ctx/LIMBO_ARGS handling and the router merge.
//! Fixtures live in temp homes and go through the real load_conf parser; nothing touches
//! ~/ariadne or ~/.daedalus, and no builder here spawns anything (argv[0] paths are never run).

mod common;

use ariadne_limbo::stack::Stack;
use ariadne_limbo::{router_argv, Args};
use common::TmpHome;

/// The value that follows `flag` in argv — panics with the argv when the flag is absent.
fn pair(argv: &[String], flag: &str) -> String {
    argv.iter()
        .position(|x| x == flag)
        .and_then(|i| argv.get(i + 1))
        .cloned()
        .unwrap_or_else(|| panic!("no {flag} in {argv:?}"))
}

/// The dense unified-KV pair, as one consecutive run.
fn has_kv_pair(argv: &[String]) -> bool {
    argv.windows(2).any(|w| w[0] == "-kvu" && w[1] == "--no-cache-idle-slots")
}

#[test]
fn kv_unified_rule_table() {
    let home = TmpHome::new("kv-rule");
    let s = Stack::new(&home.home);
    // -kvu --no-cache-idle-slots iff (MAIN_KV_POOL set && MAIN_SLOTS != 1) || MAIN_KV_UNIFIED.
    let cases: [(&[&str], bool); 5] = [
        (&[], false),                                            // nothing set
        (&["MAIN_KV_POOL=/tmp/zz-kv-pool"], false),              // pool, but slots default to 1
        (&["MAIN_KV_POOL=/tmp/zz-kv-pool", "MAIN_SLOTS=2"], true), // pool + multi-slot -> unified
        (&["MAIN_SLOTS=4"], false),                              // slots without a pool stay split
        (&["MAIN_KV_UNIFIED=1"], true),                          // explicit unified alone wins
    ];
    for (lines, want) in cases {
        let c = home.write_conf(lines);
        assert_eq!(has_kv_pair(&s.main_argv(&c, "m.gguf")), want, "conf {lines:?}");
    }
}

#[test]
fn draft_missing_falls_back_to_mtp_spec() {
    let home = TmpHome::new("draft-missing");
    let mut s = Stack::new(&home.home);
    // Unique names that exist nowhere: neither the HF cache walk nor the local fallback can hit.
    let c = home.write_conf(&[
        "MAIN_DRAFT_REPO=zz-org/zz-ghost-draft",
        "MAIN_DRAFT_FILE=zz-ghost-draft.gguf",
    ]);
    let argv = s.main_argv(&c, "m.gguf");
    assert_eq!(pair(&argv, "--spec-type"), "draft-mtp,ngram-mod", "the fallback spec");
    assert_eq!(pair(&argv, "--spec-draft-n-max"), "2");
    assert_eq!(pair(&argv, "--spec-ngram-mod-n-match"), "24");
    assert_eq!(pair(&argv, "--spec-ngram-mod-n-min"), "24");
    assert_eq!(pair(&argv, "--spec-ngram-mod-n-max"), "32");
    assert!(!argv.iter().any(|x| x == "--model-draft"), "no draft line without a draft file");
    // Documented gap: the warn itself ("DFlash2 draft model missing — run: ariadne limbo setup")
    // is a println through process stdout with no injectable sink. Under libtest's default capture
    // it is unobservable in-test — the harness intercepts std's writer above fd level, so dup/dup2
    // redirection sees nothing (verified empirically) — and Out has no test seam. The assertions
    // therefore cover the decision the warn guards: the fallback spec + absent --model-draft above.
    // The quiet channel still runs here: identical argv with out.quiet=true proves warn/dim are
    // print-only and never steer a builder decision.
    s.out.quiet = true;
    let quiet_argv = s.main_argv(&c, "m.gguf");
    assert_eq!(quiet_argv, argv, "quiet suppresses printing only — decisions unchanged");
}

#[test]
fn draft_present_rides_the_dflash_line() {
    let home = TmpHome::new("draft-present");
    let s = Stack::new(&home.home);
    // Hermetic fixture: model_path's local fallback lands at <home>/models/org--repo/file.
    let dir = home.paths.models().join("zz-org--zz-draft");
    std::fs::create_dir_all(&dir).expect("model dir");
    let draft = dir.join("zz-draft.gguf");
    std::fs::write(&draft, b"not really a gguf").expect("fake draft");
    let c = home.write_conf(&["MAIN_DRAFT_REPO=zz-org/zz-draft", "MAIN_DRAFT_FILE=zz-draft.gguf"]);
    let argv = s.main_argv(&c, "m.gguf");
    assert_eq!(pair(&argv, "--model-draft"), draft.to_string_lossy(), "the resolved draft path");
    assert_eq!(pair(&argv, "-ngld"), "99", "MAIN_NGL default layers for the draft");
    assert_eq!(pair(&argv, "--spec-type"), "draft-dflash,ngram-mod");
    assert_eq!(pair(&argv, "--spec-draft-n-max"), "2");
    assert_eq!(pair(&argv, "--spec-draft-n-min"), "0");
    // The default spec contains ngram-mod, so its tuning rides too.
    assert_eq!(pair(&argv, "--spec-ngram-mod-n-match"), "16");
    assert_eq!(pair(&argv, "--spec-ngram-mod-n-min"), "16");
    assert_eq!(pair(&argv, "--spec-ngram-mod-n-max"), "31");
    assert_eq!(pair(&argv, "-ctkd"), "q8_0");
    assert_eq!(pair(&argv, "-ctvd"), "q8_0");
}

#[test]
fn a3b_budget_and_batch_defaults() {
    let home = TmpHome::new("a3b-defaults");
    let s = Stack::new(&home.home);
    // Defaults with an empty conf: batch 2048, and a3b's budget differs from dense's -1.
    let c = home.write_conf(&[]);
    let argv = s.a3b_argv(&c, "m.gguf");
    assert_eq!(pair(&argv, "-b"), "2048", "A3B_BATCH default");
    assert_eq!(pair(&argv, "-ub"), "2048", "A3B_UBATCH default");
    assert_eq!(pair(&argv, "--reasoning-budget"), "12000", "MAIN_REASONING_BUDGET default");
    // Conf keys override both.
    let c2 = home.write_conf(&["A3B_BATCH=1024", "MAIN_REASONING_BUDGET=5000"]);
    let argv2 = s.a3b_argv(&c2, "m.gguf");
    assert_eq!(pair(&argv2, "-b"), "1024");
    assert_eq!(pair(&argv2, "--reasoning-budget"), "5000");
}

#[test]
fn strata_picks_venv_python_when_present() {
    let home = TmpHome::new("strata");
    let s = Stack::new(&home.home);
    // Fixture A: STRATA_DIR carrying a .venv/bin/python file — that interpreter leads the line.
    let a_dir = home.home.join("strata-a");
    std::fs::create_dir_all(a_dir.join(".venv/bin")).expect("venv dirs");
    std::fs::write(a_dir.join(".venv/bin/python"), b"").expect("fake venv python");
    let line = format!("STRATA_DIR={}", a_dir.display());
    let c = home.write_conf(&[line.as_str()]);
    let argv = s.strata_argv(&c, "cfg.json");
    let want: Vec<String> = vec![
        a_dir.join(".venv/bin/python").to_string_lossy().into_owned(),
        a_dir.join("serve/server.py").to_string_lossy().into_owned(),
        "--engine".into(),
        "strata".into(),
        "--config".into(),
        "cfg.json".into(),
        "--port".into(),
        "8080".into(), // MAIN_PORT default — a string in argv, nothing binds here
    ];
    assert_eq!(argv, want);
    // Fixture B: no venv anywhere, STRATA_DIR unset — the cfg's parent decides the base and a
    // bare python3 leads.
    // Component-wise joins: production derives the base via Path::parent(), which recombines with
    // native separators, so a fixture string keeping an internal '/' could never match on Windows.
    let b_dir = home.home.join("strata-b").join("sub");
    std::fs::create_dir_all(&b_dir).expect("cfg dir");
    let cfg = b_dir.join("cfg.json");
    let c2 = home.write_conf(&[]);
    let argv2 = s.strata_argv(&c2, &cfg.to_string_lossy());
    assert_eq!(argv2[0], "python3", "no .venv/bin/python -> bare python3");
    assert_eq!(argv2[1], b_dir.join("serve/server.py").to_string_lossy(), "base = cfg parent");
}

#[test]
fn limbo_argv_ctx_default_and_args_split() {
    let home = TmpHome::new("limbo-argv");
    let s = Stack::new(&home.home);
    // LIMBO_BIN pins argv[0] to a path under the temp home (never executed here).
    let bin = home.home.join("zz-limbo-serve");
    let line = format!("LIMBO_BIN={}", bin.display());
    let c = home.write_conf(&[line.as_str()]);
    let argv = s.limbo_argv(&c, "shared.gguf");
    assert_eq!(argv[0], bin.to_string_lossy());
    assert_eq!(pair(&argv, "-m"), "shared.gguf");
    assert_eq!(pair(&argv, "--ctx"), "65536", "LIMBO_CTX falls through MAIN_CTX to 65536");
    assert_eq!(pair(&argv, "--slots"), "2", "LIMBO_SLOTS default");
    assert_eq!(pair(&argv, "--kv"), "auto");
    // The ctx fallback chain: LIMBO_CTX wins over MAIN_CTX; MAIN_CTX alone feeds it.
    let c2 = home.write_conf(&[line.as_str(), "MAIN_CTX=16384"]);
    assert_eq!(pair(&s.limbo_argv(&c2, "shared.gguf"), "--ctx"), "16384");
    let c3 = home.write_conf(&[line.as_str(), "LIMBO_CTX=32768", "MAIN_CTX=16384"]);
    assert_eq!(pair(&s.limbo_argv(&c3, "shared.gguf"), "--ctx"), "32768");
    // LIMBO_ARGS rides on the end, whitespace-split like the C++ istringstream >> word.
    let c4 = home.write_conf(&[line.as_str(), "LIMBO_ARGS=--flash-attn on\t --no-mmap   -x"]);
    let argv4 = s.limbo_argv(&c4, "shared.gguf");
    assert_eq!(&argv4[argv4.len() - 4..], ["--flash-attn", "on", "--no-mmap", "-x"]);
}

#[test]
fn router_argv_merges_cli_over_conf() {
    let home = TmpHome::new("router");
    let conf_lines = ["LIMBO_MODELS_PRESET=conf-preset", "LIMBO_MODELS_MAX=7", "LIMBO_MODELS_AUTOLOAD=1"];
    let c = home.write_conf(&conf_lines);
    // CLI flags win over the conf keys.
    let mut a = Args::parse(&["status".to_string()], &home.home);
    a.models_preset = "cli-preset".into();
    a.models_max = "9".into();
    assert_eq!(
        router_argv(&a, &c),
        vec![
            "--models-preset".to_string(),
            "cli-preset".into(),
            "--models-max".into(),
            "9".into(),
            "--models-autoload".into() // conf key supplies it; CLI autoload is false
        ]
    );
    // Conf keys ride when the CLI left them empty.
    let a2 = Args::parse(&["status".to_string()], &home.home);
    assert_eq!(
        router_argv(&a2, &c),
        vec![
            "--models-preset".to_string(),
            "conf-preset".into(),
            "--models-max".into(),
            "7".into(),
            "--models-autoload".into()
        ]
    );
    // Empty everywhere: no flags at all — an empty preset omits --models-preset entirely.
    let c_empty = home.write_conf(&[]);
    assert!(router_argv(&a2, &c_empty).is_empty());
    // Autoload is an OR: the CLI flag alone rides too.
    let mut a3 = Args::parse(&["status".to_string()], &home.home);
    a3.models_autoload = true;
    assert_eq!(router_argv(&a3, &c_empty), vec!["--models-autoload".to_string()]);
}

