# RC-0.3.0 parity gap audit

**Reference:** moving branch `ITERFORM/Ariadne@RC-0.3.0`  
**Upstream snapshot reviewed:** `4b02cc65b4608f86d259c442492efe9878ebd68c`  
**Rust snapshot reviewed:** `9e8237b6533bfac6970b18b90c0418b0a2fb6f68`  
**Audit refresh date:** 2027-01-01

This is a focused gap ledger, not a claim that the Rust project is incomplete overall.
The requirement is behavioral and integration compatibility with the original Ariadne
ecosystem: reuse existing contracts and services, avoid incompatible Rust-only protocols,
and do not duplicate systems that already exist.

The upstream reference is a moving branch. Revalidate findings against the exact SHAs
above before implementation or release sign-off. See [UPSTREAM_SYNC.md](UPSTREAM_SYNC.md).

## Confirmed or strongly indicated parity work

### 1. W17 autonomous execution loop — #94

Upstream now documents the autonomous execution loop as implemented and verified. Its
contract includes:

- Model proposal of a structured execution graph through the compatible agent/tool interface.
- Runtime-owned task identity, workspace, source revision and capability grants; model-authored grants are not trusted.
- Durable graph revisions and journal-backed resume/replanning.
- Task-level acceptance criteria, beyond individual tool/node success.
- Safe handling of committed nodes and ambiguous external side effects.
- Verified task outcomes feeding learning, and verified bottlenecks producing journaled lab hypotheses.
- Sandboxed baseline/candidate lab runs and explicit operator approval before promotion.

The Rust execution fabric is substantial, and ordinary tool-call batches are coordinated.
However, that is not by itself proof of the complete W17 proposal, task-level verification,
replan/resume and verified-learning workflow. Map each upstream requirement to Rust source
and tests before coding. Reuse existing Rust infrastructure; do not introduce a parallel
orchestration loop. See #94 for the implementation checklist.

### 2. Layered and deferred deep recall — #95

Upstream `docs/PARITY.md` describes:

- One wide whole-body recall (24 rows) split into semantic layers.
- Memory-head context, graph neighbours and extracted facts.
- A bounded recall budget of approximately 2,500 tokens.
- A `knowledge.deep_required` path that waits for delayed recall before finalizing a response.
- A bounded mid-turn recall when the topic materially shifts.

Rust now has continuation-aware anchoring, standing-memory notices and a MazeMaker
turn-start recall hook. These are meaningful improvements, but the inspected application
path still uses a narrow fixed retrieval limit and does not demonstrate the complete
layered/deferred workflow. Preserve MazeMaker request/response semantics and the #88
continuity/scoring work. Do not introduce a second memory backend.

## Completed work — do not reopen as duplicate gaps

### Cron execution pipeline — #59

Merged work covers pre-run scripts with path confinement and bounded execution, cron
skills/prompt composition, scheduler tick locking, active-turn arbitration, watchdog
timeouts and auditable output/error handling. Keep the remaining local-output persistence
limitation explicit where applicable; do not describe the whole cron pipeline as missing.

### Delegation — #60

Merged work provides bounded batch/two-hop delegation, concurrency limits, watchdogs,
cancellation propagation, inherited tool gates and explicit depth refusal. Preserve those
resource and security bounds.

### Live server monitoring — #61

PR #102 adds live `/slots` and `/metrics` monitoring. Keep a live-server compatibility
probe in release verification; do not list the feature as unimplemented.

### Context, session and desktop waves — #62, #63, #64, #88, #89, #90

These issues are closed and their implementation PRs are merged. In particular #88 adds
continuation-aware anchoring and standing memories, #89 adds call-rhythm wait budgeting,
and #90 adds desktop warm-frame polling. Their closure does not prove all W17 or deep
recall requirements are complete.

## Smaller UI parity gap

### Dedicated `/tools <name>` schema modal — #112

Current Rust behavior renders tool details as transcript notices rather than the
dedicated schema modal. This is a smaller UI parity item, tracked separately from the
runtime gaps.

## Corrections to previous audit claims

### Per-job provider routing is not a parity gap

Upstream RC-0.3.0 ignores `job.provider`; per-job provider routing and credential pools
are not modeled in its shipped wire contract. Rust's provider routing is an intentional
superset, not a missing parity feature. Preserve existing `job.model` and
`job.base_url` behavior.

### `[SILENT]` must be described accurately

Rust recognizes the exact `[SILENT]` marker and suppresses the session record while
retaining the output file and auditable job state. Upstream uses the marker to suppress
delivery. External platform sender adapters are not part of the current upstream shipped
delivery implementation. Keep local record suppression and delivery suppression distinct.

### Baseline terminology

- `RC-0.3.0` is a moving branch, not an immutable Git tag.
- The previous audit used an older Rust snapshot and must not be used as current evidence.
- `docs/UPSTREAM_SYNC.md` is the canonical source for exact source SHAs and audit dates.
- Claims of parity require source and test evidence; similar names are not proof of contract equivalence.

## Verification limits

This refresh reconciles merged PRs, current source and documentation. It does **not**
claim that live MazeMaker integration, live upstream server compatibility, cron
multi-process behavior, interactive terminal UX, or GPU-backed workloads were executed
during this documentation update. Do not treat any remaining gap as fixed until the
implementation and relevant tests are run and evidence is recorded.
