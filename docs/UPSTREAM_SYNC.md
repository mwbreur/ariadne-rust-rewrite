# Upstream synchronization record

This file is the source-of-truth for parity audit baselines. `ITERFORM/Ariadne`'s `RC-0.3.0` is a **moving branch**, not an immutable tag. Every audit must record both repositories' exact commit SHAs and its date.

## Current reviewed snapshot

| Repository | Ref | Commit | Commit subject |
|---|---|---|---|
| Upstream | `ITERFORM/Ariadne:RC-0.3.0` | `4b02cc65b4608f86d259c442492efe9878ebd68c` | Complete the autonomous execution loop |
| Rust rewrite | `mwbreur/ariadne-rust-rewrite:main` | `476025a14fd1761b0ffbcdf333ca423d55b4fcf4` | docs: add discussion templates and README invitation (#93) |

**Audit date:** 2027-01-01

- [Upstream branch](https://github.com/ITERFORM/Ariadne/tree/RC-0.3.0)
- [Upstream W17 plan](https://github.com/ITERFORM/Ariadne/blob/RC-0.3.0/docs/PLAN-AUTONOMOUS-LOOP.md)
- [Upstream parity contract](https://github.com/ITERFORM/Ariadne/blob/RC-0.3.0/docs/PARITY.md)
- [Rust main](https://github.com/mwbreur/ariadne-rust-rewrite/tree/main)

## Rules for refreshing

1. Fetch the current upstream `RC-0.3.0` branch head and Rust `main` head. Record their full 40-character SHAs and the audit date before comparing.
2. Read upstream `docs/PARITY.md`, relevant plans, source and tests at that exact upstream SHA. Do not infer behavior from README summaries alone.
3. Compare externally observable contracts: tool names and schemas, configuration keys/defaults, CLI/API behavior, persistence formats, protocols, error semantics and supporting-service integrations.
4. Map each upstream behavior to Rust source and automated tests. Similar names or architecture alone do not establish parity.
5. Classify each row as Equivalent, Improved, Partial, Missing or Intentionally Excluded. A feature absent upstream cannot be a Rust parity gap.
6. Recheck linked open issues before creating new ones. Update or close stale findings instead of duplicating them.
7. Do not change compatibility-sensitive interfaces without explicit migration/versioning and integration tests. Keep security, approvals, journaling, cancellation and resource bounds intact.
8. Do not claim test verification unless the exact commands and results were actually run. Include live MazeMaker, terminal, cron multi-process and GPU tests where relevant.
9. When either branch moves, append a dated snapshot below and refresh affected matrix/audit claims.

## Snapshot history

| Date | Upstream SHA | Rust SHA | Notes |
|---|---|---|---|
| 2027-01-01 | `4b02cc65b4608f86d259c442492efe9878ebd68c` | `476025a14fd1761b0ffbcdf333ca423d55b4fcf4` | Refreshed W17 and deep-recall review; corrected provider-routing and `[SILENT]` classifications. No build/test suite run. |
