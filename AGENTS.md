# AGENTS.md — ariadne-rust-rewrite

Cross-platform instructions for coding agents working in `ariadne-rust-rewrite` (Rust rewrite of `ITERFORM/Ariadne@RC-0.3.0`, binary name: `ariadne`).

## Scope & Architecture
- **Target platforms:** Windows and Linux are primary; macOS builds live in a separate non-blocking workflow (`.github/workflows/macos.yml`).
- **Pod reuse boundary:** Do **not** rewrite or vendor `desktopd`, `ITERFORM/limbo`, or MazeMaker into this repository. Integrate with them over their existing sockets/HTTP/MCP endpoints.
- **Authority:** Verified live source code always beats this file or older notes. Keep volatile session history and task logs in MazeMaker, not here.
- **Workspace crates:**
  - `ariadne-core`: config schema (`config.yaml` + `DD_*` env overrides), paths (`AriadneHome`), session storage, logbook.
  - `ariadne-agent`: agent loop, prefix-stable context tape/epochs/watermarks, OpenAI-compatible SSE client + retries, secret redaction.
  - `ariadne-exec`: execution graph and tool contracts, capability-grant validation, conflict-aware scheduler, durable WAL/artifacts, commit-gate verifier, and Linux sandbox launcher primitives.
  - `ariadne-lab`: evolution laboratory for isolated candidate evaluation in Git worktrees, scoring, gated promotion, and rollback.
  - `ariadne-limbo`: native local inference stack manager for supervising model servers and routing configurations.
  - `ariadne-tools`: fs/edit/`apply_patch`, `run_terminal`, `web_fetch` (SSRF guard), `view_image`, MazeMaker + MCP clients.
  - `ariadne-desktop`: `desktopd` v1 wire client (Unix socket / TCP proxy).
  - `ariadne-learn`: `fs2`-locked CRC32C journal (`seg-*.jnl`) compatible with C++ v1 binary frames.
  - `ariadne-know`, `ariadne-cron`, `ariadne-gateway`: BM25F skills routing, cron runner, constant-time device pairing + nonce replay guard.
  - `ariadne-tui`: `ariadne` binary — `ratatui` TUI, headless CLI (`ask`), and `--serve` web dashboard.

## Required Checks (All Platforms)
Run from the repo root before opening or merging a PR:
```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin ariadne
```

## Platform & Parity Invariants
- **Config schema & paths:** Keep `config.yaml` aligned with upstream `ITERFORM/Ariadne`. Home directory is `%USERPROFILE%\ariadne` (Windows) or `~/ariadne` (Linux/macOS); override with `--home` or `DD_HOME`.
- **Windows clipboard:** Use native Win32 `CF_UNICODETEXT` without `U+FEFF` BOM and trim trailing `\r`/`\n` so copied commands execute cleanly in PowerShell.
- **Windows shell execution:** Keep `CREATE_NO_WINDOW` and the RAII UTF-8 temp `.cmd` script (`chcp 65001>nul`) in `ariadne-tools/src/shell.rs` so child tools never mutate a live `conhost.exe` console.
- **Windows TUI glyphs:** Prefer monochrome geometric glyphs supported in Consolas/Cascadia (`△`, `▸`, `◈`, `◆`, `◉`, `❐`) over emoji-presentation codepoints (`⚙`, `✎`, `⟁`, `❯`).
- **TUI performance:** Keep per-entry render caching (`CachedEntry`), O(viewport) slicing, `usize` scroll state, and dirty-driven redraws (no full-transcript rebuilds per keystroke or redraws on `MouseEventKind::Moved`).
- **Linux C++ interop:** Never break CRC32C replay of C++ v1 binary frames in `ariadne-learn`, and never overwrite an existing C++ `/home/michiel/ariadne/ariadne` binary during deployments.
- **`AGENTS.md` safety:** Global + repo-local loading stops at `.git` / user home, strips UTF-8 BOM, normalizes CRLF, enforces `agent.agents_md_max_bytes`, and treats repo `AGENTS.md` as lower trust than core safety/user instructions.

## Git, Release & Security Rules
- Work on a short-lived branch and open a PR into `main`; do not force-push `main`.
- Wait for both `ubuntu-latest` and `windows-latest` CI checks to pass before merging.
- Releases use annotated semver tags (`vX.Y.Z`) matching `[workspace.package].version` in `Cargo.toml` and an entry in `CHANGELOG.md`.
- Never commit API keys, tokens, SSH/VNC passwords, or private host credentials.
- Avoid killing or overwriting a user's running Desktop `ariadne.exe` unless explicitly asked.
- Dependency policy (issue #73, decided 2027-01-01): Dependabot runs **weekly** for `cargo` and `github-actions`, with minor/patch updates grouped and major-version bumps kept separate for individual review. GitHub Actions are referenced by moving major tags (`actions/checkout@v4`) — tag pinning is the recorded decision because SHA pinning adds a manual update burden a solo maintainer cannot reliably keep current; Dependabot's github-actions ecosystem keeps the tags fresh instead. Revisit SHA pinning after a supply-chain incident or if Dependabot noise becomes a problem.
- The scheduled `cargo audit` job (`.github/workflows/audit.yml`) is **notify-only**: it runs on schedule/dispatch, never on push/PR, so findings never block merges. Triage advisories manually.
