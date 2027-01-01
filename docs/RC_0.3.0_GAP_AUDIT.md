# RC-0.3.0 parity gap audit

**Reference:** moving branch `ITERFORM/Ariadne@RC-0.3.0`  
**Upstream snapshot reviewed:** `4b02cc65b4608f86d259c442492efe9878ebd68c`  
**Rust snapshot reviewed:** `476025a14fd1761b0ffbcdf333ca423d55b4fcf4`  
**Audit date:** 2027-01-01

This is a focused gap ledger, not a claim that the Rust project is incomplete overall. The Rust rewrite has substantial independent implementation work. The requirement is behavioral and integration compatibility with the original Ariadne ecosystem: reuse existing contracts and services, do not invent incompatible Rust-only protocols, and do not duplicate systems that already exist.

The upstream reference is a branch and can move. These findings must be revalidated against the exact SHAs above before implementation or release sign-off. See [UPSTREAM_SYNC.md](UPSTREAM_SYNC.md).

## Confirmed or strongly indicated parity work

### 1. W17 autonomous execution loop — #94

Upstream now marks the closed autonomous loop implemented and verified. The contract includes:
- Model proposal of a structured execution graph through the compatible agent/tool interface.
- Runtime-owned task identity, workspace, source revision and capability grants; model-authored grants are not trusted.
- Durable graph revisions and journal-backed resume/replanning.
- Task-level acceptance criteria, beyond individual tool/node success.
- Safe handling of committed nodes and ambiguous external side effects.
- Verified task outcomes feeding learning, and verified bottlenecks producing journaled lab hypotheses.
- Sandboxed baseline/candidate lab runs and explicit operator approval before promotion.

The inspected Rust agent/coordinator seam has a strong execution fabric, but the coordinator constructs graphs from ordinary model tool-call batches. That is not by itself proof of the complete W17 proposal, task-level verification, replan/resume and verified-learning workflow. Map each upstream requirement to Rust source and tests before coding; reuse existing Rust infrastructure and avoid a parallel orchestration loop.

### 2. Layered and deferred deep recall — #95

Upstream `docs/PARITY.md` describes:
- One wide whole-body recall (24 rows) split into semantic layers.
- Memory-head context, graph neighbours and extracted facts.
- A bounded recall budget of approximately 2,500 tokens.
- A `knowledge.deep_required` path that waits for delayed recall before finalizing a response.
- A bounded mid-turn recall when the topic materially shifts.

The Rust app has a turn-start MazeMaker recall hook, but the inspected path uses a narrow fixed retrieval limit and does not demonstrate the complete layered/deferred workflow. Preserve MazeMaker request/response semantics and the existing #88 continuity/scoring work. Do not introduce a second memory backend.

### 3. Cron execution parity

The current gap audit and upstream parity documentation support further work on:
- Pre-run scripts with path confinement, bounded execution, process-group cancellation and safe output handling.
- Cron-specific skills injection and prompt context.
- A cross-process non-blocking scheduler tick lock.
- Shared active-turn arbitration so cron does not interleave with an interactive turn on a single-sequence endpoint.
- Per-job watchdog/timeouts and durable timeout outcomes.

Verify each item against current Rust code and tests before implementation. Keep concurrency and resource use bounded.

### 4. Delegation depth and batch behavior — RESOLVED (#60)

Bounded two-hop batch delegation is implemented in `crates/ariadne-tui/src/app.rs`: `DelegationConfig` (enabled, max_batch=32, max_depth=2, max_concurrent, call_timeout_secs), a per-tree LaneGate semaphore bounding concurrent lanes, a watchdog copying the root interrupt down the chain and enforcing the per-call deadline, stable task-order results that keep successful lanes on partial failure, parent tool gate + tripwire re-applied at every hop (no laundering through grandchildren), hard depth ceiling with explicit refusal, and full join inside `std::thread::scope` so no workers or children outlive a call. Tests: `app::tests::delegate_*` (depth ceiling, batch ceiling/ordering, partial failure, watchdog deadline/interrupt, pre-interrupted no-workers, gate+tripwire inheritance).

### 5. Smaller UI/observability differences

- Live `/slots` and `/metrics` polling panel.
- Dedicated schema modal for `/tools <name>`; current Rust behavior is a transcript notice.

These are smaller than the execution and recall gaps, but should remain visible in the parity plan.

## Corrections to the previous audit

### Per-job provider routing is not a parity gap

The upstream RC-0.3.0 parity documentation explicitly says per-job provider routing, smart routing and credential pools are not modeled on the upstream wire, and that `job.provider` is ignored. Rust's lack of this behavior must not be reported as a missing parity feature. Existing `job.model` and `job.base_url` behavior should remain as documented.

### `[SILENT]` must be described accurately

Rust recognizes the exact `[SILENT]` marker and suppresses the session record while retaining the output file and auditable job state. Upstream uses the marker to suppress delivery. The current upstream does not provide the external platform sender adapters (for example Telegram/Discord/email) as a shipped delivery implementation. Do not report those adapters as a Rust parity gap. Keep the distinction between local record suppression and delivery suppression explicit, and test the actual observable behavior.

### Baseline terminology and stale references

- `RC-0.3.0` is a moving branch, not an immutable Git tag.
- The previous audit used old upstream and Rust snapshots and must not be used as current evidence.
- `docs/UPSTREAM_SYNC.md` is now the canonical place to record exact source SHAs and audit dates.
- Claims of parity require source and test evidence; names that sound similar are not proof of contract equivalence.

## Verification limits

This documentation refresh is based on source inspection at the SHAs recorded above. It did **not** run the Rust workspace test suite, live MazeMaker integration, cron multi-process tests, interactive terminal checks, or GPU-backed workloads. Do not treat any listed gap as fixed until implementation and relevant tests are run and the evidence is recorded.
