# Changelog

All notable changes to `ariadne-rust-rewrite` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.8.3] - 2027-01-02

### Added
- **Mazemaker-themed Web Mission Control UI (#129)**: redesigned `crates/ariadne-tui/src/dashboard.html` to match the Mazemaker docs palette (obsidian `#0a0a0d`, `#13131a` cards, `#18181f` code blocks, `#23232b` hairlines, violet/ember/teal accents, glowing rotated diamond mark) with a Dark/Light toggle persisted in `localStorage`, sidebar workspace views, live `/health` version badge, toast notifications, `Esc` modal close, Tools/Logbook filters, and `/api/learn/report` wiring.
- **SSE `metrics` & `window_adjusted` events (#129)**: forwarded `AgentEvent::Metrics` and `AgentEvent::WindowAdjusted` over the web dashboard SSE stream.

### Security & Fixed (#128 / #130)
- **Serve & gateway hardening**: added `ServeConfig` (`serve.api_key`) / `DD_SERVE_KEY`, non-loopback bind auth refusal, off-loopback cleartext `403`, authenticated `GET /health/detailed`, RAII-guarded `409 Conflict` busy guard, and scoped gateway pairing (`chat`, `memory`, `tools`, `admin`) with per-route `403 insufficient_scope` checks.
- **Fabric & W17 enforcement**: added canonical capability aliases (`files.read`, `files.write`, `network.read`), `expires_at_ns` alias and ns normalization, unbounded `budget == 0`, fail-closed empty `fabric_grants`, mixed-batch `propose_execution_graph` refusal, non-empty `acceptance_criteria`, and resume immutability checks.
- **Tools & skills parity**: added `apply_patch` `allow_delete` gate (default `false`), `read_file` `offset`/`limit` paging and `ReadUriResolver` (`mem://`/`skill://`), safe default toolsets + optional `toolsets` filter and 50-turn cap on `delegate_task`, full built-in `desktop_*` classification in `contract.rs`, and safe symlink following with cycle detection in `ariadne-know`.
- **Memory, transport & cron**: merged `knowledge.deep_*` aliases into `memory.deep` inside `Config::from_yaml_str`, wired cross-turn `in_window` dedup, sent `reasoning_effort: "off"` verbatim, emitted `finish_reason: "wire_cut"` on incomplete SSE streams, and added 5-field UTC cron expression parsing in `ariadne-cron`.

### Changed
- **Honest parity documentation pass (#131)**: updated `docs/PARITY_MATRIX.md`, `docs/RC_0.3.0_GAP_AUDIT.md`, and `docs/UPSTREAM_SYNC.md` to match `ITERFORM/Ariadne@RC-0.3.0` (`4b02cc6`) and `main` (`1328d0d`).

## [1.8.2] - 2027-01-02

### Fixed
- **Server-calibrated context tracking & watermarks (`RC-0.3.0` parity)**: `TapeWindow` now ingests real `CallMetrics` (`prompt_tokens`, `completion_tokens`) plus tool-schema size via `on_call(...)`, calibrates its token-to-char ratio (`0.8..=2.5`), and tracks pending tool output bytes so proactive compaction fires before hitting 100% `n_ctx`. Wired `compression.{fast_layer_tokens, watermarks.{low,high,hard}, protect_last_n}` from `config.yaml` into both parent and delegate agents using upstream `fast_layer = min(fast_layer_tokens, n_ctx - n_ctx/16)` math.
- **Injected memory-note collapse & `<memory-context>` stripping**: `TapeWindow::adjust()` and `rebase()` now drop synthetic recalled-memory user messages (`[System note: The following is recalled memory context...]`, `[Recalled between turns...]`, `[The memory's answer above...]`) and strip historical `<memory-context>...</memory-context>` blocks instead of pinning them forever. Extended `parse_window_refusal` for llama.cpp's `"available context size"` phrasing.
- **Blank & `finish_reason: "length"` reply recovery (`RC-0.3.0` parity)**: `Agent::run_inner` no longer pushes blank assistant messages or stops silently when the model hits `length`/`wire_cut`. Cut-off replies continue (up to 3 times, compacting if near `rebase_at`); blank replies (e.g. reasoning-only cut off at the context ceiling) compact and retry (up to 2 times) and emit an explicit explanation if still empty.
- **Live `tape` / `window` sidebar & startup `n_ctx` wiring**: added `AgentEvent::TapeUpdated(TapeSnapshot)` emitted on user turn start, after each LLM call, after tool results, and on compaction/rebase so the sidebar `window` bar, `epoch`, `history` count, and `/context` update live mid-turn. Replaced hardcoded `(n_ctx * 85) / 100` with configured `rebase_at`, sent startup `/v1/models` `n_ctx` to the worker via `UiCmd::SetWindow`, and refreshed `TapeSnapshot` on `/compact`, `/rebase`, and `/new`.
- **`Agent::set_max_iterations` clamp**: raised the runtime clamp from `1..=256` to `1..=100_000` to match the `v1.8.1` TUI `/turns` range.
- **Stale Android version fallback (#124)**: `android/app/build.gradle.kts`
  derives the version from `Cargo.toml`, but its fallbacks still hardcoded
  `1.3.18`; they now fall back to `0.0.0` so a failed derivation is obvious
  instead of silently shipping an old version number. `.gitignore` also now
  covers secret files (`.env.*` except `.env.example`, `*.pem`, `*.key`,
  `*.p12`, `*.pfx`).

### Changed
- **README cron status (#123)**: the cron pipeline is documented as
  implemented (full execution pipeline, see the 1.8.0 entry), and a stale
  screenshot note was dropped.
- **Docs pass**: added a [docs index](docs/README.md), a
  [Code of Conduct](CODE_OF_CONDUCT.md), a Discussions contact link in the
  issue-template chooser, and questions/review-pace notes in
  [`CONTRIBUTING.md`](CONTRIBUTING.md).

## [1.8.1] - 2027-01-02

### Fixed
- **`OPTIONS` tab `max turns` display**: replaced hardcoded `max 64 turns` in `crates/ariadne-tui/src/tui.rs` with `self.max_turns` so configured `agent.max_iterations` / `agent.max_turns` values (e.g. `6400`, `10000`) display accurately.
- **`/turns` runtime limit**: raised the accepted range from `1..=256` to `1..=100_000` to match `config.yaml` and `DD_MAX_TURNS`.
- **Active vs. deferred tool counts**: subtracted `self.deferred_tools` via `TuiState::active_tool_count()` in the sidebar `tape` box, `C++` diagnostics view, and `OPTIONS` tab so deferred tools are no longer double-counted as active.

## [1.8.0] - 2027-01-02

### Added (#118)
- **Publish derived lab hypotheses as `ExperimentProposed` WAL events**: `ariadne lab derive --journal <dir> --publish [--out-journal <dir>]` durably appends hash-chained `JournalEntryKind::ExperimentProposed` events (with deterministic `exp-<sha256>` IDs, idempotent deduplication, and cited bottleneck event seqs) while refusing tampered/blocked journals. `ariadne lab run --from-journal <dir> --seed-cmd <prog> [--seed-arg <arg>...]` loads those events as candidate seeds (passing metadata via `LAB_EXPERIMENT_*` env vars) into the existing worktree runner and scoring pipeline.

### Security
- **Least-privilege workflow permissions**: added explicit top-level `permissions: { contents: read }` to `.github/workflows/ci.yml`, `.github/workflows/audit.yml`, and `.github/workflows/android.yml` (resolving Code Scanning alerts #1, #11, #12, #13).

### Changed (#117)

- Verified-outcome learn ingestion no longer runs on the agent thread: a bounded,
  drop-on-full queue sink (`ariadne-learn::task_outcome::VerifiedOutcomeSink`,
  capacity 64) hands outcomes to a dedicated consumer thread that performs the
  ledger IO. The producer side stays push-only (I9) and O(1); drops are counted
  and logged, never fatal. Consumer exits cleanly when all senders drop.

### Added (#94)
- **W17 autonomous execution loop (RC-0.3.0 parity, upstream `docs/PLAN-AUTONOMOUS-LOOP.md`)**: the model can now propose a structured execution graph through a compatible tool interface — `propose_execution_graph` is intercepted by the agent before registry dispatch and answered on the original call id with the structured round result (task id, graph digest, revision number, terminal state, per-criterion verification). Every node stays under the existing fabric enforcement: `validate_graph`, the trusted grant set (proposal-side grants are stripped), scheduler waves over `depends_on`, the hash-chained WAL, and the verifier. New `GraphRevisionAccepted` journal event anchors each accepted revision; task-level acceptance criteria (`task:all_committed`, `result:<node>:ok`, shell-free `invariant:...`) are evaluated after execution and drive the terminal state — failed criteria yield a bounded, explainable replan/resume path via `resume_task_id`. Committed nodes are immutable: resume replays them from the journal with zero side effects, and `replaces` targets failed nodes only (committed replacements are refused). Verified outcomes now feed the learning pipeline through `ariadne-learn::task_outcome`: ingestion rejects any record without a verification reference (journal task id + graph digest), success/failure produce deterministic strategy / failure-cause candidate drafts stamped probation through the existing Reviewer, kill switch and daily caps, and a producer-side agent hook (wired in the TUI parent agent) fires only for executed — never refused — rounds. `ariadne lab derive --journal <dir>` folds journaled bottlenecks (`TaskCheckFailed` / `NodeCheckFailed`) into deterministic hypotheses that cite their event seqs. Tests: 7 proposal-schema, 10 coordinator round-result/resume/replacement, verifier grammar + WAL-crash recovery, 4 learn ingestion-gate/determinism, 3 lab derive, and 2 agent intercept/hook tests; full workspace gate green (clippy `-D warnings` + `cargo test --workspace`). Documented deviations: synchronous verified-outcome feed on the agent thread (push-only invariant preserved) and no `ExperimentProposed` WAL publication from derive — both tracked as follow-ups (`docs/PARITY_MATRIX.md` §7).

### Added (#112)
- **Dedicated `/tools <name>` schema details modal (UI parity)**: tool inspection now opens a read-only overlay instead of a transcript notice — tool name and toolset, description, required fields, per-property types with descriptions, and the full pretty-printed input schema. Long schemas scroll (↑/↓, j/k, PgUp/PgDn, Home); the panel is width/height-clamped so narrow terminals keep the layout; Esc/q closes. Opening or closing never mutates the conversation transcript and never executes a tool; the slash-command contract (`/tools` list, `/tools <name>` lookup, unknown-tool error) and MCP `/<server> <tool>` details are unchanged. Four deterministic tests: open/close without transcript mutation, unknown tool, long-schema scroll clamping, and rendering at 40×12 / 80×24 / 140×30.

### Added (#95)
- **Layered & deferred deep-recall behavior (RC-0.3.0 parity, upstream `knowledge.deep*`)**: a single `DeepRecall` state machine (`ariadne-know::deep`) shared by every recall path in a turn. Turn start issues the layered pipeline — budgeted recall rows plus graph neighbours, extracted facts and temporal "before" rows rendered into one block, with whole bodies batch-fetched via `mazemaker_get` and a curated **memory head** read straight into the first call; what lands within measured patience (`deep_ms`, climbing toward `deep_recall_ms`) rides inline, a late answer carries over to the next turn's recall. New round-boundary delivery hook: a job that landed while tools ran rides ahead of the next model call. `before_final` (`deep_required`, default on): a pending deep answer is awaited out to budget, pushed onto the tape and the model answers again — exactly once per turn (engine-owned guard). Mid-turn topic shift: a call-observer trigger tracker decides Shift recalls, bounded by `shift_deep_per_turn` (default 2), issued only while this turn's own recall is not pending. End-of-turn **prefetch**: with an open ledger the pod is asked about the work in flight; the answer rides the next turn. New `[memory.deep]` config section (`limit`, `max_chars`, `deep_ms`, `deep_recall_ms`, `deep_tokens`, `max_turn_tokens`, `shift_deep_per_turn`, `proactive`, `deep_required`). Tests: 19 `ariadne-know::deep::tests` (layering, memory head, patience smoothing, carry cap, cancellation, bounded shifts) plus `agent::tests::before_final_hook_rides_the_memory_and_asks_once` and `deep_delivery_hook_rides_between_tool_rounds`.

### Added (#63)
- **Session-key persistence & harness.jsonl resume fallback (RC-0.3.0 parity, upstream `ae07a23`)**: `save_session` now backfills a stable `dd-...` key on write and registers it in the keyed index (best-effort; a file is never lost to an index error), so every persisted session — including cron runs and API sessions — is resolvable by key. New `ariadne_core::resume_session` resolves input as full key → legacy id → unique prefix against local session files, and when no session file ever existed (e.g. killed mid-first-turn) reconstructs a resume summary from the local `harness.jsonl` transcript (`build_resume_summary`: header counts, prompt previews, last turn prompts, last 15 event headlines). `--resume` and `/resume` route through it, so interrupted sessions resume fully offline. Documented deviation: upstream's MazeMaker label fallback is replaced by the local-transcript reconstruction because the MCP memory client has no label-prefix lookup (`docs/UPSTREAM_SYNC.md` drift note 2).

### Added (#89)
- **Learn call-rhythm wait budget (RC-0.3.0 parity, upstream `94a8a95` + `890f301`)**: the learning ledger now keeps a bounded ring of the last 64 measured tool durations per tool (`ToolStats.dur_ring`, serde-default so old snapshots load), and a new `ariadne-learn::guidance` module turns it into rhythm advice — nearest-rank p50/p90, bimodal and fast-fail flags, plus the wait budget: expect ~p50 and look again at ~2·p90 with a 500 ms floor rather than sitting out the whole timeout. A tail at the 120 s foreground ceiling reports the median alone — a budget nobody can beat is not advice. The curator report (`report.md` / inspect) carries a new *Call Rhythm* section; tests mirror the upstream `learn_credit_test` assertions (threshold silence, floor budget, tail-scaled budget, ceiling fallback) plus ring-cap and unmeasured-call coverage.

### Added (#59)
- **Cron execution pipeline (RC-0.3.0 parity)**: the scheduler now executes due jobs through the full upstream contract instead of only recording CRUD state.
  - **Provider routing**: per-job `provider` selection reuses the interactive policy (global defaults < active profile < `job.provider` < `job.model`/`job.base_url`); unknown providers fail with a distinct recorded error.
  - **Pre-run scripts** (`ariadne-cron::script`): confined to the scripts directory (traversal/symlink escapes rejected), argv-exact spawn, 1 MiB/stream output bound, process-group cancellation on timeout; a failing or timed-out script gates the model run and is recorded distinctly.
  - **Prompt composition** (`ariadne-cron::prompt`): cron hint, script output, configured skill bodies, then the verbatim instruction; missing skills are flagged in the audit, never silently dropped.
  - **`[SILENT]` suppression**: an exact `[SILENT]` reply suppresses the user-facing session record while the output file, job state, and learning ledger keep the run auditable.
  - **Tick/turn arbitration**: cross-process `TickLock` makes a contended tick a no-op (jobs stay due); serve-mode interactive turns claim an in-process gate so scheduled runs never interleave on a single-sequence endpoint; two-phase `begin_run`/`record_result` bookkeeping survives mid-run crashes.
  - **Per-job watchdog**: worker-thread execution bounded by `timeout_seconds` (per job or new `cron.timeout_seconds`, default 600s) with an interrupt flag and grace window; timed-out runs are recorded with a distinct `[cron watchdog]` result. New `cron.*` config: `scripts_dir`, `timeout_seconds`, `script_timeout_seconds`, `tick_seconds` (ticker cadence, default 30s).
- **Tests**: gate parking, tick-lock no-op, watchdog timeout, script gating, prompt composition with skills, provider routing, and silent-suppression coverage in `ariadne-tui`; confinement/execution tests in `ariadne-cron::script`.

### Added (#60)
- **Bounded two-hop batch sub-agent delegation**: `delegate_task` now grows a real delegation tree instead of a single non-nesting hop — `delegation` config section (`enabled`, `max_batch=32`, `max_depth=2`, `max_concurrent=4`, `call_timeout_secs`), a LaneGate counting semaphore bounding concurrent lanes, a per-tree watchdog that copies the root interrupt down and enforces the call deadline, stable task-order batch results that keep successful lanes when one fails, parent tool gate + tripwire re-applied at every hop (no laundering through grandchildren), hard depth ceiling with explicit refusal, and full thread joins so no workers outlive a call. Result JSON carries status, summary, duration, API-call, tool-call and token accounting per task.

### Added (#61)
- **Live server slots & metrics monitoring panel**: the TUI polls the inference server's `/slots` and `/metrics` endpoints in the background (`server_status` config: `poll_interval_secs`, `request_timeout_secs`) and shows live slot occupancy plus key metrics in a side panel; data older than twice the poll interval is marked stale, and every probe is deadline-bound so a wedged server can never stall the UI. 14 dedicated `server_status` tests cover parsing, staleness horizons and timeout handling.

### Fixed (#62 — Wave 9: learn demand channel & KV-preserving context)
- **Learn demand channel re-fires on reactivated cards** (RC-0.3.0 `aaf0d30`): the `!demoted` guard is gone from the demand-refused channel — a card demoted once and later brought back (one open, or wins on efficacy) keeps its bad demand forever otherwise; while the demand stays bad the channel fires again, and a card that converts is never touched. The efficacy channel stays once-only. New companion rule: a demand refused during **probation** retires the card to `dormant` ("demand refused in probation") instead of waiting for efficacy draws — refused cards go quiet, not gone (upstream lifecycle). Regression test mirrors `learn_lifecycle_test` (`demand_channel_refires_on_reactivated_cards`). The navigation-vocabulary blocklist half of `aaf0d30` already landed via #69.
- **KV-cache-preserving image windowing** (RC-0.3.0 `68c3752`): image payloads are windowed ONLY at epoch boundaries (`TapeWindow::apply_epoch_policies`, run on collapse/rebase/resume) — the newest `context.image_window` (default 4, `< 0` keeps all) image-bearing messages ride whole, older ones drop their payload with a marker while text/digests stay recoverable. The wire never mutates an earlier message mid-epoch: a sliding per-request dropper would reset Limbo/llama-server KV reuse to 0% on every new screenshot. Token estimates now charge ~1024 vision tokens per image (was a 256-token blip), so the watermark compacts at real pressure.
- **Reasoning window spill at epoch boundaries** (`660c59a` as superseded by `f213e3e`/`8607751`): the newest `context.reasoning_window` (default 3) assistant reasoning blocks stay whole at an epoch start; older big ones (≥ 1000 chars, upstream `kReasoningSpillMin`) are cut — `reasoning_content: ""` goes to thinking-remembering servers — and handed to the memory soak hook so old `<think>` content lives in MazeMaker instead of the prompt. Tiny blocks ride along. The intermediate `preserve_thinking` flag/kwarg forcing was deliberately NOT ported: upstream removed it two commits after `660c59a`; the tree lands directly on the aligned end state (drift note 1 resolved).
- **Config**: new `context.image_window`; `context.reasoning_window` gains its first real consumer. Wired into both the main and delegated sub-agent builds. Tests: epoch-boundary reasoning/image windows, mid-epoch wire stability, estimate accounting, config parse + default.

## [1.7.5] - 2026-12-30

### Fixed (#57)
- **OSC 52 clipboard copy over SSH/Linux**: ported upstream `src/clip.cpp` OSC 52 escape output (`\x1b]52;c/p;<base64>\x07`, with tmux passthrough and UTF-8 boundary truncation at `74,994` bytes) to `copy_to_clipboard()` in `crates/ariadne-tui/src/tui.rs`, plus async local helper fallback (`wl-copy`/`xclip`/`xsel`/`pbcopy`/`termux-clipboard-set`) gated on display env vars and `DD_CLIP` (`off`/`osc52`). Corner `❐` copy now works inside ValkyrieSSH and headless SSH sessions.
- **Exact wrapped-line copy hit alignment**: replaced `w.div_ceil(w_cap)` in `build_cached_entry()` and `busy_vrows` with word-wrap row counting via `wrap_spans_to_width(...)` (`visual_row_count`) so `❐` hit boxes stay aligned after word-wrapped lines.
- **Idle copy/paste status feedback & `copy_flash` leak**: added transient 2.5s `✓`/`✗` copy/paste feedback in the bottom status bar when idle and cleared expired `copy_flash` / `transient_note` entries to stop continuous 30 FPS redraws after the first copy.

## [1.7.4] - 2026-12-30

### Fixed
- **macOS `ariadne-limbo` executable check (#55)**: converted `&str` paths via `std::ffi::CString::new` (rejecting embedded NULs) before calling `libc::access(..., libc::X_OK)` in `crates/ariadne-limbo/src/stack.rs`, fixing undefined behavior that caused `/bin/true` checks to fail on macOS.
- **macOS `ariadne-limbo` test & `proc_state` portability**: switched `strata_config_join_and_profile_model_gate` in `crates/ariadne-limbo/tests/model_resolution.rs` from `/bin/true` to POSIX-guaranteed `/bin/sh`; added a `ps -o state= -p <pid>` fallback for `proc_state()` on non-Linux Unix targets (macOS/BSD) where `/proc/<pid>/stat` does not exist, with a unit test verifying `proc_state(self)`.

### Docs
- **Workspace & changelog cleanup (#50)**: refreshed `README.md`, `AGENTS.md`, and `docs/PARITY_MATRIX.md` to reflect all 12 workspace crates, the `HISTORY` tab (`F1`–`F5` / `F12` help), BOM-free Win32 `CF_UNICODETEXT` clipboard copy/paste, and Android release artifacts; backfilled missing `[1.3.20]`–`[1.7.3]` entries in `CHANGELOG.md`.

## [1.7.3] - 2026-12-30

### Fixed
- **RC-0.3.0 columned `HISTORY` tab & Replay Step Inspector (#54)**: aligned Mode 0 Session List (`SESSION`, `STARTED`/`TIME`, `MODEL`, `STATS`, `PREVIEW`, 4-row detail strip, clickable `history_hits`) and Mode 1 Replay (`◂ SESSIONS` back badge, `[ALL|TURNS|TOOLS|ERRORS]` filter badge, aligned timeline columns, lower rounded **Step Inspector** box, `Right` to enter replay, `d`/`Enter` to toggle raw JSON) with `ITERFORM/Ariadne@RC-0.3.0`.

## [1.7.2] - 2026-12-30

### Fixed
- **`HISTORY` tab layout, session merging & navigation (#53)**: rendered `Tab::History` inside `main_inner` so the top tab bar stays visible, added `load_session_history_with_sessions()` merging `harness.jsonl` (+ `.1`) with saved `state/sessions/*.json`, added unified `switch_tab()`, compact tab labels when narrow, `Ctrl+←`/`Ctrl+→` cycling, `F` key pass-through, and mouse-wheel scrolling on `HISTORY`.

### Docs (issue #51)
- **Execution fabric setup guide (#52)**: new `docs/SETUP.md` §6 documents the fabric end-to-end — verified defaults (`enabled: false`, `full` profile, no grants, no verification adapters), the full/restricted/sandboxed ladder with per-platform and per-architecture fail-closed behaviour (the seccomp syscall table is x86_64-linux only; aarch64/Windows/macOS refuse hardened profiles with explicit reasons, never silently downgrading), grant semantics (`fs.read`/`fs.write`/`net.read`, workspace-vs-literal scopes, budget/expiry, private network namespace + socket-kill without a live `net.read` grant), commit-gate adapters (load-time validation, timeout/output caps) and the honest gate-vs-rollback limit. Troubleshooting renumbered to §7 with a sandbox-refusal entry.
- **Checked-in example configs**: `examples/config-fabric-starter.yaml` (`restricted`, any Linux arch) and `examples/config-fabric-restrictive.yaml` (`sandboxed`, x86_64-linux), loaded and validated through the real config loader by new `ariadne-core` tests on every run, so the docs cannot drift from the schema.

## [1.7.1] - 2026-12-30

### Fixed (Wave 8.1 — issues #39, #40; post-v1.7.0 exec hardening follow-ups)
- **Sandbox-aware ordinary shell execution** (#39): `run_terminal` — foreground *and* background jobs — now launches through a `SandboxLauncher` derived from the same validated capability grants and configured profile (`execution.fabric.process_profile`) that the coordinator uses. Full/disabled keeps the documented passthrough; restricted profiles refuse per command, fail-closed with an explicit reason, never silently falling back to an unsandboxed child. Every result carries a `sandbox` key reporting what the kernel actually enforced (including honest `REFUSED by sandbox` reports); background job polling is non-blocking and reports enforcement once the child has exec'd. The kernel wiring was refactored into a reusable `attach_sandbox` so the coordinator path (`spawn_sandboxed`) and the launcher path share one verified implementation. New integration suite `crates/ariadne-exec/tests/shell_launcher.rs` (5 tests) drives the real registered handlers end to end, including fail-closed refusals on both paths.
- **Configurable commit-gate adapters** (#40): `execution.fabric.commit_gate_adapters` — `build`/`test`/`invariant` entries are validated at config load (unknown kinds, build/test without a command, and pathless invariants are rejected with a clear reason instead of being silently ignored) and mapped to the exec verifier's adapters, so mutating nodes verify through configured commands. An empty list means the gate verifies nothing — stated explicitly rather than implied.
- **`ariadne doctor` execution-fabric visibility**: reports fabric enabled/disabled, the effective process profile, this host's actual sandbox capability lines (`sandbox_capability_summary`), and the commit-gate adapter roster (or the explicit "mutating nodes are NOT verified" line when none are configured).
- **Execution-fabric integrity and sandbox enforcement** (issues #41–#44): required `node_verified`/`node_committed` journal transitions use synchronous durability and journal failures prevent a successful commit result; verifier build/test commands have bounded timeouts, output caps, cancellation and process-tree cleanup; seccomp syscall tables are architecture-gated with early refusal on unsupported ABIs; and denied-network Linux children receive a separate empty network namespace while allowed-network children explicitly report that they share the host namespace.

## [1.7.0] - 2026-12-30

### Added (Wave 8 — issue #32)
- **Native limbo stack manager** (`crates/ariadne-limbo`, Wave 8a): faithful Rust port of C++ `src/limbo` — `ariadne limbo start|stop|status|restart|setup|command|logs|conf|report|bench|tune|afe|watch` supervises the main/aux/vis models and mazemaker's AFE extraction model as pid-file + process-group daemons that outlive the CLI, in both single-model and `llama-server` router mode (`--models-preset`, `--models-max`, `--models-autoload`); verified by fake-`llama-server` lifecycle/router suites. Unix-only implementation; other platforms report an honest refusal (exit 2) instead of pretending.
- **Evolution Laboratory** (`crates/ariadne-lab`, W11): `ariadne lab setup|run|score|promote|rollback` — a `WorktreeRunner` evaluates candidates in detached git worktrees *outside* the repository, a strict corpus JSON loader rejects malformed shapes before any model call, a scoped command runner executes candidate commands with `cwd` inside the worktree and every `ARIADNE_*`/`LIMBO_*` environment variable stripped, the scorecard is a pure fold computed solely over journal bytes (`run.started`/`run.completed`, never wall-clock), and promotion is gated on beating the incumbent quality with journaled rollback.

### Added (Wave 7 — issue #31; landed in-tree as v1.6.1, first tagged release since v1.6.0)
- **Independent commit-gate verifier** (`crates/ariadne-exec/src/verifier.rs`): mutating nodes transit `Verifying → Verified → Committed` (or `NodeFailed`) through registered verify adapters (build/test/invariant), with journal records for every transition; read-only and plan nodes bypass the gate.
- **Native Linux OS sandbox** (`crates/ariadne-exec/src/sandbox.rs`): post-fork child launcher with rlimits, user+mount namespace isolation (uid/gid mapped to the caller, `MS_PRIVATE|MS_REC`), `no_new_privs`, Landlock filesystem allow-list, seccomp-bpf syscall filter, environment strip, fail-closed flag pipe; Windows/Android refuse unenforceable policies instead of deceptively downgrading. *(Post-release correction: this entry originally claimed user/**net**/mount isolation — network-namespace isolation was never implemented in Wave 7 and is corrected ahead of the next release; see issue #44.)*
- **Adversarial test suite** (`crates/ariadne-exec/tests/adversarial.rs`): real-child crash probes leave the WAL in `NeedsRecovery` with task-prefixed pending nodes, torn-tail detection, sandbox-escape denials (Landlock write denial, seccomp SIGKILL on socket syscalls), fail-closed policy refusal, and 200-way concurrent WAL append stress.

## [1.6.0] - 2026-12-30

### Added (Wave 6 — issues #30, #37)
- **Execution Fabric core** (`crates/ariadne-exec`): added `ToolContract` (`Effect`/`Retry`/`Parallel`), `ResourceScope` conflict detection, JSON-Schema `validate_arguments` at `ToolRegistry::execute`, `FabricGrantConfig`, DAG scheduler/coordinator, durable WAL/artifacts, and narrowed child grants for `delegate_task`.

## [1.5.0] - 2026-12-30

### Added (Wave 5 — issues #29, #36)
- **Learn skill authoring & lifecycle** (`crates/ariadne-learn`, `crates/ariadne-know`): added `RuleCredit`, episode detectors, `TemplateAuthor`, `Reviewer`, `SkillSink` (`learn.author`), probation/active/dormant/retired lifecycle (`.retired/`), human-always-overrides-learned precedence, and aligned `ariadne learn` / `/learn` / Web Mission Control inspect & reversible `forget`.

## [1.4.3] - 2026-12-30

### Added (Wave 4 — issues #28, #35)
- **Knowledge router, engineering preflight & tripwires** (`crates/ariadne-know`): added multilingual stopwords, `Catalogue::load_dirs`, `RefusalTracker`, `replay_catalogue`, W1 §14 prompt discipline in `ariadne-agent`, tripwire handler wrapping & engineering preflight in `ariadne-tui`, and `ariadne skills replay`.

## [1.4.2] - 2026-12-30

### Added (Wave 3 — issues #27, #34)
- **Interactive `HISTORY` tab & step-by-step replay** (`ariadne-core`, `ariadne-tui`): added `harness.jsonl` history loader and interactive session/replay tab.

## [1.4.1] - 2026-12-30

### Added (Wave 2 — issues #26, #33)
- **Deferred tools & tool hygiene** (`ariadne-tools`, `ariadne-tui`): added deferred `tool_search`, background `job` tool, fuzzy `edit_file`, and tool-surface hygiene improvements.

## [1.4.0] - 2026-12-30

### Added (Wave 1 — issue #25)
- **RC-0.3.0 config, desktop W18 & TUI parity**: aligned `ariadne-core`, `ariadne-desktop`, and `ariadne-tui` with upstream `ITERFORM/Ariadne@RC-0.3.0` contracts.

## [1.3.20] - 2026-12-30

### Fixed
- **Windows `apply_patch` rollback hardening (#24)**: strengthened rollback safety and stale-target detection in `crates/ariadne-tools/src/patch_apply.rs`.

## [1.3.19] - 2026-12-30

### Fixed
- **PocketPal `tools is not supported` auto-fallback**: detected HTTP 400/422 errors indicating unsupported `tools` (e.g. PocketPal's `unsupported_parameter`) in `Agent`, automatically retried without `tools`, remembered the capability until `set_llm` swaps providers, and added a unit test.
- **SSE error & retry visibility in Web/Android Mission Control**: emitted `AgentEvent::Error` (also logged to the logbook) and `AgentEvent::Retry` over streaming `/v1/chat/completions` in `serve.rs`, rendered them directly in the chat bubble in `dashboard.html` instead of silent empty bubbles, showed `(empty response)` if no text arrived, and popped failed user turns from `chatHistory`.
- **Single-model fallback & PocketPal preset**: resolved single-model `/v1/models` ID in `POST /v1/chat/completions` when `model.name` is empty, used effective provider config for session saves and non-streaming responses, and added a **PocketPal** preset button to the Web/Android Providers card.

## [1.3.18] - 2026-12-30

### Added
- **One-tap Android APK (`android/`)**: native Kotlin/WebView wrapper that embeds `libariadne.so` (`arm64-v8a`), launches `ariadne --serve 127.0.0.1:18491` with a random per-launch bearer token, auto-authenticates via `#token=`, wires file/image upload (`onShowFileChooser`), and provides clean error + retry UI.
- **Web Mission Control Provider Manager**: added `/api/providers` (`GET`/`POST`), `/api/providers/use`, `/api/providers/remove`, and `/api/providers/test` endpoints backed by live `ProviderStore` loading, plus a touch-friendly Providers card (OpenRouter, Limbo/LAN, Ollama, OpenAI presets) in `dashboard.html`.
- **Android & Termux runtime support**: resolved `$PREFIX/bin/sh` / `/bin/sh` / `/system/bin/sh` in `shell.rs` and added `termux-clipboard-set` / `termux-clipboard-get` fallbacks in `tui.rs`.
- **Android CI & Release artifacts**: added `.github/workflows/android.yml` and an `android` release job publishing both `ariadne-vX.Y.Z-android-arm64.apk` and standalone Termux `ariadne-vX.Y.Z-android-arm64` binaries.

## [1.3.17] - 2026-12-30

### Fixed
- **SSRF DNS-rebinding fix (#10)**: resolved hostnames once in `web_fetch` via `resolve_public_addrs_with`, rejected empty/mixed/private/mapped-IPv6 answers, and pinned `reqwest` connections with `resolve_to_addrs` while preserving the `Host` header, TLS SNI, and disabled redirects.
- **Rollback-safe multi-file `apply_patch` (#11)**: added a 4-phase staged commit protocol (validate & exact-byte backup → stage all temp files → commit writes with race-safe `Add` → commit deletes) with reverse-order rollback on failure, explicit `PARTIAL ROLLBACK` reporting when restoration fails, and 7 deterministic failure-injection tests.
- **Router-mode `n_ctx` detection**: ignored `n_ctx: 0` / `role: "router"` in `llama-server` `/props` and extracted `--ctx-size` / `-c` from `/v1/models` `status.args` so auto-compaction tracks the true window size in router mode.

## [1.3.16] - 2026-12-29

### Fixed
- **Auto-detect & clean displayed model name**: extracted `model_alias` / `model_path` from `llama-server` `/props` (with single-model `/v1/models` fallback) whenever `model.name` is empty, both at startup and after `/provider` switch. Normalized local GGUF paths (stripping directories and `.gguf`) at UI render sites while keeping provider slugs like `qwen/qwen3-coder:free` intact and leaving multi-model APIs empty for `/model` selection.

## [1.3.15] - 2026-12-29

### Changed
- **Streamlined Add Provider → Model Picker flow**: reordered the `/provider` Add form to `Name → Base URL → API Key → Model` and automatically opened the live filterable `/model` picker (`/v1/models`) whenever a new provider is saved with an empty `Model` (both in the modal and `/provider add`).

## [1.3.14] - 2026-12-29

### Added
- **Zero-YAML `/provider` & `/model` manager**: added persistent `ProviderStore` (`<home>/state/providers.json`, atomic write with `0600` permissions on Unix, `$ENV_VAR`/`${ENV_VAR}` key resolution, masked display, name/URL/CTL validation, and built-in `limbo`/`ollama`/`lmstudio`/`openrouter`/`openai` presets).
- **Interactive TUI modals & `OPTIONS` rows**: added `/provider` picker (`a` add form with `F2` presets & `Ctrl+V` paste, `t` async connection test, `d` delete, `Enter` switch live), live filterable `/model` picker (`/v1/models` with `Ctrl+R` refresh), and `provider` / `model` rows on the `OPTIONS` tab (`F4`).
- **CLI parity**: added `ariadne provider [list|add <name> <url> [model] [key|$ENV]|use <name|default>|remove <name>|presets|test [name]]`.

### Changed
- **Live mid-session provider hot-swap**: added `Agent::set_llm` so switching providers preserves conversation history, shares the active `ModelConfig` with `delegate_task` subagents, and asynchronously re-probes `/props` + `/v1/models` to refresh `n_ctx`, `vision`, and cached model lists.

## [1.3.13] - 2026-12-29

### Added
- **Safe cross-platform `AGENTS.md` auto-loading**: added `agent.load_agents_md` (default `true`), `agent.agents_md_max_bytes` (default `24576`), and `DD_NO_AGENTS_MD` override; loads global `~/ariadne/AGENTS.md` plus `.git`-bounded repo-root `AGENTS.md` with BOM stripping, CRLF normalization, canonical deduplication, lower-trust framing, startup status notice, and `/context` reporting.
- **Cross-platform repository `AGENTS.md`**: documented crate layout, verification gates, Windows/Linux invariants, and release/security rules in a tool-agnostic guide.
- **Native clipboard paste & input-box copy/cut**: added Win32 `CF_UNICODETEXT` clipboard reading (`wl-paste`/`xclip`/`xsel`/`pbpaste` fallback) bound to `Ctrl+V`, `Ctrl+Shift+V`, `Shift+Insert`, and right-click; added clickable `❐` badge and `Ctrl+C` / `Alt+C` / `Ctrl+X` copy/cut for the prompt input box.

### Changed
- **Long-session & paste performance**: added per-entry render caching (`CachedEntry`), O(viewport) transcript slicing, `usize` scroll state (no 65,535-line cap), dirty-driven redraws (filtering `MouseEventKind::Moved`), windowed input-box rendering, and fast burst-paste coalescing.
- **Minute & hour work timers**: added `fmt_secs` (and extended `fmt_ms` ≥ 60s) so sidebar `work`, bottom status bar, inline busy indicator, and subagent timers display `XmYYs` / `XhYYmZZs`.
- **Crisp Windows-safe UI glyphs**: replaced emoji-presentation / fallback-font icons (`⚙`, `✎`, `⟁`, `❯`, `⟪⬡`/`⟪⦿`) with Consolas/Cascadia-native geometric glyphs (`▸`, `△`, `«◈»`, etc.).

### Fixed
- **BOM-free & trailing-newline-free clipboard copy**: switched Windows copy to native Win32 `CF_UNICODETEXT` without `U+FEFF` and trimmed trailing `\r`/`\n` in `copy_to_clipboard` and code blocks so copied commands run cleanly in PowerShell without auto-executing.
- **Multi-line burst-paste coalescing & SGR mouse stripping**: coalesced rapid `Enter` events during host pastes and stripped leaked SGR mouse sequences (`<65;58;15M{<64;...M`).
- **Keycap & VS16 emoji right-border alignment**: clustered combining marks, variation selectors, keycap marks, skin-tone modifiers, and ZWJ sequences in `wrap_spans_to_width` and measured row width via `Span::width()`.
- **Windows `conhost.exe` console isolation**: ran child shells and `taskkill` with `CREATE_NO_WINDOW` and an RAII UTF-8 temp `.cmd` script (`chcp 65001>nul`), and set/restored UTF-8 console codepage `65001` in `TerminalGuard`.

## [1.3.12] - 2026-12-28

### Changed
- **Upstream `mazemaker` recall card layout**: rendered aligned single-line color-coded rows (`◆`/`~`/`≡`/`↳` kind glyph, gold `#id`, fixed-width magenta label, muted similarity score, single-line clipped snippet) with `N recalled · X.Xs` header; bumped auto-recall `limit` to `5` and increased `mem_max_rows` (`5`/`10`/`24`).

### Fixed
- **Word-boundary wrapping**: upgraded `wrap_spans_to_width` to break at whitespace boundaries rather than splitting words/URLs mid-word across chat boxes (169 workspace tests).

## [1.3.11] - 2026-12-28

### Added
- **`todo` tool & live `┤ plan · N open of M ├` sidebar panel**: added `TodoStatus` / `TodoItem` / `TodoStore` and the `todo` planning tool (`set`/`list`/`add`/`update`/`clear`); renders live steps right below `session` when non-empty and clears on `/plan clear`.
- **10+ grammar code syntax highlighting**: expanded `markdown.rs` by adding Go, SQL (case-insensitive keywords + `--` comments), HTML/XML/SVG/CSS (tags + attributes/properties), Diff/Patch (`+`/`-`/`@@`), and YAML/TOML key highlighting.

### Changed
- **Upstream sidebar & copy-button parity**: added multi-colored `gen` sparklines (gold → orange → hot pink), gradient `ctx` / `window` bars (mint → lime → amber → coral), `┤ title ├` framed sidebar headers, right-aligned `<1ms` tool durations, and bright border-accent `❐` copy icons (167 workspace tests).

## [1.3.10] - 2026-12-28

### Fixed
- **LLM retry loop (`"request thread exited"`)**: labelled the outer retry loop `'attempts: loop` in `llm.rs` and changed connection/timeout retry continuation to `continue 'attempts;` so retries spawn a fresh HTTP request instead of re-polling the disconnected channel.
- **Original C++ `learn/seg-*.jnl` compatibility**: skipped CRC32C-valid non-JSON binary frames in `ariadne-learn` replay without reporting false `torn_bytes` while advancing `last_seq` monotonically from C++ v1 headers (164 workspace tests).

## [1.3.9] - 2026-12-28

### Added
- **Upstream-aligned `config.yaml` schema**: added `display`, `logging`, `context`, `compression`, `tool_output`, and `command_denylist` sections, upstream key aliases (`agent.max_turns`, `agent.reasoning_effort`, `memory.turn_recall`, top-level `mcp_servers`), `DD_VERBOSE`/`DD_LOG`/`DD_FAST_LAYER` env overrides, wired `display.*` defaults in `TuiState::new`, and refreshed `examples/config.yaml` and `PLAN.md`.

### Fixed
- **Responsive Markdown tables on resize**: added `render_markdown_with_blocks_width` + `wrap_cell_text` so wide tables shrink columns to fit `inner_w` and wrap cells onto multi-line rows without breaking `│` borders.
- **Live `step/max_turns` & per-turn tool calls**: replaced hardcoded `/ 64 calls` in the right sidebar with live `{current_iter}/{max_turns} · {turn_tool_calls} calls` and added live `step/max_turns` + `max` indicator to the bottom status bar.
- **Clean `mazemaker_get` formatting**: unwrapped `results[].memory`, skipped `found: false`, and stripped standalone `=== USER ===` markers in both `format_maze_memories` and `summarize_tool_result` (162 workspace tests).

## [1.3.8] - 2026-12-28

### Changed
- **Fixed-header, down-scrolling `AGENTS` tiles**: locked the 6-row header (`goal`, `folder`, `state`, 2 recent `action` lines, `turn`) + divider at the top of each subagent tile and streamed live reasoning, tool call/result previews, and output into a rolling 16 KB down-scrolling pane below it (158 workspace tests).
- **Dependencies**: upgraded `ratatui` `0.29.0` → `0.30.2` (updating transitive `lru` `0.12.5` → `0.18.5` and `crossterm` `0.28.1` → `0.29.0`), clearing Dependabot alert `#1` (`GHSA-rhfx-m35p-ff5j`) and closing `#9`.

## [1.3.7] - 2026-12-27

### Added
- **Live subagent tracking & parallel delegation**: added `SubagentStore` / `SubagentTile` wired through `delegate_task`, forwarding `with_request_options(...)` to child clients and supporting up to 6 concurrent subagent lanes via `tasks: [...]` alongside single `goal`.
- **`AGENTS` tab tile windows & live chat progress**: replaced the flat post-completion list with a responsive rounded-border subagent tile grid (goal, active tool, recent log, summary/error tail), wired the live `AGENTS ●N` top tab badge, and added live progress lines on running `delegate_task` chat cards (`F3 for AGENTS`, 157 workspace tests).

## [1.3.6] - 2026-12-27

### Fixed
- **TUI scroll drift on long prompts & notices**: pre-wrapped `Entry::User` and `Entry::Notice` rows in `build_lines` so `max_scroll` matches rendered rows instead of leaving new output below the viewport until more boxes arrive.
- **Inline busy indicator**: added an animated status row (`WINGS` + current activity/verb + elapsed seconds) below `▍ you` during MazeMaker recall, LLM prefill, and tool waits before streaming starts.
- **Windows `Enter` burst-paste detection**: tightened `enter_is_burst_paste` so trailing `KeyEventKind::Release` or mouse events no longer turn a plain `Enter` submit into a newline (155 workspace tests).

## [1.3.5] - 2026-12-27

### Changed
- Corrected cron parity documentation (PR `#8`, `6d1ce93`): scheduler CRUD and local persistence are useful partial parity, not full equivalence with upstream provider routing, pre-run scripts, skills injection, silent output, tick/turn arbitration, or watchdog behavior.

### Fixed
- Cron execution now reports required output/session/learning-ledger persistence failures and records bookkeeping failures as unsuccessful runs instead of silently discarding them (PR `#7`, `d4649e7`).

### Testing
- Added `app::tests::run_due_cron_jobs_surfaces_partial_persistence_failure` (`fac02db`) to verify partial persistence failures are surfaced and recorded (152 total workspace tests).

## [1.3.4] - 2026-12-27

### Added
- **Versioned release filenames & Windows PE metadata**: GitHub Releases now publish `ariadne-vX.Y.Z-windows-x86_64.exe`, `ariadne-vX.Y.Z-linux-x86_64`, and `ariadne-vX.Y.Z-macos-aarch64` with matching checksums; Windows `.exe` embeds `ProductName`, `FileDescription`, and `Cargo.toml` version info.
- **Evidence-based parity matrix**: published [`docs/PARITY_MATRIX.md`](docs/PARITY_MATRIX.md) against upstream `ITERFORM/Ariadne@23b7bf6` and reconciled `PLAN.md` and `README.md`.
- **Cron routing & run session bookkeeping**: added per-job `model` / `base_url` overrides (`JobStore::create_with_routing`, `cron_create`, `ariadne cron add --model/--base-url`) and persisted cron run session rows (`cron-<job_id>-<unix>.json`).
- **Expanded parity, protocol & fault-injection tests**: added `cli_and_config_contract_parity`, `sse_protocol_fragmentation_malformed_eof_and_cancellation_parity`, `persistence_fault_injection_and_concurrency_parity`, and `cross_platform_path_and_process_parity` in `crates/ariadne-tui/tests/parity.rs` (151 total workspace tests).

### Fixed
- **Linux & macOS Clippy**: guarded `theme_border_rgb` with `#[cfg(any(windows, test))]` and added `clippy -D warnings` + `cargo test --workspace` gates directly to `.github/workflows/release.yml` (resolves issues `#1`, `#2`, `#3`).

## [1.3.3] - 2026-12-27

### Added
- **Window title, `OSC 11` background sync & Windows 11 console chrome**: sets `⟁ Ariadne` window/tab title on launch, syncs terminal outer background (`OSC 11`) live to the active skin (resetting via `OSC 111` on exit — works across Windows, Linux, and macOS), and applies `DwmSetWindowAttribute` dark/tinted titlebar/border plus embedded `ariadne.ico` (`WM_SETICON`) on classic Windows Console Host.

## [1.3.2] - 2026-12-27

### Fixed
- **Windows multi-line paste & `Enter` freeze**: disabled VT `EnableBracketedPaste` on Windows (incompatible with `crossterm 0.28` Win32 console events), batch-drained up to 2,048 queued input events per frame before redrawing, treated burst-pasted `KeyCode::Enter` as `'\n'` when more events are immediately pending, and clamped prompt cursor coordinates inside the prompt box.

## [1.3.1] - 2026-12-27

### Added
- **Mid-turn steering & automatic prompt queue** (matching upstream `ITERFORM/Ariadne` `dd_tui.cpp`): prompts entered while Ariadne is busy are queued (`queued: N · esc interrupts` on the prompt box border), steered into the active turn at the next tool-round boundary (`AgentEvent::Steered`), or started automatically when the turn finishes; `Esc`, `Ctrl+C`, and `/interrupt` clear any pending queue.
- **Slash commands**: `/retry` (re-run last prompt), `/interrupt` (stop turn and clear queue), `/turns [1..=256]` (adjust max tool-call iterations live), and `/mcp` (list configured MCP servers and live tool count).
- **Provider setup guide**: added [`docs/SETUP.md`](docs/SETUP.md) (featuring `ITERFORM/limbo` + MazeMaker first, plus copy-paste configs for llama.cpp, Ollama, LM Studio, vLLM, OpenRouter, and OpenAI-compatible endpoints) and linked it from `README.md`.

## [1.3.0] - 2026-12-27

### Added
- **Official ITERFORM Ariadne app logo & Windows icon**: bundled the ITERFORM Ariadne logo (`assets/ariadne.png`, `assets/ariadne-128.png`, multi-resolution `assets/ariadne.ico`), embedded into `ariadne.exe` on Windows via `winresource` (`crates/ariadne-tui/build.rs`), and embedded as favicon/header emblem in Web Mission Control (`dashboard.html`).
- **One-step Web Mission Control launching**: added `/web [port]` slash command inside the TUI (spawns server in background thread with free-port fallback and opens default browser), `ariadne web [ADDR|PORT]` CLI subcommand, and `--open` flag on `--serve`.
- **Separate non-blocking macOS workflow**: added `.github/workflows/macos.yml` (runs independently on `v*` tags and `workflow_dispatch`, attaching `ariadne-macos-aarch64` without delaying Windows or Linux CI/releases).
- **Documentation**: refreshed `README.md` with upstream-inspired layout, Rust branding, architecture Mermaid diagram, highlights, and quick-start guide.

### Changed
- **Upstream MazeMaker recall format**: formatted MazeMaker recall rows to match upstream C++ `ITERFORM/Ariadne` (`#id thought/turn MM-DD HH:MM  “user” → assistant`), stripping `session:` headers, `(sim ...)` clutter, and `_hint` entries.
- Formatted MazeMaker JSON arrays cleanly on ingest in `apply_agent_event` (so `❐` copy and `/save` export match display) and in Web Mission Control (`dashboard.html`).

### Fixed
- Stopped truncating `AgentEvent::MemoryRecalled.summary` at 2,000 characters in `agent.rs` so full ~4 KB MazeMaker JSON arrays parse and format reliably.
- Fixed `/plan` MazeMaker browse parameter name from `prefix` to `label_prefix` to match the live MazeMaker schema.

## [1.2.0] - 2026-12-27

### Added
- Tool output secret redaction (`redact_secrets`) scrubbing PEM private key blocks, `Bearer` tokens, and prefixed API keys (`sk-`, `ghp_`, `github_pat_`, `AKIA`, `xox*-`, `AIza`).
- Server `/props` capability probing (`ServerProps` / `probe_server_props`) for automatic vision gating and KV context window (`n_ctx`) fallback.
- Reasoning effort ladder (`off`/`low`/`medium`/`high`/`xhigh`/`max`/`ultra`), OpenRouter attribution headers (`HTTP-Referer`, `X-Title`), `model.extra` passthrough, `/effort [level]` slash command, and `DD_WIRE_TOTAL_MS` / `DD_MAX_TURNS` / `DD_REASONING_EFFORT` / `DD_NO_SOAK` env overrides.
- Retry-After total budget (`retry_after_total_ms`, default 240s) and raised cap default (300s).
- Aligned Unicode box-drawn Markdown tables in the TUI.
- Background post-turn memory soak (`MemoryConfig.auto_soak`, disabled via `DD_NO_SOAK`) asynchronously persisting redacted substantive turns to MazeMaker.
- `TapeWindow::rebase` / `Agent::rebase` with epoch advancement, plan/note retention, and new `/plan [show|clear|<text>]`, `/rebase [note]`, `/context`, and `/tab <name>` slash commands (plans persisted in MazeMaker as `ariadne:plan:<session>:<rev>`).
- Replay protection in `--serve` (`NonceCache` + `X-Ariadne-Nonce` / `X-Ariadne-Timestamp` skew enforcement returning `401 Unauthorized` on stale or replayed requests).
- `GET /api/desktop/snapshot` endpoint and collapsible Live Desktop Preview panel (manual snapshot, 3s auto-poll, full-size modal) in Web Mission Control (`dashboard.html`).

### Ops
- Persisted `desktopd` TCP-to-Unix bridge on `192.168.1.15` (`127.0.0.1:19443` → `desktop.sock`) as `ariadne-desktop-bridge.service` under `systemd --user`.

## [1.1.1] - 2026-12-27

### Added
- Read-only MazeMaker tools `mazemaker_get` (single/batch full-body lookup), `mazemaker_think` (spreading-activation graph traversal), and `mazemaker_browse` (label-prefix listing) matching the live MazeMaker MCP server schemas, with TUI card summaries and `ariadne tools` entries.

### Fixed
- Instant `Esc` / `Ctrl+C` interruption (≤50ms) during LLM prefill, SSE streaming (`llm.rs`), and `run_terminal` shell commands (`shell.rs` + shared interrupt handle in `app.rs`, killing the process tree immediately), plus immediate `interrupting...` status-bar feedback in `tui.rs`.
- Windows polish: UTF-16LE BOM clipboard encoding (`clip.exe`), UTF-8 `cmd.exe` (`chcp 65001` + `PYTHONUTF8`), bracketed multi-line paste (`\r\n`/`\r` → `\n`), key repeat on held keys, native `GetLocalTime` chat timestamps, CRLF matching/preservation in `edit_file` and `apply_patch`, transient `fs::rename` retry for Defender/indexer locks, and unquoted UTF-8 paths in `/api/git`.

## [1.1.0] - 2026-12-27

### Added
- All 7 exact upstream `ITERFORM/Ariadne` skins (`neural`, `sable`, `slate`, `amber`, `mint`, `graphite`, `paper`) with ground-color painting and persistent `<home>/state/skin.txt` storage.
- Upstream chat card chrome: `you · HH:MM:SS`, dashed `◈ thought` boxes with token/ms pill and 3-state `hide`/`tail`/`full` view (default `tail`), `⟁ ARIADNE ⟁` duration pill, square-cornered boxed tool cards (`┌ ▸ name ─── ✓ ms ┐`), boxed `◈ mazemaker` recall cards, closed `✗ error` cards, and centered `turn N` dividers.
- Clickable `❐` copy icons (with green `✓` flash) on every chat card and every fenced code block (`render_markdown_with_blocks`).
- Live MazeMaker `nodes · edges` corpus counts in the `tape · epoch N` sidebar (via non-blocking `mazemaker_health` probe), `verbosity` (`off`/`normal`/`on`) in `OPTIONS` and `/verbose`, and `ariadne` version/target under `about` in `OPTIONS`.

### Fixed
- Propagated MCP `isError: true` tool failures as `Err` in `maze.rs` and `mcp.rs`, stripped top-level `null` arguments in generic MCP `tools/call` requests, and updated `dashboard.html` to send `label` to `POST /api/maze/remember`.

## [1.0.1] - 2026-12-27

### Fixed
- Aligned `mazemaker_remember` MCP schema and handler (`crates/ariadne-tools/src/maze.rs`, `serve.rs`, `tui.rs`) with the live MazeMaker server (`content` required, optional `label`, `additionalProperties: false`; no longer sends unexpected `title` or `tags`, while still mapping legacy `title` input to `label`).
- Aligned `mazemaker_recall` MCP schema and handler with the live MazeMaker server (`limit` up to 50 plus optional `max_chars`, `scope`, and `rerank`, `additionalProperties: false`).

## [1.0.0] - 2026-12-27

### Added
- Initial Cargo workspace producing the `ariadne` executable (`crates/ariadne-tui`).
- Project documentation: `PLAN.md`, `README.md`, `CHANGELOG.md`, and `docs/PODS.md` (guidelines for reusing existing `desktopd`, inference, MazeMaker, and MCP pods).
- `ariadne-core`:
  - `Message`, `ToolCall`, and `ImageRef` OpenAI-compatible wire types.
  - `collapse_system_messages()` enforcing the single-head-system-message invariant.
  - `extract_tool_images()` for lifting `[[IMAGE <sha256> <mime> <base64>]]` markers out of tool text.
  - `drop_image_parts()` for non-vision endpoints with omission markers.
  - `AriadneHome` directory layout helper (`--home` / `DD_HOME`).
  - YAML `Config` loader (`serde_yaml_ng`) aligned with `examples/config.yaml` (`load`, `load_or_default`, `from_yaml_str`), including `model.vision`, `agent.system_prompt`, `desktop.tcp_addr`, `memory.auto_recall`, `Config::apply_env_overrides()`, and `expand_tilde()`.
  - Atomic JSON session persistence (`session.rs`): `save_session`, `load_session`, `list_sessions`, `validate_session_id`, `derive_title`, `AriadneHome::sessions()`, and `AriadneHome::gateway()`.
  - Size-rotated `Logbook` (`logbook.rs`: fresh `std::process::id()` per write, `Mutex`-protected rotation `.1..=.N`, `tail()`, zero busy-spin).
  - `WebPolicyConfig` (`web.allow_domains`, `web.deny_domains`) and `ToolsConfig` (`tools.disabled`, `tools.read_only`).
- `ariadne-desktop`:
  - `desktopd` protocol v1 constants (`PROTOCOL_VERSION = 1`, 1 MiB metadata cap, 8 MiB binary cap).
  - Bounded little-endian frame encoder and incremental `FrameReader` (validates lengths before allocation).
  - Complete `ErrorCode` enum (all 15 snake_case wire codes) and `ActionState` verification enum (`REJECTED | DISPATCHED | EXECUTED | VERIFIED | FAILED | UNKNOWN`).
  - `RequestEnvelope` / `ResponseEnvelope` / `DesktopError` serialization and `DesktopClient` trait seam.
  - One-request-per-connection transports: `UnixSocketClient` (`#[cfg(unix)]`) and cross-platform `TcpProxyClient` (for SSH-forwarded/remote `desktopd`).
  - Default socket path helper (`~/.local/share/ariadne-desktop/run/desktop.sock` on Linux).
- `ariadne-agent`:
  - `TapeWindow` (with `reset_to_head()`, `force_compact()`, prefix-stability `epoch()`, and configurable KV `set_watermark_pct()`) and `parse_window_refusal()` ported from upstream `ITERFORM/Ariadne` (`tape_window.hpp`/`tape_window.cpp`), with collapse-note merging and `estimate()`.
  - `StreamAccumulator` (`sse.rs`) folding OpenAI SSE chunks into assistant messages, reasoning traces, and fragmented tool calls.
  - `OpenAiClient` (`llm.rs`) using `reqwest` (`rustls-tls`) with pre-first-token retry ladder, `Retry-After` support, non-streaming JSON fallback, interrupt handling, and runtime `set_model()`.
  - `Agent` (`agent.rs`) loop shared by TUI and headless mode, with `extract_tool_images()`, `drop_image_parts()`, `restore_transcript()`, `compact()`, `set_model()`, `est_tokens()`, `epoch()`, `set_approval_hook()`, turn-start `recall_hook` (`MemoryRecalled`), window-refusal collapse recovery, and panic/output bounds.
- `ariadne-cron`:
  - Cross-platform `fs2`-locked atomic job store (`jobs.json`, `LOCK`, `outputs/<id>/`), strict `job_id` validation, schedule parser (`hourly`, `every:<secs>`, `daily:HH:MM`, `once:<unix>`), `cron_*` tools, live execution (`ariadne cron run` + 30s background ticker in `--serve`), and `ariadne cron` CLI.
- `ariadne-gateway`:
  - Cross-platform `fs2`-locked atomic device registry (`devices.json`, `LOCK`), CSPRNG token pairing (`getrandom`), SHA-256 hash-only storage, constant-time `verify_token()`, overflow-safe `verify_timestamp_skew()`, and device revocation.
- `ariadne-know`:
  - Local `SKILL.md` catalogue with BOM-safe YAML frontmatter parser, BM25F ranking (`name`/`tags`/`description`/`body` weights), trigger/tripwire `route()`, prior-boosted `search_with_priors()` wired into `skills_search` using `ariadne-learn` priors, and strictly path-contained `view()`.
- `ariadne-learn`:
  - Cross-platform multi-instance safe shared `Ledger` (`fs2` exclusive file lock on `LOCK`, CRC32C-framed multi-segment journal rotation `seg-NNNNNNNN.jnl` with configurable `open_shared_with_segment_bytes()`, Beta(1,1)-shrunk `Stats::priors()`, atomic `snapshot.json` compaction via `compact_snapshot()` / `ariadne learn compact`, torn-tail recovery, explicit error propagation in `merge_into_main()` before removing `PENDING_MERGE`, always-fresh stats after `catch_up()`, and multi-thread concurrency soak test).
- `ariadne-tools`:
  - `ToolEntry`, `ToolGate` (`tools.disabled`, `--read-only` mutating-tool guard), `ToolRegistry` (`openai_tools()`, `apply_gate()`, panic-contained `execute()`), and JSON schemas for all tools.
  - Executable `desktop_*` tool handlers (`desktop_tools.rs`) forwarding to `desktopd` with null-stripping and PNG binary → `[[IMAGE ...]]` conversion.
  - Cross-platform `fs_tools` (`read_file`, atomic `write_file`, exact-match `edit_file`, sorted `list_dir`, bounded recursive `grep_files`), `patch_apply` (all-or-nothing multi-file V4A patch tool `apply_patch`), `vision` (`view_image` with MIME sniffing and marker-spoof sanitization), `web` (SSRF-hardened `web_fetch` with `WebsitePolicy` domain allow/deny rules, `IpAddr::to_canonical()`, no redirects, HTML-to-text), `mcp` (generic Streamable HTTP MCP client with `${VAR}` expansion, CTL header checks, and `tools/list` discovery), `maze` (`MazeClient` HTTP/MCP client for `mazemaker_recall`/`mazemaker_remember` with `/health` probe and CTL-safe `Mcp-Session-Id`), and `shell` (`run_terminal` with expanded secret env filtering, timeouts, process-tree cleanup, output caps, and destructive-command guard).
- `ariadne-tui`:
  - Full `ariadne` executable: interactive `ratatui` TUI cloned to match upstream C++20 `ITERFORM/Ariadne` (`ui.hpp`/`ui.cpp`) — exact `neural` RGB hex palette (`#B026FF`/`#F000FF`/`#DA70D6`/`#FFBF00`/`#39FFB6`/`#10051C`), upstream top tab bar (`ARIADNE` / `C++` / `AGENTS` / `OPTIONS`) with mouse clicks and `F1`–`F4` / `Alt+1`–`4` switching, centered 3-stop RGB gradient `kLogo` splash (`⟁ The maze opens. The cortex remembers.`), rounded `⟁ ARIADNE ⟁` response cards, `▍ you` markers, 4-box right sidebar (`session`, `engine` with live `gen`/`prefill` `t/s` + sparkline + `▰▰▱▱` bar, `tape · epoch N` with `window`/`reuse %`/`history`/`tools`/`maze`/`code 10 grammars`, `tools · N`), `◇ ❯ ` rounded prompt box, animated `⟪◉ weaving synapses ◉⟫` bottom status bar, syntax-highlighted Markdown (`markdown.rs`), 4 switchable skins (`neural`, `ember`, `matrix`, `mono`, cycle with `Ctrl+L`), reasoning toggle (`Ctrl+R`), interrupt (`Esc`/`Ctrl+C`), clipboard `/copy`, transcript export `/save <path>`, `/learn`, `/pin <note>`, `/cron`, `/gateway`, `/model <name>`, `/help`, `/status`, `/tools`, `/skin`, `/maze`, `/reasoning`, `/clear`, and `/quit`.
  - Built-in OpenAI-compatible `--serve <ADDR>` HTTP server (`serve.rs`) with embedded dark-mode **Web Mission Control UI** (`GET /`, `dashboard.html` with `Ctrl+V` screenshot vision paste/upload, Voice Mic input via Web Speech API, live Git status & colored diff viewer, upstream `/v1/models` switcher dropdown, multi-turn chat, Browser ↔ TUI `save_session` continuity, collapsible reasoning traces, Stop/New Chat/Export `.md`, safe Markdown + code copy, live tool-call SSE pills, Doctor latency badges, interactive Cron/Gateway/MazeMaker/Learn/Skills Browser & Router CRUD, clickable session transcript modal, and active tool chips), auth-protected `/api/overview`, `/api/doctor`, `/api/models`, `/api/git`, `/api/sessions/<id>`, `/api/gateway/{pair,revoke}`, `/api/cron/{create,action}`, `/api/maze/{recall,remember}`, `/api/learn/{pin,compact}`, `/api/skills/{route,view/<name>}`, `/health`, `/v1/models`, `/v1/chat/completions` (true multi-turn history, multimodal `image_url`, per-request `model`, `stream: true` SSE with `ariadne_event` tool/reasoning deltas), connection cap, rotating `Logbook`, and constant-time Bearer auth (`--serve-key` + paired `ariadne-gateway` device tokens).
  - Subagent delegation (`delegate_task`) sharing the parent's `AtomicBool` interrupt flag with non-nesting child registry.
  - Persistent TUI prompt history (`<home>/state/history.txt`, flattened single-line), `Tab` slash-command autocomplete, floating `F5` help/keybind modal, inline `/doctor` live pod latency probe, `/compact` manual tape compaction, `/confirm` (`--confirm`) interactive `[y/N]` mutating-tool approval bar, and multi-line input (`Shift+Enter` / `Alt+Enter`) with dynamic height and vertical scrolling.
  - Headless mode (`ask` / `-p` / piped stdin, logged to `Logbook`), CLI overrides (`--home`, `--base-url`, `--model`, `--api-key`, `--resume`, `--desktop`, `--read-only`, `--confirm`, `--no-vision`), `init [--force]`, `status`, `doctor` (live LLM/MazeMaker/`desktopd` latency probes + local store health), `logs [N]`, `tools`, `learn`, `skills` (`list | search | route | view`), `cron`, `gateway`, `sessions`, and `desktop-health`.
  - Cross-crate behavioral parity integration test suite (`crates/ariadne-tui/tests/parity.rs`).
- `.github/workflows/ci.yml`: Windows + Linux CI matrix (`cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, release `ariadne` build).
- `.github/workflows/release.yml`: tag-triggered (`v*`) GitHub Release workflow building `ariadne-linux-x86_64`, `ariadne-windows-x86_64.exe`, and `SHA256SUMS.txt`.
- `.gitattributes`: consistent LF line endings across Windows and Linux checkouts.
- `examples/config.yaml`: starter configuration template (updated with `model.vision` and `desktop.tcp_addr`).
- Unit tests across all workspace crates.
