#![cfg(unix)]
//! Wave 8 #32 Group E — model resolution: profile_model / a3b_repo_file / mmproj / strata_config
//! answered as pure Strings (paths and fetch hints are RETURNED values, so every assertion is on
//! returned data — nothing here reads captured output). Layouts are temp-home local
//! models--org--name dirs plus one HF-cache-style snapshots/<sha> tree; the HF test is this
//! binary's only writer of HF_HUB_CACHE and the whole binary serializes on ENV_LOCK.

mod common;

use std::sync::Mutex;

use ariadne_limbo::stack::Stack;
use common::TmpHome;

/// hf_hub_dir() reads HF_HUB_CACHE/HF_HOME on every call, and one test below writes them — so
/// every test in this binary holds this lock. It is also the only writer of those vars in any
/// integration-test process of the crate (lib unit tests live in a different process).
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    // into_inner keeps the lock usable after an earlier test panicked while holding it.
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A quiet Stack over the temp home (resolution itself never prints; quiet is hygiene).
fn quiet_stack(tmp: &TmpHome) -> Stack {
    let mut s = Stack::new(&tmp.home);
    s.out.quiet = true;
    s
}

/// Create <home>/models/models--<repo-with-dashes>/<file> with content, return the file path.
fn local_model(tmp: &TmpHome, repo: &str, file: &str) -> String {
    let dir = tmp.paths.models().join(repo.replace('/', "--"));
    std::fs::create_dir_all(&dir).expect("model dir");
    let f = dir.join(file);
    std::fs::write(&f, b"weights").expect("model file");
    f.to_str().unwrap().to_string()
}

/// dense resolution: the local hit verbatim, "" + the setup fetch-hint when missing, and a plain
/// absolute path passed through. The hint is a RETURNED String ("ariadne limbo setup") — cmd_command
/// prints it, but the decision data itself needs no capture.
#[test]
fn dense_profile_model_local_hit_and_missing_hint() {
    let _lock = lock_env();
    let tmp = TmpHome::new("mr-dense");
    let s = quiet_stack(&tmp);
    let repo = format!("w8e-{}/repo", std::process::id());

    // Missing model: empty path, fetch hint returned for the caller to print.
    let c = tmp.write_conf(&[&format!("MAIN_REPO={repo}"), "MAIN_FILE=ghost.gguf"]);
    let (path, hint) = s.profile_model(&c, "dense");
    assert_eq!(path, "");
    assert_eq!(hint, "ariadne limbo setup");

    // Local hit: <models>/models--org--name/model.gguf resolves verbatim.
    let want = local_model(&tmp, &repo, "model.gguf");
    let c = tmp.write_conf(&[&format!("MAIN_REPO={repo}"), "MAIN_FILE=model.gguf"]);
    assert_eq!(s.profile_model(&c, "dense").0, want);

    // A plain absolute path that exists passes through; a missing one resolves to "".
    let abs = tmp.home.join("plain.gguf");
    std::fs::write(&abs, b"x").expect("plain model");
    let c = tmp.write_conf(&[&format!("MAIN_FILE={}", abs.to_str().unwrap())]);
    assert_eq!(s.profile_model(&c, "dense").0, abs.to_str().unwrap());
    let c = tmp.write_conf(&["MAIN_FILE=/nonexistent/plain.gguf"]);
    assert_eq!(s.profile_model(&c, "dense").0, "");
}

/// limbo resolution: LIMBO_REPO/LIMBO_FILE name another model, else the MAIN_* pair serves.
#[test]
fn limbo_profile_repo_fallback_and_overrides() {
    let _lock = lock_env();
    let tmp = TmpHome::new("mr-limbo");
    let s = quiet_stack(&tmp);
    let pid = std::process::id();
    let repo_main = format!("w8e-main-{pid}/repo");
    let repo_limbo = format!("w8e-limbo-{pid}/repo");
    let want_main = local_model(&tmp, &repo_main, "main.gguf");
    let want_limbo = local_model(&tmp, &repo_limbo, "limbo.gguf");

    // No LIMBO_* overrides: the limbo profile falls back to MAIN_REPO/MAIN_FILE.
    let c = tmp.write_conf(&[
        &format!("MAIN_REPO={repo_main}"),
        "MAIN_FILE=main.gguf",
    ]);
    assert_eq!(s.profile_model(&c, "limbo").0, want_main);

    // Overrides win for limbo only; dense keeps serving the MAIN_* pair.
    let c = tmp.write_conf(&[
        &format!("MAIN_REPO={repo_main}"),
        "MAIN_FILE=main.gguf",
        &format!("LIMBO_REPO={repo_limbo}"),
        "LIMBO_FILE=limbo.gguf",
    ]);
    assert_eq!(s.profile_model(&c, "limbo").0, want_limbo);
    assert_eq!(s.profile_model(&c, "dense").0, want_main);

    // Override naming a missing model: empty path + the same setup hint.
    let c = tmp.write_conf(&[
        &format!("MAIN_REPO={repo_main}"),
        "MAIN_FILE=main.gguf",
        &format!("LIMBO_REPO={repo_limbo}"),
        "LIMBO_FILE=nothing.gguf",
    ]);
    let (path, hint) = s.profile_model(&c, "limbo");
    assert_eq!(path, "");
    assert_eq!(hint, "ariadne limbo setup");
}

/// a3b: A3B_REPO/A3B_FILE name the pair; with neither set, the placeholder afe::get answers ""
/// (the AFE model-resolution gap belongs to another child — this stays compatible with it).
#[test]
fn a3b_repo_file_conf_keys_and_afe_fallback() {
    let _lock = lock_env();
    let tmp = TmpHome::new("mr-a3b");
    let s = quiet_stack(&tmp);

    // Nothing set anywhere: empty repo AND empty file (afe::get is the "" placeholder).
    let c = tmp.write_conf(&[]);
    assert_eq!(s.a3b_repo_file(&c), (String::new(), String::new()));
    let (path, hint) = s.profile_model(&c, "a3b");
    assert_eq!(path, "");
    assert_eq!(hint, "ariadne limbo setup");

    // Conf keys resolve through the local layout.
    let repo = format!("w8e-a3b-{}/repo", std::process::id());
    let want = local_model(&tmp, &repo, "a3b.gguf");
    let c = tmp.write_conf(&[
        &format!("A3B_REPO={repo}"),
        "A3B_FILE=a3b.gguf",
    ]);
    assert_eq!(s.a3b_repo_file(&c), (repo.clone(), "a3b.gguf".to_string()));
    assert_eq!(s.profile_model(&c, "a3b").0, want);

    // Keys naming a missing file: empty path, hint intact.
    let c = tmp.write_conf(&[
        &format!("A3B_REPO={repo}"),
        "A3B_FILE=ghost.gguf",
    ]);
    assert_eq!(s.profile_model(&c, "a3b").0, "");
}

/// mmproj: an absolute MMPROJ passes through; a bare name is retried through the MAIN_REPO
/// resolution; a slashed-but-missing override is returned verbatim (documented quirk — no retry
/// when the parent is non-empty); MAIN_MMPROJ_FILE resolves inside the main repo; else "".
#[test]
fn mmproj_override_and_named_resolution() {
    let _lock = lock_env();
    let tmp = TmpHome::new("mr-mmproj");
    let s = quiet_stack(&tmp);
    let pid = std::process::id();

    // Absolute MMPROJ that exists: verbatim.
    let proj = tmp.home.join("proj.gguf");
    std::fs::write(&proj, b"x").expect("mmproj file");
    let c = tmp.write_conf(&[&format!("MMPROJ={}", proj.to_str().unwrap())]);
    assert_eq!(s.mmproj(&c), proj.to_str().unwrap());

    // Bare MMPROJ retried through MAIN_REPO's local layout.
    let repo_v = format!("w8e-vis-{pid}/repo");
    let want_v = local_model(&tmp, &repo_v, "vis.gguf");
    let c = tmp.write_conf(&[
        &format!("MAIN_REPO={repo_v}"),
        "MMPROJ=vis.gguf",
    ]);
    assert_eq!(s.mmproj(&c), want_v);

    // Slashed but missing: no retry (parent non-empty) — returned verbatim.
    let c = tmp.write_conf(&["MMPROJ=sub/missing.gguf"]);
    assert_eq!(s.mmproj(&c), "sub/missing.gguf");

    // MAIN_MMPROJ_FILE resolves inside the main repo; unset and missing both give "".
    let repo_m = format!("w8e-mm-{pid}/repo");
    let want_m = local_model(&tmp, &repo_m, "mmproj.gguf");
    let c = tmp.write_conf(&[
        &format!("MAIN_REPO={repo_m}"),
        "MAIN_MMPROJ_FILE=mmproj.gguf",
    ]);
    assert_eq!(s.mmproj(&c), want_m);
    let c = tmp.write_conf(&[&format!("MAIN_REPO={repo_m}"), "MAIN_MMPROJ_FILE=ghost.gguf"]);
    assert_eq!(s.mmproj(&c), "");
    let c = tmp.write_conf(&[]);
    assert_eq!(s.mmproj(&c), "");
}

/// strata: STRATA_DIR + STRATA_CONFIG join (absolute config passes through, default name when
/// unset), and profile_model("strata") gates on the run config's "exe" key being executable.
#[test]
fn strata_config_join_and_profile_model_gate() {
    let _lock = lock_env();
    let tmp = TmpHome::new("mr-strata");
    let s = quiet_stack(&tmp);
    let base = tmp.home.join("strata-base");
    std::fs::create_dir_all(&base).expect("strata base");
    let how = format!(
        "check STRATA_DIR / STRATA_CONFIG in {}",
        tmp.paths.conf().display()
    );

    // Default config name joined onto STRATA_DIR.
    let c = tmp.write_conf(&[&format!("STRATA_DIR={}", base.to_str().unwrap())]);
    assert_eq!(
        s.strata_config(&c),
        base.join("strata-coder-iq1_m.json").to_str().unwrap()
    );

    // Named relative config joins; an absolute config passes through.
    let run = base.join("run.json");
    std::fs::write(&run, b"{}").expect("run config");
    let c = tmp.write_conf(&[
        &format!("STRATA_DIR={}", base.to_str().unwrap()),
        "STRATA_CONFIG=run.json",
    ]);
    assert_eq!(s.strata_config(&c), run.to_str().unwrap());
    let c = tmp.write_conf(&[
        &format!("STRATA_DIR={}", base.to_str().unwrap()),
        &format!("STRATA_CONFIG={}", run.to_str().unwrap()),
    ]);
    assert_eq!(s.strata_config(&c), run.to_str().unwrap());

    // Config missing on disk -> ("", how).
    let c = tmp.write_conf(&[
        &format!("STRATA_DIR={}", base.to_str().unwrap()),
        "STRATA_CONFIG=absent.json",
    ]);
    let (path, hint) = s.profile_model(&c, "strata");
    assert_eq!(path, "");
    assert_eq!(hint, how);

    // Config present but no "exe" key -> ("", how).
    let noexe = base.join("noexe.json");
    std::fs::write(&noexe, b"{\"engine\": \"strata\"}").expect("no-exe config");
    let c = tmp.write_conf(&[
        &format!("STRATA_DIR={}", base.to_str().unwrap()),
        "STRATA_CONFIG=noexe.json",
    ]);
    let (path, hint) = s.profile_model(&c, "strata");
    assert_eq!(path, "");
    assert_eq!(hint, how);

    // exe named but not executable -> ("", how).
    let badexe = base.join("badexe.json");
    std::fs::write(&badexe, b"{\"run\": {\"exe\": \"/nonexistent/engine\"}}").expect("bad-exe config");
    let c = tmp.write_conf(&[
        &format!("STRATA_DIR={}", base.to_str().unwrap()),
        "STRATA_CONFIG=badexe.json",
    ]);
    let (path, hint) = s.profile_model(&c, "strata");
    assert_eq!(path, "");
    assert_eq!(hint, how);

    // exe executable -> the config path IS the resolved model.
    // Use /bin/sh (POSIX-guaranteed on Linux and macOS; /bin/true is /usr/bin/true on macOS).
    let goodexe = base.join("goodexe.json");
    std::fs::write(&goodexe, b"{\"run\": {\"exe\": \"/bin/sh\"}}").expect("good-exe config");
    let c = tmp.write_conf(&[
        &format!("STRATA_DIR={}", base.to_str().unwrap()),
        "STRATA_CONFIG=goodexe.json",
    ]);
    assert_eq!(s.profile_model(&c, "strata"), (goodexe.to_str().unwrap().to_string(), how));
}

/// The HF-cache-style layout: models--org--name/snapshots/<sha>/<file> symlinked into blobs/ —
/// the walk must follow the link and hand back the snapshot path. This test is the binary's ONLY
/// writer of HF_HUB_CACHE (under ENV_LOCK), and it restores whatever was there before.
#[test]
fn hf_cache_snapshot_layout_resolves_through_symlink() {
    let _lock = lock_env();
    let tmp = TmpHome::new("mr-hf");
    let s = quiet_stack(&tmp);
    let hub = tmp.home.join("hub");
    let repo = format!("w8e-hf-{}/repo", std::process::id());
    let dir = format!("models--{}", repo.replace('/', "--"));
    let snap = hub.join(&dir).join("snapshots").join("a1b2c3d4ef01");
    let blobs = hub.join(&dir).join("blobs");
    std::fs::create_dir_all(&snap).expect("snapshot dir");
    std::fs::create_dir_all(&blobs).expect("blob dir");
    std::fs::write(blobs.join("blobfile"), b"weights").expect("blob");
    std::os::unix::fs::symlink(blobs.join("blobfile"), snap.join("model.gguf"))
        .expect("snapshot symlink");

    let prev = std::env::var("HF_HUB_CACHE").ok();
    // SAFETY: edition 2024 marks set_var/remove_var unsafe. ENV_LOCK serializes this whole
    // binary, and no other test process in the crate writes these vars. A panic before restore
    // would leak a value pointing at a dir no other pid-unique repo can match — later walks miss
    // and fall back to <home>/models, which TmpHome's drop has removed: still deterministic "".
    unsafe {
        std::env::set_var("HF_HUB_CACHE", &hub);
    }

    let c = tmp.write_conf(&[&format!("MAIN_REPO={repo}"), "MAIN_FILE=model.gguf"]);
    assert_eq!(
        s.profile_model(&c, "dense").0,
        snap.join("model.gguf").to_str().unwrap()
    );
    // The a3b pair resolves through the same cache tree.
    let c = tmp.write_conf(&[
        &format!("A3B_REPO={repo}"),
        "A3B_FILE=model.gguf",
    ]);
    assert_eq!(
        s.profile_model(&c, "a3b").0,
        snap.join("model.gguf").to_str().unwrap()
    );

    unsafe {
        match prev {
            Some(v) => std::env::set_var("HF_HUB_CACHE", v),
            None => std::env::remove_var("HF_HUB_CACHE"),
        }
    }
}