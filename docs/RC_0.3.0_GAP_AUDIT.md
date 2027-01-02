# RC-0.3.0 parity gap audit

**Reference:** moving branch `ITERFORM/Ariadne@RC-0.3.0`  
**Upstream snapshot reviewed:** `4b02cc65b4608f86d259c442492efe9878ebd68c`  
**Rust snapshot reviewed:** `1328d0d5b8999bd139b2f4826906bae7d7d7ac74` (main, after PR #130)  
**Audit date:** 2027-01-02

This is a focused gap ledger, not a claim that the Rust project is incomplete overall. The Rust rewrite has substantial independent implementation work. The requirement is behavioral and integration compatibility with the original Ariadne ecosystem: reuse existing contracts and services, do not invent incompatible Rust-only protocols, and do not duplicate systems that already exist.

The upstream reference is a branch and can move. These findings must be revalidated against the exact SHAs above before implementation or release sign-off. See [UPSTREAM_SYNC.md](UPSTREAM_SYNC.md).

## Resolved parity work — do not reopen as gaps

### 1. W17 autonomous execution loop — #94 (RESOLVED, PR #116)

Upstream marks the closed autonomous loop implemented and verified (`docs/PLAN-AUTONOMOUS-LOOP.md`). The Rust rewrite now ships the full user-visible workflow:

- Model-proposed structured execution graph via the `propose_execution_graph` tool interface; the agent intercepts it before registry dispatch and answers on the original call id with the structured round result (task id, graph digest, revision number, terminal state, per-criterion verification).
- Runtime-owned task identity and trusted capability grants — proposal-side grants are stripped fail-closed.
- Durable graph revisions (`GraphRevisionAccepted` WAL event) and journal-backed resume/replanning via `resume_task_id`.
- Task-level acceptance criteria (`task:all_committed`, `result:<node>:ok`, shell-free `invariant:...`) beyond node success, driving the terminal state with a bounded, explainable replan path on failure.
- Committed-node immutability: resume replays committed nodes from the journal with zero side effects (counter-tested); `replaces` targets failed nodes only.
- Verified outcomes feed learning through `ariadne-learn::task_outcome` (ingestion gate requires journal task id + graph digest; drafts ride the Reviewer/probation/kill-switch/daily-cap path); agent-thread producer hook fires only for executed rounds.
- Lab hypotheses derived from journaled bottlenecks with cited event seqs (`ariadne-lab::derive`, `ariadne lab derive --journal`).

Requirement-by-requirement mapping with test names: [PARITY_MATRIX.md](PARITY_MATRIX.md) §7. Both W17 follow-up deviations (#117 async queue sink and #118 `ExperimentProposed` WAL publication + runner seeding) are now resolved. Tests: 7 proposal-schema, 10 coordinator round-result/resume/replacement, verifier grammar + WAL-crash recovery, 4 learn-ingestion, 5 lab-derive/publish, and 2 agent intercept/hook; workspace gate (clippy `-D warnings` + full test suite) green.

### 2. Layered and deferred deep recall — #95 (RESOLVED, PR #114)

Upstream `docs/PARITY.md` describes one wide whole-body recall split into semantic layers, memory-head context with graph neighbours, a bounded recall budget, a `knowledge.deep_required` path that waits for delayed recall before finalizing, and a bounded mid-turn recall on topic shift. The Rust rewrite ships this as Wave 13: the `deep.rs` orchestrator (61 tests), McpPod wiring, turn-start wait budget, the `before_final` hook with a once-per-turn guard, round-boundary delivery, and end-turn prefetch in the agent loop. MazeMaker request/response semantics are preserved; no second memory backend was introduced.

### 3. Cron execution pipeline — #59 (RESOLVED, PRs #70, #104)

- Full pipeline in `27286b7` (PR #104): provider routing, pre-run scripts with path confinement and bounded execution, cron skills/prompt composition, scheduler tick locking, active-turn arbitration, watchdog timeouts, auditable output/error handling.
- `[SILENT]` suppression with an auditable record in `007240f` (PR #70); partial persistence failures surfaced and recorded (`fac02db`).

The remaining known limitation is local-output persistence breadth; it does not make the pipeline "missing".

### 4. Delegation depth and batch behavior — #60 (RESOLVED, PR #98)

Bounded two-hop batch delegation in `crates/ariadne-tui/src/app.rs`: `DelegationConfig` (enabled, max_batch=32, max_depth=2, max_concurrent, call_timeout_secs), a per-tree LaneGate semaphore bounding concurrent lanes, a watchdog copying the root interrupt down the chain and enforcing the per-call deadline, stable task-order results that keep successful lanes on partial failure, parent tool gate + tripwire re-applied at every hop (no laundering through grandchildren), hard depth ceiling with explicit refusal, and full join inside `std::thread::scope` so no workers or children outlive a call. Tests: `app::tests::delegate_*`.

### 5. Context/session/desktop waves — #62, #63, #64, #88, #89, #90 (RESOLVED)

- #62 demand-channel tape context + reasoning spill (PR #107, `3c7379c`).
- #63 dd-key session persistence + `harness.jsonl` resume fallback (PR #108, `a89650c`) with one documented deviation: the upstream final MazeMaker-label resume fallback is replaced by local transcript reconstruction because the Rust MCP memory client exposes no label-prefix lookup.
- #64 `<desktop-live>` perception, auto-observe, atomic `desktop_act` (PR #109, `ecfe148`).
- #88 continuation-aware anchoring, standing memories, recall contract (PR #111, `9e8237b`).
- #89 call-rhythm wait budget (PR #106, `5ca3f0b`).
- #90 desktop warm-frame poller — `frame_watcher`, shared parse, perceiver wiring (PR #110, `f062edd`), landing upstream `686bac7`.

### 6. Live monitoring and tool schema modal — #61, #112 (RESOLVED)

- Live `/slots` + `/metrics` polling panel: `crates/ariadne-tui/src/server_status.rs` (fixture parsing, missing-field tolerance, malformed-input rejection) polled through `serve.rs`. A live-server compatibility probe is still required at release sign-off — automated fixture tests do not replace it.
- Dedicated `/tools <name>` schema modal: read-only overlay with name/description/required fields/property types/full input schema, scrolling and narrow-window clamping (PR #115, `74ac437`).

### 7. Issue #128 parity audit hardening — PRs #127, #129, #130 (RESOLVED / DOCUMENTED)

- **Context & tape calibration (`v1.8.2`, PR #127)**: calibrated `on_call` server token tracking, `compression.*` watermarks, injected memory-note stripping, blank/`length`/`wire_cut` recovery, and live sidebar updates.
- **Web Mission Control theme & SSE telemetry (PR #129)**: Mazemaker-docs dark/light theme, sidebar workspace, live `metrics` + `window_adjusted` SSE events.
- **Security, fabric, tool, memory, transport & cron fixes (PR #130)**: `serve.api_key`/`DD_SERVE_KEY`, non-loopback key refusal, off-loopback cleartext `403`, `/health/detailed`, `409 busy` guard, scoped gateway tokens (`chat`/`memory`/`tools`/`admin`), fail-closed empty `fabric_grants`, capability aliases + `expires_at_ns` + unbounded `budget: 0`, mixed-batch proposal refusal, non-empty criteria + resume immutability checks, `apply_patch` `allow_delete` gate, `read_file` paging + `mem://`/`skill://` URIs, delegate safe default toolsets, all 22 `desktop_*` contracts classified, symlinked skills following with cycle detection, `knowledge.deep_*` alias merge, `in_window` dedup, `reasoning_effort: "off"`, `wire_cut` emission, and 5-field UTC cron expressions.
- **Intentional / unported architectural differences** (now accurately marked `Partial` or `Missing` in [PARITY_MATRIX.md](PARITY_MATRIX.md)): single-binary CLI, JSON-in-CRC32C learn frames vs C++ binary frames, execution/lab journal cross-format, gateway relay/E2E/QR protocol, background delegate jobs, full retrieval-rebase + sidekick prewarm `TapeEngine`, and standalone C++ GLFW+GL Panel binary.

## Corrections to the previous audit

### Per-job provider routing is not a parity gap

The upstream RC-0.3.0 parity documentation explicitly says per-job provider routing, smart routing and credential pools are not modeled on the upstream wire, and that `job.provider` is ignored. Rust's lack of this behavior must not be reported as a missing parity feature. Existing `job.model` and `job.base_url` behavior should remain as documented.

### `[SILENT]` must be described accurately

Rust recognizes the exact `[SILENT]` marker and suppresses the session record while retaining the output file and auditable job state. Upstream uses the marker to suppress delivery. The current upstream does not provide the external platform sender adapters (for example Telegram/Discord/email) as a shipped delivery implementation. Do not report those adapters as a Rust parity gap. Keep the distinction between local record suppression and delivery suppression explicit, and test the actual observable behavior.

### Baseline terminology and stale references

- `RC-0.3.0` is a moving branch, not an immutable Git tag.
- Earlier audits used older Rust snapshots (`476025a`, before the Wave 12–13 merges) and must not be used as current evidence.
- `docs/UPSTREAM_SYNC.md` is now the canonical place to record exact source SHAs and audit dates.
- Claims of parity require source and test evidence; names that sound similar are not proof of contract equivalence.

## Verification limits

The resolved items above cite merged implementations and their workspace test/CI evidence (clippy `-D warnings` + `cargo test --workspace` green on each merged PR). Still outstanding as manual verification: live MazeMaker server integration, live `/slots`+`/metrics` probe against a real server, cron multi-process behavior under load, interactive terminal checks, and GPU-backed workloads. Do not treat any remaining item in [PARITY_MATRIX.md](PARITY_MATRIX.md) as fixed until implementation and relevant tests are run and the evidence is recorded.
