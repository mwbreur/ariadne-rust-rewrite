//! stack.conf: the local inference stack's knobs — a port of C++ src/limbo/stack_conf.cpp.
//!
//! Shell syntax because it predates this port and is read by hand, but parsed, never sourced:
//! running limbo must never execute whatever a conf file happens to contain. It lives in
//! the ariadne home; a conf the Python doctor left in ~/.daedalus is imported once, so a
//! machine's measured numbers survive the move.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The annotated default written on first use — byte-identical to the C++ kDefaultConf
/// (parity: tests compare against the same text).
pub const DEFAULT_CONF: &str = r#"# Ariadne's local inference stack: `ariadne limbo`. Paths are absolute; ~ and
# $HOME / $ARIADNE_HOME are expanded on load. Nothing here is executed.

# --- the llama.cpp fork -------------------------------------------------------
# Adaptive KV streaming keeps the KV cache in pinned host memory, which is what
# lets a 27B model hold a six-figure context on a 16 GB card.
LLAMA_DIR="$ARIADNE_HOME/llama.cpp-adaptive-kv-streaming"
LLAMA_REPO="https://github.com/RaymondHuang210129/llama.cpp-adaptive-kv-streaming"
LLAMA_BRANCH="feature/adaptive-kv-stream"

# --- main model (profile dense) -------------------------------------------------
# What a bare `ariadne limbo start` serves: dense (llama.cpp, fits the smallest
# box), a3b (the MoE below), strata (needs a Strata checkout) or limbo (limbo-engine's
# own server: main + sidekick on one K/V pool, MTP speculation; see below).
MAIN_REPO="ISTA-DASLab/Qwen3.8-27B-GSQ-RCO-GGUF"
MAIN_FILE="Qwen3.8-27B-GSQ-RCO-IQ3_XXS-mtp.gguf"
MAIN_PORT=8080
MAIN_HOST="127.0.0.1"
# One -kvu pool shared by every slot; MAIN_SLOT_CTX is each slot's own ceiling.
MAIN_PROFILE="dense"
MAIN_CTX=98304
MAIN_SLOT_CTX=57344
# Resident KV pool in VRAM, MiB; the rest streams from host memory. Empty drops
# block KV streaming. 1536 MiB holds ~60k tokens of the 27B resident.
MAIN_KV_POOL=1536
# Prompt cache in host RAM, MiB. It is swappable: too big pages instead of
# failing. 0 disables it, -1 is "no limit".
MAIN_CACHE_RAM=0
MAIN_NGL=99
MAIN_THREADS=8
# auto thinks unless a request sends reasoning_effort "none". -1 = no budget.
MAIN_REASONING="auto"
MAIN_REASONING_BUDGET=-1
MAIN_TEMP=1.0
MAIN_SEED=12071
# mlock keeps the weights out of swap; auto = plain mmap.
MAIN_LOAD_MODE="mlock"
# Per slot / across all slots; each hybrid checkpoint is ~157 MB.
MAIN_CTX_CHECKPOINTS=8
MAIN_CTX_CHECKPOINTS_TOTAL=6
# 1 = GGML_CUDA_ENABLE_UNIFIED_MEMORY: an oversized launch spills to host and
# pays on every decode step. The dense launch fits without it.
MAIN_CUDA_UNIFIED_MEMORY=0
# K is more sensitive than V: keep MAIN_CTK at q8_0 unless re-benchmarked.
MAIN_CTK="q8_0"
MAIN_CTV="q4_0"
# Slots. -kvu is added whenever MAIN_KV_POOL is set with more than one slot;
# slot 0 is the sidekick, slot 1 the main conversation. A fork build without
# multi-slot streaming refuses with "requires exactly one sequence (-np 1)":
# rebuild it with `ariadne limbo setup`.
MAIN_SLOTS=3
# Only for MAIN_SLOTS>1 with MAIN_KV_POOL empty.
MAIN_KV_UNIFIED=0

# --- speculative decoding (DFlash2) -----------------------------------------------
# A real second model. Empty REPO/FILE falls back to draft-mtp,ngram-mod.
# MAIN_DRAFT_FILE also takes a plain path. Q4_K_M is the floor for the drafter.
MAIN_DRAFT_REPO="Anbeeld/Qwen3.8-27B-DFlash2-GGUF"
MAIN_DRAFT_FILE="Qwen3.8-27B-DFlash2-Q6_K.gguf"
# The rollback buffer is slots x (1 + n-max) x ~150 MB: n-max 4 at 3 slots did not fit.
MAIN_DRAFT_N_MAX=2
MAIN_DRAFT_N_MIN=0
MAIN_SPEC_TYPE="draft-dflash,ngram-mod"
# ngram n-max stays under 32: a wider verify batch flips the kv-stream layout.
MAIN_NGRAM_N_MATCH=16
MAIN_NGRAM_N_MIN=16
MAIN_NGRAM_N_MAX=31
MAIN_DRAFT_CTK="q8_0"
MAIN_DRAFT_CTV="q8_0"

# --- vision ------------------------------------------------------------------------
# The projector is a separate GGUF in MAIN_REPO. MMPROJ overrides with an
# absolute path. Off by default: ~890 MB of VRAM most turns never use.
MAIN_MMPROJ_FILE="mmproj-Qwen3.8-27B-BF16.gguf"
MMPROJ=""
MAIN_VISION=0

# --- auxiliary model ----------------------------------------------------------------
# AUX_PORT == MAIN_PORT: aux is slot 0 of the main process, not its own server.
AUX_REPO="ISTA-DASLab/Qwen3.8-27B-GSQ-RCO-GGUF"
AUX_FILE="Qwen3.8-27B-GSQ-RCO-IQ3_XXS-mtp.gguf"
AUX_PORT=8080
AUX_HOST="127.0.0.1"
AUX_CTX=12096
AUX_THREADS=6
AUX_ENABLED=1

# --- vision endpoint ---------------------------------------------------------------
# Its own CPU-only server, for vision calls that must not queue behind a turn.
VIS_ENABLED=0
VIS_REPO=""
VIS_FILE=""
VIS_MMPROJ_FILE=""
VIS_PORT=8082
VIS_HOST="127.0.0.1"
VIS_CTX=16384
VIS_THREADS=4

# --- profile a3b --------------------------------------------------------------------
# `ariadne limbo start a3b`: a 35B-A3B MoE on MAIN_PORT. Empty REPO/FILE serves
# the AFE file. Small KV, no streaming; the lever is how many layers' experts stay
# in RAM. 16 GB card, UD-Q4_K_M: n-cpu-moe 20 -> pp 402 / tg 49 tok/s, 16 -> 465 / 53.
A3B_REPO="peculiar-ragdoll/Cyber-Tiel-Coder-35B-A3B-GGUF-MTP"
A3B_FILE="Cyber-Tiel-Coder-35B-A3B-MTP-UD-Q4_K_M.gguf"
A3B_ALIAS="cybertiel-coder-35b-a3b"
A3B_CTX=32768
A3B_N_CPU_MOE=18
# -ub 512 -> 604 tok/s prefill, 2048 -> 1365; 4096 does not fit. Decode unaffected.
A3B_BATCH=2048
A3B_UBATCH=2048

# --- profile strata ------------------------------------------------------------------
# `ariadne limbo start strata`: the coder MoE through a Strata checkout.
STRATA_DIR="$HOME/projects/strata-origin-upstream"
STRATA_CONFIG="strata-coder-iq1_m.json"

# --- profile limbo -------------------------------------------------------------------
# limbo-engine's GPU server (LIMBO_DIR, a clone of https://github.com/ITERFORM/Limbo; LIMBO_BIN names another binary), built by setup.
# One shared K/V pool for every slot: slot 1 the main conversation, slot 0 the prewarming
# sidekick. The model is MAIN_REPO/MAIN_FILE unless LIMBO_REPO/LIMBO_FILE name another;
# the context is MAIN_CTX unless LIMBO_CTX. LIMBO_KV auto: the most exact cache that fits;
# LIMBO_SPEC auto: the model's MTP block when it fits. LIMBO_ARGS: more server flags.
LIMBO_DIR="$HOME/projects/limbo-engine"
LIMBO_SLOTS=2
LIMBO_KV="auto"
LIMBO_SPEC="auto"
LIMBO_ARGS=""

# --- mazemaker AFE model --------------------------------------------------------------
# mazemaker's fact extraction calls an LLM on :8888. `ariadne limbo afe` serves
# it, only ever as the ONLY model on the card: it refuses beside main/aux/vis or
# above AFE_VRAM_BLOCK_MIB in use, and `start` refuses while it is up.
AFE_ENABLED=1
AFE_REPO="unsloth/Qwen3.6-35B-A3B-MTP-GGUF"
AFE_FILE="Qwen3.6-35B-A3B-UD-IQ3_XXS.gguf"
AFE_PORT=8888
AFE_CTX=16384
AFE_SLOTS=1
# Experts of the first N layers in RAM. N=18: 8965 MiB, ~2 GiB free beside the
# AFE window worker. N=12 (10.6 GiB) did not fit a real pass.
AFE_N_CPU_MOE=18
AFE_VRAM_BLOCK_MIB=10240
"#;

pub type Values = BTreeMap<String, String>;

fn trim(s: &str) -> &str {
    s.trim_matches([' ', '\t', '\r'])
}

fn env_or(name: &str, def: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => def.to_string(),
    }
}

pub fn home_dir() -> String {
    env_or("HOME", "")
}

/// $NAME and ${NAME}: `vars` first, then the environment; unknown names stay as written.
/// A leading ~ (alone or before '/') becomes $HOME.
pub fn expand(input: &str, vars: &Values) -> String {
    let mut s = input.to_string();
    if !s.is_empty() && s.starts_with('~') && (s.len() == 1 || s.as_bytes()[1] == b'/') {
        let rest = &s[1..];
        s = format!("{}{}", home_dir(), rest);
    }
    let b: Vec<char> = s.chars().collect();
    let n = b.len();
    let mut out = String::new();
    let mut i = 0usize;
    while i < n {
        if b[i] != '$' || i + 1 >= n {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let braced = b[j] == '{';
        if braced {
            j += 1;
        }
        let mut k = j;
        while k < n && (b[k].is_ascii_alphanumeric() || b[k] == '_') {
            k += 1;
        }
        if k == j || (braced && (k >= n || b[k] != '}')) {
            out.push('$');
            i += 1;
            continue;
        }
        let name: String = b[j..k].iter().collect();
        if let Some(v) = vars.get(&name) {
            out.push_str(v);
        } else if let Ok(env) = std::env::var(&name) {
            out.push_str(&env);
        } else {
            // Unknown: keep the token as written ($NAME or ${NAME}).
            out.extend(b[i..k + if braced { 1 } else { 0 }].iter().copied());
        }
        i = k - if braced { 0 } else { 1 };
        i += 1;
    }
    out
}

/// KEY=value lines: optional `export`, optional quotes, ~/$VAR expansion; a trailing #
/// comment on an unquoted value is dropped. An unknown $VAR stays as written.
pub fn parse_conf(text: &str, vars: &Values) -> Values {
    let mut values = Values::new();
    for raw in text.lines() {
        let line = trim(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // ^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$ — the line is already trimmed,
        // so \s* matches nothing; hand-parse instead of a regex engine.
        let mut rest = line;
        if let Some(after) = rest.strip_prefix("export") {
            // export must be followed by whitespace (the C++ regex demands \s+).
            let t = after.trim_start_matches([' ', '\t', '\r']);
            if t.len() == after.len() {
                continue; // "exportFOO=1" is not an assignment
            }
            rest = t;
        }
        let eq = match rest.find('=') {
            Some(p) => p,
            None => continue,
        };
        let name = &rest[..eq];
        if name.is_empty()
            || !(name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_')
            || !name.as_bytes()[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            continue;
        }
        let mut rhs: String = trim(&rest[eq + 1..]).to_string();
        if !rhs.is_empty() && (rhs.starts_with('"') || rhs.starts_with('\'')) {
            let q = rhs.as_bytes()[0];
            // C++ find(q, 1): the closing quote must sit after the opening one — search the tail.
            match rhs[1..].find(q as char) {
                Some(p) => rhs = rhs[1..p + 1].to_string(),
                None => rhs = rhs[1..].to_string(), // unterminated quote: take the rest
            }
        } else {
            let cut = rhs.find('#').unwrap_or(rhs.len());
            rhs = trim(&rhs[..cut]).to_string();
        }
        values.insert(name.to_string(), expand(&rhs, vars));
    }
    values
}

/// The parsed stack.conf. Empty counts as unset: a key written with no value takes the default.
#[derive(Debug, Clone, Default)]
pub struct StackConf {
    v: Values,
}

impl StackConf {
    pub fn new(v: Values) -> Self {
        Self { v }
    }

    pub fn values(&self) -> &Values {
        &self.v
    }

    pub fn str(&self, key: &str, def: &str) -> String {
        match self.v.get(key) {
            Some(s) if !s.is_empty() => s.clone(),
            _ => def.to_string(),
        }
    }

    /// strtol semantics: the whole (trimmed) value must parse, else the default.
    pub fn integer(&self, key: &str, def: i64) -> i64 {
        let s = self.str(key, "");
        if s.is_empty() {
            return def;
        }
        s.trim().parse::<i64>().unwrap_or(def)
    }

    pub fn flag(&self, key: &str, def: bool) -> bool {
        self.str(key, if def { "1" } else { "0" }) == "1"
    }

    pub fn llama_dir(&self) -> PathBuf {
        PathBuf::from(self.str(
            "LLAMA_DIR",
            &format!("{}/projects/llama.cpp-adaptive-kv-streaming", home_dir()),
        ))
    }

    pub fn server(&self) -> PathBuf {
        self.llama_dir().join("build/bin/llama-server")
    }

    /// limbo-engine's tree and its GPU server (the `limbo` profile); LIMBO_BIN overrides the binary.
    pub fn limbo_dir(&self) -> PathBuf {
        PathBuf::from(self.str("LIMBO_DIR", &format!("{}/projects/limbo-engine", home_dir())))
    }

    pub fn limbo_server(&self) -> PathBuf {
        let b = self.str("LIMBO_BIN", "");
        if b.is_empty() {
            self.limbo_dir().join("build/bin/tools/limbo_serve_gpu")
        } else {
            PathBuf::from(b)
        }
    }

    /// main 8080, aux 8081, vis 8082 unless the conf names a port.
    pub fn host_port(&self, name: &str) -> (String, i32) {
        let prefix = name.to_ascii_uppercase();
        let def = match name {
            "aux" => 8081,
            "vis" => 8082,
            _ => 8080,
        };
        (
            self.str(&format!("{}_HOST", prefix), "127.0.0.1"),
            self.integer(&format!("{}_PORT", prefix), def) as i32,
        )
    }

    pub fn enabled(&self, name: &str) -> bool {
        match name {
            "aux" => self.flag("AUX_ENABLED", true),
            "vis" => self.flag("VIS_ENABLED", false),
            _ => true,
        }
    }
}

/// Where everything lives, hung off the ariadne home.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
    pub fn conf(&self) -> PathBuf {
        self.home.join("stack.conf")
    }
    pub fn run(&self) -> PathBuf {
        self.home.join("run")
    }
    pub fn logs(&self) -> PathBuf {
        self.home.join("logs").join("stack")
    }
    pub fn slots(&self) -> PathBuf {
        self.home.join("slots")
    }
    /// Downloads without the hf CLI land here.
    pub fn models(&self) -> PathBuf {
        self.home.join("models")
    }
}

/// HF_HUB_CACHE, else HF_HOME/hub, else ~/.cache/huggingface/hub.
pub fn hf_hub_dir() -> PathBuf {
    if let Ok(c) = std::env::var("HF_HUB_CACHE")
        && !c.is_empty() {
            return PathBuf::from(c);
        }
    if let Ok(h) = std::env::var("HF_HOME")
        && !h.is_empty() {
            return PathBuf::from(h).join("hub");
        }
    PathBuf::from(home_dir()).join(".cache/huggingface/hub")
}

/// Where a download without the hf CLI lands: <models>/<org>--<name>/<file>. None when the
/// repo/file name an escape ("..", absolute, NUL) — those are refused.
pub fn local_model_file(repo: &str, file: &str, paths: &Paths) -> Option<PathBuf> {
    if repo.contains("..") || file.contains("..") || file.starts_with('/') || file.contains('\0') {
        return None;
    }
    let dir = repo.replace('/', "--");
    Some(paths.models().join(dir).join(file))
}

/// A GGUF on disk, or "": a plain path (/, ~, ./, or any absolute path — e.g. C:\... on Windows)
/// as is; else inside the HF cache (snapshot entries are symlinks into blobs/, so the walk follows
/// links), else under paths.models().
pub fn model_path(repo: &str, file: &str, paths: &Paths) -> String {
    if file.is_empty() {
        return String::new();
    }
    if file.starts_with('/') || file.starts_with('~') || file.starts_with("./")
        || Path::new(file).is_absolute()
    {
        let p = expand(file, &Values::new());
        return if Path::new(&p).is_file() { p } else { String::new() };
    }
    if repo.is_empty() {
        return String::new();
    }
    let dir = format!("models--{}", repo.replace('/', "--"));
    let root = hf_hub_dir().join(dir);
    if root.is_dir() {
        // Recursive walk following symlinks, skipping what we cannot read. A visited set keeps
        // a symlink cycle from looping forever (C++ relies on the filesystem iterator's ec).
        let mut seen = BTreeSet::new();
        if let Some(hit) = walk_for_file(&root, file, &mut seen) {
            return hit;
        }
    }
    match local_model_file(repo, file, paths) {
        Some(local) if local.is_file() => local.to_string_lossy().into_owned(),
        _ => String::new(),
    }
}

fn walk_for_file(root: &Path, file: &str, seen: &mut BTreeSet<PathBuf>) -> Option<String> {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if !seen.insert(canon) {
        return None; // symlink cycle: stop here
    }
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(_) => return None, // skip_permission_denied equivalent
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name_ok = entry.file_name() == file;
        // is_regular_file follows symlinks (snapshot entries point into blobs/).
        if name_ok && path.metadata().map(|m| m.is_file()).unwrap_or(false) {
            return Some(path.to_string_lossy().into_owned());
        }
        if path.metadata().map(|m| m.is_dir()).unwrap_or(false)
            && let Some(hit) = walk_for_file(&path, file, seen) {
                return Some(hit);
            }
    }
    None
}

/// Load stack.conf. Missing: import ~/.daedalus/stack.conf when that exists, else write the
/// default — unless `create` is false (read-only reports leave nothing behind). The second
/// element receives one line about an import or a fresh file.
pub fn load_conf(paths: &Paths, create: bool) -> (StackConf, Option<String>) {
    let mut vars = Values::new();
    vars.insert("ARIADNE_HOME".into(), paths.home.to_string_lossy().into_owned());
    let target = paths.conf();
    let mut note: Option<String> = None;
    if !target.exists() {
        let legacy = PathBuf::from(home_dir()).join(".daedalus").join("stack.conf");
        if !create {
            let old = read_file(&legacy);
            return (StackConf::new(parse_conf(old.as_deref().unwrap_or(DEFAULT_CONF), &vars)), None);
        }
        let old = read_file(&legacy);
        if let Some(old) = old
            && write_file(&target, &old) {
                note = Some(format!("stack.conf imported from {}", legacy.display()));
            }
        if note.is_none() && write_file(&target, DEFAULT_CONF) {
            note = Some("stack.conf created with defaults".into());
        }
    }
    if create {
        let _ = std::fs::create_dir_all(paths.run());
        let _ = std::fs::create_dir_all(paths.logs());
    }
    let text = read_file(&target);
    (StackConf::new(parse_conf(text.as_deref().unwrap_or(DEFAULT_CONF), &vars)), note)
}

fn read_file(p: &Path) -> Option<String> {
    std::fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn write_file(p: &Path, text: &str) -> bool {
    if let Some(parent) = p.parent()
        && std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    std::fs::write(p, text).is_ok()
}

/// atoi semantics: leading sign + digits, garbage stops the parse (0 when nothing parses).
fn atoi(s: &str) -> i64 {
    let t = s.trim();
    let bytes = t.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        neg = bytes[i] == b'-';
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return 0;
    }
    let v: i64 = t[start..i].parse().unwrap_or(0);
    if neg {
        -v
    } else {
        v
    }
}

/// Distinct (physical id, core id) pairs in /proc/cpuinfo text; `fallback` when it says nothing.
pub fn physical_cores(cpuinfo: &str, fallback: i64) -> i64 {
    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut per_pkg: BTreeMap<String, i64> = BTreeMap::new();
    let mut phys = String::new();
    let mut pkg = String::new();
    let value = |l: &str| -> String {
        match l.find(':') {
            Some(c) => trim(&l[c + 1..]).to_string(),
            None => String::new(),
        }
    };
    for line in cpuinfo.lines() {
        if line.starts_with("physical id") {
            phys = value(line);
            pkg = phys.clone();
        } else if line.starts_with("core id") {
            let core = value(line);
            if !phys.is_empty() {
                pairs.insert((phys.clone(), core));
            }
        } else if line.starts_with("cpu cores") && !pkg.is_empty() {
            per_pkg.insert(pkg.clone(), atoi(&value(line)));
        }
    }
    if !pairs.is_empty() {
        return pairs.len() as i64;
    }
    let sum: i64 = per_pkg.values().sum();
    if sum > 0 {
        sum
    } else if fallback > 0 {
        fallback
    } else {
        1
    }
}

/// main/aux/vis threads whose sum never passes the physical core count.
pub fn propose_threads(physical: i64) -> (i64, i64, i64) {
    if physical <= 0 {
        return (1, 1, 1);
    }
    let (mut m, a, v);
    if physical <= 4 {
        m = physical.max(2) - 2;
        m = m.max(2);
        a = 1;
        v = 1;
    } else if physical <= 8 {
        m = (physical - 4).max(2);
        a = if physical >= 6 { 2 } else { 1 };
        v = if physical >= 8 { 2 } else { 1 };
    } else {
        m = physical / 2;
        a = (physical / 4).max(2);
        v = (physical / 4).max(2);
    }
    while m + a + v > physical && m > 1 {
        m -= 1;
    }
    (m, a, v)
}

/// Rewrite MAIN/AUX/VIS_THREADS in place, keeping comments and order; append the missing ones.
/// True if the text moved. The rebuilt file always ends with a newline (C++ joins with "\n").
pub fn patch_threads(text: &mut String, main_t: i64, aux_t: i64, vis_t: i64) -> bool {
    // C++ keeps these in a std::map, so missing keys are appended in alphabetical order
    // (AUX, MAIN, VIS) — the port mirrors that iteration exactly.
    let wanted: [(&str, i64); 3] = [("AUX", aux_t), ("MAIN", main_t), ("VIS", vis_t)];
    let mut out: Vec<String> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut changed = false;
    for line in text.lines() {
        // ^(\s*)(MAIN|AUX|VIS)_THREADS\s*=\s*(\d+)\s*(#.*)?$ — hand-matched, leading ws kept.
        match match_threads_line(line) {
            Some((who, old, comment)) => {
                seen.insert(who);
                let want = wanted.iter().find(|(k, _)| *k == who).map(|(_, n)| *n).unwrap_or(0);
                if atoi(&old) == want {
                    out.push(line.to_string());
                    continue;
                }
                let ws: String = line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                let mut rebuilt = format!("{}{}_THREADS={}", ws, who, want);
                if let Some(c) = comment {
                    rebuilt.push_str("  ");
                    rebuilt.push_str(trim(c));
                }
                out.push(rebuilt);
                changed = true;
            }
            None => out.push(line.to_string()),
        }
    }
    for (who, n) in wanted {
        if !seen.contains(who) {
            out.push(format!("{}_THREADS={}", who, n));
            changed = true;
        }
    }
    if !changed {
        return false;
    }
    let mut joined = String::new();
    for l in &out {
        joined.push_str(l);
        joined.push('\n');
    }
    *text = joined;
    true
}

/// Returns (who, old value, trailing comment) for a *_THREADS assignment line.
fn match_threads_line(line: &str) -> Option<(&'static str, String, Option<&str>)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    let (who, tok_len): (&'static str, usize) = if line[i..].starts_with("MAIN_THREADS") {
        ("MAIN", "MAIN_THREADS".len())
    } else if line[i..].starts_with("AUX_THREADS") {
        ("AUX", "AUX_THREADS".len())
    } else if line[i..].starts_with("VIS_THREADS") {
        ("VIS", "VIS_THREADS".len())
    } else {
        return None;
    };
    // Skip the whole WHO_THREADS token, so only what follows it can be the "= value" the C++
    // regex requires — a lookalike (MAIN_THREADZ=8) dies at this boundary, not later.
    let after_who = &line[i + tok_len..];
    let mut j = 0;
    let ab = after_who.as_bytes();
    while j < ab.len() && (ab[j] == b' ' || ab[j] == b'\t' || ab[j] == b'\r') {
        j += 1;
    }
    if j >= ab.len() || ab[j] != b'=' {
        return None;
    }
    j += 1;
    while j < ab.len() && (ab[j] == b' ' || ab[j] == b'\t' || ab[j] == b'\r') {
        j += 1;
    }
    let start = j;
    while j < ab.len() && ab[j].is_ascii_digit() {
        j += 1;
    }
    if j == start {
        return None; // no digits: not a match
    }
    let old = after_who[start..j].to_string();
    let mut rest = &after_who[j..];
    let rb = rest.as_bytes();
    let mut k = 0;
    while k < rb.len() && (rb[k] == b' ' || rb[k] == b'\t' || rb[k] == b'\r') {
        k += 1;
    }
    rest = &rest[k..];
    let comment = if rest.is_empty() { None } else if rest.starts_with('#') { Some(rest) } else { None };
    // (\s*(#.*)?)$ — after the digits only whitespace and an optional #... may remain.
    if !rest.is_empty() && !rest.starts_with('#') {
        return None;
    }
    Some((who, old, comment))
}

// ---- GGUF header reading -------------------------------------------------------------

/// Bounded reader: every read is checked, so a truncated file ends the scan. Values are read
/// little-endian explicitly (the C++ reads host-endian, which is LE on every target this runs on).
struct Gguf<'a> {
    data: &'a [u8],
    pos: usize,
    ok: bool,
}

impl<'a> Gguf<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if !self.ok || self.pos + n > self.data.len() {
            self.ok = false;
            return None;
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }

    fn get_u8(&mut self) -> u8 {
        self.take(1).map(|s| s[0]).unwrap_or(0)
    }
    fn get_i8(&mut self) -> i8 {
        self.take(1).map(|s| s[0] as i8).unwrap_or(0)
    }
    fn get_u16(&mut self) -> u16 {
        self.take(2).map(|s| u16::from_le_bytes([s[0], s[1]])).unwrap_or(0)
    }
    fn get_i16(&mut self) -> i16 {
        self.take(2).map(|s| i16::from_le_bytes([s[0], s[1]])).unwrap_or(0)
    }
    fn get_u32(&mut self) -> u32 {
        self.take(4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .unwrap_or(0)
    }
    fn get_i32(&mut self) -> i32 {
        self.take(4)
            .map(|s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .unwrap_or(0)
    }
    fn get_f32(&mut self) -> f32 {
        self.take(4)
            .map(|s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .unwrap_or(0.0)
    }
    fn get_u64(&mut self) -> u64 {
        self.take(8).map(|s| {
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            u64::from_le_bytes(a)
        }).unwrap_or(0)
    }
    fn get_i64(&mut self) -> i64 {
        self.take(8).map(|s| {
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            i64::from_le_bytes(a)
        }).unwrap_or(0)
    }
    fn get_f64(&mut self) -> f64 {
        self.take(8).map(|s| {
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            f64::from_le_bytes(a)
        }).unwrap_or(0.0)
    }

    fn str(&mut self) -> String {
        let n = self.get_u64();
        if !self.ok || n > (1u64 << 24) {
            self.ok = false;
            return String::new();
        }
        match self.take(n as usize) {
            Some(s) => String::from_utf8_lossy(s).into_owned(),
            None => String::new(),
        }
    }

    /// The value as text for scalars; arrays and unknown types are skipped (or end the scan).
    fn value(&mut self, kind: u32, depth: u32) -> String {
        if depth > 8 {
            self.ok = false;
            return String::new();
        }
        match kind {
            0 => format!("{}", self.get_u8()),
            1 => format!("{}", self.get_i8()),
            2 => format!("{}", self.get_u16()),
            3 => format!("{}", self.get_i16()),
            4 => format!("{}", self.get_u32()),
            5 => format!("{}", self.get_i32()),
            // C++ std::to_string(float) prints six significant digits; Rust prints the shortest
            // round-trip form. Same number, different text — the only place the two differ.
            6 => format!("{}", self.get_f32()),
            7 => if self.get_u8() != 0 { "true".into() } else { "false".into() },
            8 => self.str(),
            9 => {
                let elem = self.get_u32();
                let count = self.get_u64();
                for _ in 0..count {
                    if !self.ok {
                        break;
                    }
                    self.value(elem, depth + 1);
                }
                String::new()
            }
            10 => format!("{}", self.get_u64()),
            11 => format!("{}", self.get_i64()),
            12 => format!("{}", self.get_f64()),
            _ => {
                self.ok = false;
                String::new()
            }
        }
    }
}

/// One scalar metadata value out of a GGUF header as text, or "" on any parse trouble.
pub fn gguf_value(path: &Path, key: &str) -> String {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return String::new(),
    };
    if data.len() < 4 || &data[..4] != b"GGUF" {
        return String::new();
    }
    let mut g = Gguf { data: &data, pos: 4, ok: true };
    let _version = g.get_u32(); // GGUF format version — not inspected
    let _tensor_count = g.get_u64();
    let n_kv = g.get_u64();
    for _ in 0..n_kv {
        if !g.ok {
            break;
        }
        let k = g.str();
        let kind = g.get_u32();
        let v = g.value(kind, 0);
        if g.ok && k == key {
            return v;
        }
    }
    String::new()
}

/// Human-readable file size: "953M", "1.5G" — "?" when the file cannot be stat'ed.
pub fn human_size(path: &Path) -> String {
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len() as f64,
        Err(_) => return "?".into(),
    };
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut size = size;
    for (u, unit) in UNITS.iter().enumerate() {
        if size < 1024.0 || u == 4 {
            return if u < 2 {
                format!("{:.0}{unit}", size)
            } else {
                format!("{:.1}{unit}", size)
            };
        }
        size /= 1024.0;
    }
    "?" .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_conf_is_the_parity_text() {
        // Spot-checks of the byte-exact port: structure, key coverage, and no stray escapes.
        assert!(DEFAULT_CONF.starts_with("# Ariadne's local inference stack"));
        assert!(DEFAULT_CONF.contains("MAIN_PORT=8080"));
        assert!(DEFAULT_CONF.contains("AFE_VRAM_BLOCK_MIB=10240"));
        assert!(DEFAULT_CONF.ends_with('\n'));
        for key in [
            "LLAMA_DIR=", "MAIN_REPO=", "MAIN_CTX=98304", "MAIN_KV_POOL=1536",
            "AUX_PORT=8080", "VIS_PORT=8082", "A3B_CTX=32768", "STRATA_CONFIG=",
            "LIMBO_SLOTS=2", "AFE_PORT=8888", "AFE_N_CPU_MOE=18",
        ] {
            assert!(DEFAULT_CONF.contains(key), "missing {}", key);
        }
    }

    #[test]
    fn parse_conf_quotes_comments_and_export() {
        let mut vars = Values::new();
        vars.insert("ARIADNE_HOME".into(), "/home/ari".into());
        let text = "\
# comment line
  # indented comment
MAIN_REPO=\"ISTA-DASLab/Qwen3.8-27B-GGUF\"
MAIN_PORT=8080  # trailing comment dropped
export MAIN_HOST='127.0.0.1'
LLAMA_DIR=\"$ARIADNE_HOME/llama.cpp\"
EMPTY=
BAD LINE WITH NO EQUALS
9INVALID=x
";
        let v = parse_conf(text, &vars);
        assert_eq!(v["MAIN_REPO"], "ISTA-DASLab/Qwen3.8-27B-GGUF");
        assert_eq!(v["MAIN_PORT"], "8080");
        assert_eq!(v["MAIN_HOST"], "127.0.0.1");
        assert_eq!(v["LLAMA_DIR"], "/home/ari/llama.cpp");
        assert_eq!(v["EMPTY"], "");
        assert!(!v.contains_key("BAD LINE WITH NO EQUALS"));
        assert!(!v.contains_key("9INVALID"));
    }

    #[test]
    fn parse_conf_unterminated_quote_takes_the_rest() {
        let v = parse_conf("A=\"unterminated", &Values::new());
        assert_eq!(v["A"], "unterminated");
    }

    #[test]
    fn expand_edge_cases() {
        let mut vars = Values::new();
        vars.insert("FOO".into(), "bar".into());
        // unknown var stays as written; braced too
        assert_eq!(expand("a$NOPE b", &vars), "a$NOPE b");
        assert_eq!(expand("${NOPE}", &vars), "${NOPE}");
        // $ at end of string, $ alone, empty braces stay literal
        assert_eq!(expand("x$", &vars), "x$");
        assert_eq!(expand("$", &vars), "$");
        assert_eq!(expand("${}", &vars), "${}");
        // adjacent vars
        assert_eq!(expand("$FOO$FOO", &vars), "barbar");
        assert_eq!(expand("${FOO}${FOO}", &vars), "barbar");
        // non-name after $ is literal
        assert_eq!(expand("$1x", &vars), "$1x");
        // ~ expansion uses $HOME
        assert!(expand("~/x", &vars).ends_with("/x"));
    }

    #[test]
    fn physical_cores_from_cpuinfo_fixtures() {
        // SMT pairs: four distinct (phys, core) pairs -> 4.
        let smt = "physical id : 0\ncore id : 0\ncpu cores : 2\nphysical id : 0\ncore id : 1\ncpu cores : 2\n\
                   physical id : 1\ncore id : 0\ncpu cores : 2\nphysical id : 1\ncore id : 1\ncpu cores : 2\n";
        assert_eq!(physical_cores(smt, 8), 4);
        // No pairs: sum of per-package cpu cores.
        let nopairs = "cpu cores : 8\ncpu cores : 8\n";
        // NOTE: no package seen -> per_pkg empty -> fallback. (C++ requires pkg non-empty.)
        assert_eq!(physical_cores(nopairs, 6), 6);
        // physical id present without core ids: pairs empty, but pkg set only via 'physical id'
        let pkgs = "physical id : 0\ncpu cores : 4\nphysical id : 1\ncpu cores : 4\n";
        assert_eq!(physical_cores(pkgs, 2), 8);
        // Nothing at all -> fallback, then 1.
        assert_eq!(physical_cores("garbage", 0), 1);
    }

    #[test]
    fn propose_threads_table() {
        // physical: (main, aux, vis) — sum never passes physical, m floored at 1.
        let table: [(i64, (i64, i64, i64)); 9] = [
            (0, (1, 1, 1)),
            (-3, (1, 1, 1)),
            (2, (1, 1, 1)),   // max(2, 0)=2; sum 4 > 2 -> m drops to 1, guard stops it
            (4, (2, 1, 1)),   // max(2,2)=2; sum 4 <= 4 keeps (2,1,1)
            (5, (2, 1, 1)),   // <=8 branch: max(2,5-4)=2; a=v=1 (p<6); 2+1+1=4 <= 5
            (6, (2, 2, 1)),   // max(2,2)=2; a=2 (>=6); sum 5 <= 6
            (8, (4, 2, 2)),   // max(2,4)=4; sum 8 <= 8
            (16, (8, 4, 4)),  // 16/2, max(2,4)
            (12, (6, 3, 3)),  // 12/2=6, max(2,3)=3; sum 12 <= 12
        ];
        for (p, want) in table {
            assert_eq!(propose_threads(p), want, "physical {}", p);
        }
    }

    #[test]
    fn patch_threads_preserves_comments_and_order() {
        let mut text = "# header comment\nMAIN_THREADS=8  # measured\nAUX_THREADS=6\nVIS_THREADS=4\nOTHER=x\n".to_string();
        assert!(patch_threads(&mut text, 10, 6, 5));
        assert_eq!(
            text,
            "# header comment\nMAIN_THREADS=10  # measured\nAUX_THREADS=6\nVIS_THREADS=5\nOTHER=x\n"
        );
        // Idempotent second call: no change.
        assert!(!patch_threads(&mut text, 10, 6, 5));
    }

    #[test]
    fn patch_threads_appends_missing_keys() {
        let mut text = "MAIN_THREADS=8\n".to_string();
        assert!(patch_threads(&mut text, 8, 4, 2));
        assert!(text.contains("AUX_THREADS=4"));
        assert!(text.contains("VIS_THREADS=2"));
        assert!(text.starts_with("MAIN_THREADS=8\n")); // order kept for existing lines
    }

    #[test]
    fn patch_threads_ignores_lookalikes() {
        let mut text = "MAIN_THREADZ=8\nEXTRA_MAIN_THREADS=4\n".to_string();
        // Neither line matches ^(\s*)(MAIN|AUX|VIS)_THREADS\s*=\s*(\d+)\s*(#.*)?$:
        // "MAIN_THREADZ" has a trailing Z, "EXTRA_MAIN_THREADS" is not anchored at MAIN.
        // Both stay verbatim — but no key was seen, so C++ appends the missing ones
        // (std::map order AUX, MAIN, VIS) and reports that the text moved.
        assert!(patch_threads(&mut text, 8, 4, 2));
        assert_eq!(
            text,
            "MAIN_THREADZ=8\nEXTRA_MAIN_THREADS=4\nAUX_THREADS=4\nMAIN_THREADS=8\nVIS_THREADS=2\n"
        );
    }

    #[test]
    fn gguf_value_on_handbuilt_header() {
        let dir = std::env::temp_dir().join(format!("limbo-gguf-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut buf: Vec<u8> = b"GGUF".to_vec();
        buf.extend_from_slice(&3u32.to_le_bytes()); // version u32 LE — exactly four bytes, like C++'s get_u32
        buf.extend_from_slice(&0u64.to_le_bytes()); // tensor count
        buf.extend_from_slice(&3u64.to_le_bytes()); // kv count
        let put_kv = |buf: &mut Vec<u8>, k: &str, kind: u32, val: &[u8]| {
            buf.extend_from_slice(&(k.len() as u64).to_le_bytes());
            buf.extend_from_slice(k.as_bytes());
            buf.extend_from_slice(&kind.to_le_bytes());
            buf.extend_from_slice(val);
        };
        // KV1: kind 8 is a string — GGUF strings carry a u64 length before their bytes (the C++
        // Gguf::str reads exactly that), so the value needs the same prefix its key has.
        buf.extend_from_slice(&("general.name".len() as u64).to_le_bytes());
        buf.extend_from_slice(b"general.name");
        buf.extend_from_slice(&8u32.to_le_bytes()); // kind: string
        let name = b"tiny-model";
        buf.extend_from_slice(&(name.len() as u64).to_le_bytes());
        buf.extend_from_slice(name);
        // array of u32 (kind 9): elem=4, count=2 — must be skipped without breaking the scan
        let k2 = b"general.";
        buf.extend_from_slice(&(k2.len() as u64).to_le_bytes()); // the real byte count, not a guess
        buf.extend_from_slice(k2);
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&4u32.to_le_bytes()); // elem type u32
        buf.extend_from_slice(&2u64.to_le_bytes()); // count
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        put_kv(&mut buf, "general.file_type", 4, &34u32.to_le_bytes()); // u32 -> "34"
        let p = dir.join("tiny.gguf");
        std::fs::write(&p, &buf).unwrap();
        assert_eq!(gguf_value(&p, "general.name"), "tiny-model");
        assert_eq!(gguf_value(&p, "general.file_type"), "34");
        assert_eq!(gguf_value(&p, "missing.key"), "");
        // Truncated file ends the scan honestly.
        let trunc = dir.join("trunc.gguf");
        std::fs::write(&trunc, &buf[..10]).unwrap();
        assert_eq!(gguf_value(&trunc, "general.name"), "");
        // Wrong magic.
        let bad = dir.join("bad.gguf");
        std::fs::write(&bad, b"NOPE").unwrap();
        assert_eq!(gguf_value(&bad, "general.name"), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_path_plain_and_local() {
        let dir = std::env::temp_dir().join(format!("limbo-modelpath-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        let paths = Paths::new(&dir);
        // Plain absolute path that exists.
        let f = dir.join("abs.gguf");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(model_path("", f.to_str().unwrap(), &paths), f.to_str().unwrap());
        // Missing plain path -> "".
        assert_eq!(model_path("", "/nonexistent/x.gguf", &paths), "");
        // Local models dir hit: <models>/<org>--<name>/<file>. A repo name no other test uses,
        // so a concurrently-set HF_HUB_CACHE (another test) cannot shadow it.
        // Component-wise joins on both sides: production joins models()/dir/file separately, and
        // a single join("models/org--…") would keep forward slashes in its string form on Windows.
        let local = dir.join("models").join("org--otherrepo").join("model.gguf");
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, b"x").unwrap();
        assert_eq!(model_path("org/otherrepo", "model.gguf", &paths), local.to_str().unwrap());
        // Escapes refused.
        assert!(local_model_file("../evil", "f", &paths).is_none());
        assert!(local_model_file("org", "/abs/f", &paths).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_path_walks_hf_cache_with_symlinks() {
        // The only test mutating HF_HUB_CACHE; other model_path tests use repo names it cannot
        // shadow, so parallel runs stay deterministic.
        let dir = std::env::temp_dir().join(format!("limbo-hfcache-{}", std::process::id()));
        let hub = dir.join("hub");
        let repo = format!("limbotest/zzz{}", std::process::id());
        let repo_dir = format!("models--limbotest--zzz{}", std::process::id());
        let snap = hub.join(&repo_dir).join("snapshots").join("abc123");
        let blobs = hub.join(&repo_dir).join("blobs");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::write(blobs.join("blobfile"), b"weights").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(blobs.join("blobfile"), snap.join("model.gguf")).unwrap();
        // Non-unix CI runners cannot create this symlink without privileges, so a plain file with
        // the same name takes its place — the HF-cache walk and visited-set logic still get
        // exercised; following symlinks is unix-only behaviour either way.
        #[cfg(not(unix))]
        std::fs::write(snap.join("model.gguf"), b"weights").unwrap();
        // SAFETY: edition 2024 marks set_var unsafe; this test is the only writer of
        // HF_HUB_CACHE in the crate and reads no other env-driven path concurrently.
        unsafe { std::env::set_var("HF_HUB_CACHE", &hub) };
        let paths = Paths::new(&dir);
        // The snapshot entry is a symlink into blobs/: the walk must follow it.
        assert_eq!(model_path(&repo, "model.gguf", &paths), snap.join("model.gguf").to_string_lossy());
        unsafe { std::env::remove_var("HF_HUB_CACHE") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn human_size_rounds_like_printf() {
        let dir = std::env::temp_dir().join(format!("limbo-hsize-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        // Sparse file: no 1 GB write, just the length.
        std::fs::File::create(&p).and_then(|f| f.set_len(953 * 1024 * 1024)).unwrap();
        assert_eq!(human_size(&p), "953.0M");
        std::fs::write(&p, vec![0u8; 512]).unwrap();
        assert_eq!(human_size(&p), "512B");
        assert_eq!(human_size(&dir.join("missing")), "?");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stack_conf_accessor_semantics() {
        let mut v = Values::new();
        v.insert("MAIN_PORT".into(), "9090".into());
        v.insert("EMPTY_KEY".into(), String::new());
        let c = StackConf::new(v);
        assert_eq!(c.integer("MAIN_PORT", 8080), 9090);
        assert_eq!(c.integer("EMPTY_KEY", 42), 42); // empty counts as unset
        assert_eq!(c.str("EMPTY_KEY", "d"), "d");
        // flag(key, def): a missing key takes the *default*, so def=false -> false, def=true -> true.
        assert!(!c.flag("AUX_ENABLED", false));
        assert!(c.flag("AUX_ENABLED", true));
        let mut v2 = Values::new();
        v2.insert("VIS_ENABLED".into(), "0".into());
        assert!(!StackConf::new(v2.clone()).enabled("vis"));
        assert!(StackConf::new(v2.clone()).enabled("main")); // anything else is enabled
        assert!(StackConf::new(v2).enabled("aux"));          // AUX_ENABLED missing -> default true
    }
}