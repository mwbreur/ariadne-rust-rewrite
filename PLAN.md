# Ariadne Rust Rewrite — Plan & Execution Contract

**Project:** `ariadne-rust-rewrite`  
**Binary:** `ariadne`  
**Target platforms:** Windows (x86_64) & Linux (x86_64) primary; macOS (aarch64) best-effort via separate workflow (`.github/workflows/macos.yml`)  
**Parity matrix:** [`docs/PARITY_MATRIX.md`](docs/PARITY_MATRIX.md) (evidence-based status vs `ITERFORM/Ariadne@RC-0.3.0`)  
**Upstream reference:** `ITERFORM/Ariadne` (C++20, `RC-0.3.0` / commit `aaf0d30`)  
**Desktop runtime contract:** `itsXactlY/ariadne-desktop` (`private/desktop`, `PLAN.md` & `docs/desktop/PROTOCOL.md`)

**Cross-project roadmap:** [docs/ECOSYSTEM_ROADMAP.md](docs/ECOSYSTEM_ROADMAP.md) — production-readiness programme for Ariadne, Limbo, Realtime Atlas and the MazeMaker integration boundary.

---

## 0. Mission

Rewrite the **host-side** Ariadne agent harness in idiomatic, safe Rust so that:

1. **Windows and Linux are first-class** from day one (no POSIX-only hacks, no `libcurl`/OpenSSL DLL headaches).
2. **Existing pods and daemons are reused unchanged** — we only build the host binary `ariadne` and its workspace crates.
3. **Memory, concurrency, and framing bugs are eliminated structurally** using Rust ownership, `Send`/`Sync`, `ArcSwap`, RAII `Drop`, and bounded framing parsers instead of hand-rolled C++ lock-free spinlocks.
4. **Build and test cycles stay fast** via an incremental Cargo workspace (seconds instead of 20–25 minute whole-target C++ rebuilds).

---

## 1. Non-Negotiable Boundaries

### 1.1 Reuse existing pods (do NOT rewrite them)

| Existing Component | Lives In | Role | Our Responsibility |
|---|---|---|---|
| `desktopd` pod (`ariadne-desktop`) | Rootless Podman (C++20, Xvfb, i3, XTEST, XShm, x11vnc) | Isolated Linux desktop | Implement `DesktopRuntimeClient` against `PROTOCOL.md` v1 |
| Inference engine (`strata` / `limbo` / OpenAI `/v1`) | Separate process/host | LLM serving | Speak OpenAI-compatible `/v1` HTTP/SSE |
| MazeMaker pod | Separate service/pod | Long-term memory & recall | HTTP/MCP client integration |
| MCP servers | External processes/URLs | Extended tools | Standard MCP client |

See [docs/PODS.md](docs/PODS.md) for connection defaults, socket paths, and invariants.

### 1.2 Concurrency & safety guidelines

Unlike the original C++20 repo's "no `std::mutex`" rule (which forced fragile hand-rolled spinlocks), Rust uses standard, idiomatic primitives:

- Prefer immutable snapshots (`arc_swap::ArcSwap`) on hot read paths (catalogue, config, overlay).
- Use `std::sync::Mutex` / `parking_lot::Mutex` or channels (`crossbeam` / `tokio::sync`) where serialization is actually needed — **no hand-rolled spinlocks**.
- Check frame/payload lengths **before allocating**, always.
- Never silently truncate protocol frames or ignore write/record errors.
- Avoid `unsafe` outside narrow OS interop crates (`windows-sys`, `libc`, `ratatui`/`crossterm`).

### 1.3 Single executable name

The shipped CLI/TUI executable is named **`ariadne`** (`crates/ariadne-tui` `[[bin]] name = "ariadne"`). All subsystems live in library crates inside this workspace so future entrypoints (headless agent, skills CLI, server) share 100% of the logic and tool schemas with zero duplication.

---

## 2. Workspace Architecture

```text
ariadne-rust-rewrite/
├── Cargo.toml
├── PLAN.md
├── README.md
├── CHANGELOG.md
├── docs/
│   └── PODS.md
├── crates/
│   ├── ariadne-core/      # Message model, tool calls, images, config, home paths, errors
│   ├── ariadne-desktop/   # desktopd v1 framing, envelopes, error codes, action states, client
│   ├── ariadne-agent/     # Agent loop, OpenAI /v1 SSE client, retry ladder, TapeWindow
│   ├── ariadne-tools/     # ToolRegistry, ToolGate, fs/patch/shell/vision/mcp/desktop tool factories
│   └── ariadne-tui/       # `ariadne` binary (ratatui + crossterm TUI, CLI flags, serve/gateway hooks)
└── examples/
    └── config.yaml
```

Planned future crates (added when their milestone begins):

- `ariadne-context` — epoch/prefix-stable context tape, watermarks, recall, MazeMaker client
- `ariadne-know` — BM25F, skill/memory catalogue, router (`rayon` parallel indexing)
- `ariadne-learn` — cross-platform file-locked journal (`fs4`), compaction, overlay
- `ariadne-net` — OpenAI-compatible `--serve` HTTP API (`axum`), device gateway, cron runner

---

## 3. Milestones

### Phase 0 — Foundation & Contracts *(current)*
- [x] Create Cargo workspace producing `ariadne` binary
- [x] Establish `PLAN.md`, `README.md`, `CHANGELOG.md`, `docs/PODS.md`
- [x] Port core wire types (`Message`, `ToolCall`, `ImageRef`, `collapse_system_messages`, `extract_tool_images`, `drop_image_parts`) in `ariadne-core`
- [x] Implement `desktopd` protocol v1 framing, envelopes, size limits, error codes, action states, and client trait in `ariadne-desktop`
- [x] Port `TapeWindow` and `parse_window_refusal` in `ariadne-agent`
- [x] Implement `ToolRegistry` seam + `desktop_*` schema definitions in `ariadne-tools`
- [x] Minimal runnable `ariadne` CLI (`--version`, `--help`, `status`, `desktop-ping`)

### Phase 1 — Core MVP (Target: 3–5 weeks)
- [x] YAML config loader (`examples/config.yaml` compatible with upstream `ITERFORM/Ariadne` schema: `display`, `logging`, `context`, `compression`, `tool_output`, `command_denylist`, plus aliases `agent.max_turns`, `agent.reasoning_effort`, `memory.turn_recall`, and top-level `mcp_servers`) + `--home` / `DD_HOME` resolution + env overrides (`DD_*`, `DESKTOPD_*`) + `~` expansion
- [x] OpenAI-compatible `/v1` streaming client (`reqwest` with `rustls`) + SSE accumulator + retry classification
- [x] Single `Agent::run` loop shared by TUI and headless mode
- [x] Core tools with Windows + Linux parity:
  - [x] `read_file`, `write_file`, `edit_file`, `list_dir`, `grep_files` (bounded, atomic temp+rename, unique-match edits)
  - [x] `apply_patch` (multi-file V4A patch format, all-or-nothing in-memory planning)
  - [x] `run_terminal` (secret env filtering, `sh`/`cmd`, timeouts, output caps, destructive-command guard, process-tree cleanup via `process_group`/`kill` and `taskkill /T /F`)
  - [x] Session persistence (`<home>/state/sessions/*.json`, `/sessions`, `/resume`, `--resume`, `ariadne sessions`)
  - [x] Automatic turn-start MazeMaker recall hook (`memory.auto_recall`)
  - [x] Generic config-driven Streamable HTTP MCP client (`mcp.servers` with `${VAR}` expansion, CTL header validation, `tools/list` auto-discovery)
  - [x] Subagent delegation (`delegate_task` bounded two-hop tree: batch ≤32 with stable ordering, `max_depth=2` ceiling, semaphore-bounded lanes, deadline/interrupt watchdog, tool gate inherited at every hop)
  - [x] `view_image` (`[[IMAGE ...]]` marker extraction, MIME sniff, 8 MiB cap, marker spoofing sanitization)
  - [x] `web_fetch` (SSRF-guarded with `IpAddr::to_canonical()`, no redirects, HTML-to-text)
  - [x] MazeMaker MCP client (`mazemaker_recall`, `mazemaker_remember`) with `/health` probe and CTL-safe `Mcp-Session-Id`
- [x] Interactive `ratatui` + `crossterm` TUI (syntax-highlighted Markdown, 4 skins via `Ctrl+L`, live `Inspector` sidebar via `Ctrl+B`, animated spinner, welcome card, tool summary cards, input history, `/copy`, `/save`, `/learn`, `/pin`, reasoning toggle, scrolling, interrupt, `/maze`, `/status`)
- [x] Built-in OpenAI-compatible `--serve <ADDR>` HTTP API (`/health`, `/v1/models`, `/v1/chat/completions` with `stream: true` SSE, constant-time Bearer auth)
- [x] `ariadne-learn`: cross-platform multi-instance safe shared ledger (`fs2` file locks, CRC32C-framed multi-segment journal rotation `seg-NNNNNNNN.jnl`, Bayesian-shrunk `Stats::priors()`, atomic `snapshot.json` compaction, torn-tail recovery, explicit `merge_into_main()` error propagation, live TUI/CLI stats & `ariadne learn compact`)
- [x] `ariadne-know`: BM25F local skills catalogue (`SKILL.md` frontmatter parser, prior-boosted `search_with_priors()` wired into `skills_search`, strict path-contained `view()`, `/skills` TUI command, `ariadne skills` CLI)
- [x] `ariadne-cron`: cross-platform `fs2`-locked atomic job store, schedule parser (`hourly`, `every:<secs>`, `daily:HH:MM`, `once:<unix>`), `cron_*` tools, live runner (`ariadne cron run` + 30s ticker in `--serve`), and `ariadne cron` CLI
- [x] `ariadne-gateway`: cross-platform `fs2`-locked device registry and pairing crate (CSPRNG tokens via `getrandom`, SHA-256 hash-only storage, constant-time token verification, overflow-safe timestamp skew check, `ariadne gateway` CLI)
- [x] TUI persistent prompt history (`<home>/state/history.txt`), `Tab` slash-command autocomplete, `/compact` manual tape compaction, and multi-line input (`Shift+Enter` / `Alt+Enter`)
- [x] Cross-platform GitHub Actions CI matrix (`ubuntu-latest` + `windows-latest`, no macOS)
- [x] Live `UnixSocketClient` (Linux) + `TcpProxyClient` (Windows & remote hosts) in `ariadne-desktop`
- [x] Executable `desktop_*` tool handlers (`ToolRegistry::execute`, JSON schemas, PNG binary channel → `[[IMAGE ...]]` marker)

### Phase 2 — Parity with C++ Ariadne (Target: 2.5–4 months)
- [x] `ariadne-agent`: prefix-stable epochs (`epoch()`), KV watermarks (`set_watermark_pct()`), runtime model hot-switch (`set_model()`), and MazeMaker pod auto-recall integration
- [x] `ariadne-tools`: MCP client (Streamable HTTP + header CTL sanitization + `tools/list`), `WebsitePolicy` (`web.allow_domains` / `web.deny_domains`), `ToolGate` (`tools.disabled` + `--read-only`), `delegate_task`
- [x] `ariadne-know`: BM25F skill/memory catalogue, triggers/tripwires (`route()`), prior-boosted `search_with_priors()`
- [x] `ariadne-learn`: multi-instance safe ledger using OS file locks (`fs2`), rotating CRC32C segments, atomic `snapshot.json`, explicit error propagation (fixing C++ `23b7bf6`'s ignored `record()` return value)
- [x] `ariadne-net` / `ariadne-tui`: `--serve` OpenAI-compatible endpoint with `ariadne-gateway` device token auth (constant-time, revocation-enforced), rotating `Logbook`, cron scheduler ticker, and TUI `/cron`, `/gateway`, `/model`, live Inspector telemetry

#### Cron parity limitations (not yet upstream-equivalent)

The Rust cron subsystem currently provides scheduling, CRUD, local output/session persistence, and per-job model/base-URL overrides. It is **not** a full port of the upstream scheduler pipeline. The remaining semantics are tracked in [the parity matrix](docs/PARITY_MATRIX.md):

- [ ] Provider selection (`job.provider`), smart routing, and credential-pool integration.
- [ ] Path-confined pre-run scripts with bounded runtime and process-tree cancellation.
- [ ] Skills injection and cron-specific prompt hint.
- [ ] `[SILENT]` output suppression.
- [ ] Non-blocking tick coordination and shared active-turn arbitration.
- [ ] Per-job watchdog / `cron.timeout_seconds`.
- [ ] Automated tests for duplicate ticks, active interactive turns, hung jobs, silent output, script confinement, and provider selection.

External Telegram/Discord/email delivery adapters remain intentionally excluded; cron outputs are stored locally.

### Phase 3 — Hardening & Tests (Target: 4–6 months)
- [x] Evidence-based upstream parity matrix ([`docs/PARITY_MATRIX.md`](docs/PARITY_MATRIX.md)) separating host-side rewrite scope from external pods & minor gaps
- [x] Behavioral, contract, protocol-fault, and persistence fault-injection parity tests (`crates/ariadne-tui/tests/parity.rs`)
- [x] Cross-platform CI matrix (`x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, plus separate `macos.yml`; `clippy -D warnings` and `cargo test` gate releases)
- [x] Multi-instance shared-ledger and cron concurrency soak tests
- [x] Live diagnostics (`ariadne doctor`, `ariadne logs [N]`) and `.gitattributes` LF/CRLF hygiene
- [x] `#[cfg(unix)]` `limbo` stack management (`crates/ariadne-limbo`, Wave 8a)
- [ ] Optional cron external platform delivery adapters (currently persists outputs + session rows locally)

### Phase 4 — Post-W19 `RC-0.3.0` Parity (Waves 9–11)
- [ ] **Wave 9 ([#62](https://github.com/mwbreur/ariadne-rust-rewrite/issues/62))**: Learn demotion/vocab fixes (`aaf0d30`), KV-preserving screenshot `image_window` in epoch rendering (`68c3752`), and disable `preserve_thinking` by default when MazeMaker is enabled (`660c59a`).
- [ ] **Wave 10 ([#63](https://github.com/mwbreur/ariadne-rust-rewrite/issues/63))**: `dd-...` session-key-first local persistence/resume and updated reasoning discipline without hard token cap (`ae07a23`).
- [ ] **Wave 11 ([#64](https://github.com/mwbreur/ariadne-rust-rewrite/issues/64))**: Desktop W20 17 precision tools (`43bbd5a`), calibrate-once delta-only desktop prompt discipline (`62b7b5a`), `<desktop-live>` turn perception & auto-observed GUI actions (`d7a86a3`), and atomic multi-step `desktop_act` with automatic `capture_id`/`revision` grounding (`9d90693`).
- [ ] **Parity Audit Backlog** ([`docs/RC_0.3.0_GAP_AUDIT.md`](docs/RC_0.3.0_GAP_AUDIT.md)): complete cron execution pipeline ([#59](https://github.com/mwbreur/ariadne-rust-rewrite/issues/59)), bounded two-hop and batch sub-agent delegation ([#60](https://github.com/mwbreur/ariadne-rust-rewrite/issues/60)), and live `/slots` & `/metrics` polling panel ([#61](https://github.com/mwbreur/ariadne-rust-rewrite/issues/61)).

---

## 4. Known Upstream Issues NOT to Carry Over

From the review of `ITERFORM/Ariadne@23b7bf6`:

1. **Ignored write failures in `Ledger::merge_into_main()`** — never delete `PENDING_MERGE` unless every replayed record returns `Ok`.
2. **Stale published stats in `Ledger::catch_up_locked()`** — always publish after adopting a newer snapshot even when `peer_recs == 0`.
3. **Reader-count / spinlock deadlocks (`warmth.cpp`)** — never use raw counter increments without RAII `Drop`, and never hand-roll spinlocks.
4. **Cached `getpid()` across `fork()` (`logbook.cpp`)** — use `tracing` / `std::process::id()` cleanly.
5. **Dead dangling-symlink branch (`fs_tools.cpp`)** — explicitly choose and document symlink policy per OS.
6. **IPv4-mapped IPv6 IMDS bypass (`url_safety.cpp`)** — normalize with `std::net::IpAddr::to_canonical()` before checking link-local/private ranges.

---

## 5. Desktop Protocol Invariants (`desktopd` v1)

Summary from `docs/desktop/PROTOCOL.md` (source of truth stays in `ariadne-desktop`):

1. 8-byte little-endian header: `metadata_length: u32`, `binary_length: u32`, followed by UTF-8 JSON metadata and optional binary payload.
2. Limits checked **before allocation**: metadata ≤ `1 MiB`, binary ≤ `8 MiB`, whole frame ≤ `8 + 1 MiB + 8 MiB`.
3. One request per connection; daemon closes after every response.
4. `protocol_version` must be `1` in both directions.
5. PNGs ride the binary channel only (on `desktop_snapshot`) — never base64-in-JSON.
6. Mutating actions return `REJECTED | DISPATCHED | EXECUTED | VERIFIED | FAILED | UNKNOWN` (`DISPATCHED` ≠ `VERIFIED`).
7. `desktop_click` and `desktop_scroll` require matching `capture_id` + `revision`; stale grounding returns `stale_session`.
