# Upstream sync tracker (ITERFORM/Ariadne RC-0.3.0)

Keeps the Rust rewrite aligned with the C++ reference. The upstream `RC-0.3.0`
ref is a moving branch, not an immutable tag. Record exact SHAs for every audit.

## Current reviewed snapshot

| Repository | Ref | Commit | Commit subject |
|---|---|---|---|
| Upstream | `ITERFORM/Ariadne:RC-0.3.0` | `4b02cc65b4608f86d259c442492efe9878ebd68c` | Complete the autonomous execution loop |
| Rust rewrite | `mwbreur/ariadne-rust-rewrite:main` | `9e8237b6533bfac6970b18b90c0418b0a2fb6f68` | feat(#88): Wave 12 — continuation-aware anchoring, standing memories & recall contract (#111) |

**Audit refresh date:** 2027-01-01

- [Upstream branch](https://github.com/ITERFORM/Ariadne/tree/RC-0.3.0)
- [Upstream W17 plan](https://github.com/ITERFORM/Ariadne/blob/RC-0.3.0/docs/PLAN-AUTONOMOUS-LOOP.md)
- [Upstream parity contract](https://github.com/ITERFORM/Ariadne/blob/RC-0.3.0/docs/PARITY.md)
- [Rust main](https://github.com/mwbreur/ariadne-rust-rewrite/tree/main)

## Completed Rust parity waves

The following previously tracked implementation issues are closed. Closure is recorded
as implementation work merged; it does not replace release-time or live integration
verification.

| Issue | Area | Current disposition |
|---|---|---|
| #59 | Cron execution pipeline | Closed; script, prompt/skills, locking, arbitration and watchdog work merged. |
| #60 | Delegation | Closed; bounded batch and two-hop delegation merged. |
| #61 | Server slots/metrics | Closed; live monitoring merged in PR #102; verify against a live server. |
| #62 | Context/tape and learning lifecycle | Closed; merged implementation. |
| #63 | Session persistence/resume | Closed; merged implementation with documented local transcript fallback. |
| #64 | Desktop W20 tools/perception | Closed; merged implementation. |
| #89 | Learning call-rhythm wait budget | Closed; merged implementation. |
| #90 | Desktop warm-frame poller | Closed; merged implementation. |
| #88 | Continuation-aware anchoring and standing memories | Closed; merged in PR #111. |

## Remaining parity work

| Issue | Area | Status |
|---|---|---|
| #94 | W17 autonomous execution loop | Open. The Rust execution fabric exists, but model-proposed graph submission, task-level acceptance verification, journal-backed replanning/resume and verified-outcome learning still require contract-by-contract proof and implementation. |
| #95 | Layered and deferred deep recall | Open. Continuation anchoring and standing memories are merged, but the wider layered recall, deferred deep-required wait and bounded mid-turn topic-shift recall are not yet demonstrated. |
| #112 | Dedicated `/tools <name>` schema modal | New UI parity issue; current behavior is a transcript notice rather than a dedicated modal. |

## Other upstream changes and product-boundary decisions

- `539f98c` Atlas Panel is a standalone C++ GLFW/OpenGL viewer. It is not automatically a parity requirement for the Rust CLI/TUI; reconsider only if the ecosystem roadmap explicitly requires a Rust-native panel.
- C++ Makefile/install-only changes are not Cargo parity requirements.
- Per-job `job.provider` routing is not a missing upstream parity feature: upstream ignores it. Rust's provider routing is an intentional superset, not a compatibility defect.
- External Telegram/Discord/email cron delivery adapters are not part of the current upstream shipped product contract. Do not mark their absence as a Rust parity failure.

## Audit rules

1. Fetch both branch heads and record full 40-character SHAs and the audit date.
2. Read upstream parity docs, relevant plans, source and tests at the pinned upstream SHA.
3. Compare observable contracts: tool names/schemas, config keys/defaults, CLI/API behavior, persistence, protocols, error semantics and supporting-service integrations.
4. Map every claim to Rust source and automated tests. Similar names or architecture do not prove equivalence.
5. Classify each row as Equivalent, Improved, Partial, Missing or Intentionally Excluded.
6. Recheck open issues before filing; update or close stale findings rather than duplicating them.
7. Do not change compatibility-sensitive interfaces without explicit migration/versioning and integration tests.
8. Do not claim test verification unless the exact commands and results were actually run. Record live MazeMaker, terminal, cron multi-process and GPU tests separately.
9. When either branch moves, append a dated snapshot and refresh affected matrix/audit claims.

## Snapshot history

| Date | Upstream SHA | Rust SHA | Notes |
|---|---|---|---|
| 2027-01-01 | `4b02cc65b4608f86d259c442492efe9878ebd68c` | `476025a14fd1761b0ffbcdf333ca423d55b4fcf4` | Earlier W17/deep-recall audit; no full test suite run. |
| 2027-01-01 | `4b02cc65b4608f86d259c442492efe9878ebd68c` | `9e8237b6533bfac6970b18b90c0418b0a2fb6f68` | Reconciled merged waves #59–#64 and #88–#90; #94/#95 remain open; #102/#111 merged. |
