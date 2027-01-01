# Upstream sync tracker (ITERFORM/Ariadne RC-0.3.0)

Keeps the Rust rewrite aligned with the C++ reference. Local mirror: `/home/michiel/projects/ariadne-src`
(remote `origin` = https://github.com/ITERFORM/Ariadne.git, branch `RC-0.3.0`). Refresh with
`git -C /home/michiel/projects/ariadne-src fetch origin` and update the tables below.

## Checkpoints

| When (UTC) | Upstream RC-0.3.0 tip | Notes |
|---|---|---|
| 2026-12-31 ~17:00 | `358f664` feat(learn): call-rhythm fold | Baseline the rewrite's open issues were filed against |
| 2027-01-01 ~14:00 | `63cb367` Config update | Current tip; 9 commits ahead of baseline |

## Delta since baseline (`358f664..63cb367`) and disposition

| Upstream | Subject | Disposition in the Rust rewrite |
|---|---|---|
| `539f98c` | feat(panel): atlas Panel binary — GLFW+GL 3D telemetry viewer | Standalone C++ GUI tool; no open issue covers it. Candidate for a future parity wave; not blocking. |
| `7983048` | build(makefile): TEST_BINS guard | C++ build system only — N/A to Cargo. |
| `2e32ba5` | build(install): make install whole tree | C++ build system only — N/A to Cargo. |
| `94a8a95` | feat(learn): call rhythm gains a wait budget | **Landed** — `ariadne-learn::guidance` (`call_rhythm`, duration ring in `ToolStats`) under #89. |
| `890f301` | fix(learn): wait budget stops at timeout ceiling | **Landed** — same module, ceiling fallback (median alone at ≥120 s tail) under #89. |
| `686bac7` | feat(desktop): warm-frame poller so perceive_turn() reads a fresh frame | Builds on the `<desktop-live>` perception being ported under **#64** (worktree `arw-desktop`, branch `feat/desktop-w20`). #64 cites only `43bbd5a, 62b7b5a, d7a86a3, 9d90693`; the poller is a declared follow-up once #64 lands (fresh-frame source for `DesktopPerceiver`). |
| `f213e3e` | refactor(context,know): continuation-aware anchoring, scored recall, standing terms | Large context/know refactor (engine anchoring, scored recall floor, standing-term BM25 index, prompt rewrites). **Supersedes part of `660c59a`** (below). Needs its own wave — proposed issue "Wave 12: context/know anchoring + standing memories". |
| `8607751` | docs+config: drop preserve_thinking, document standing_memories | Completes the removal started by `f213e3e`: the endpoint no longer forces `chat_template_kwargs.preserve_thinking`, prior reasoning spills by `reasoning_window` alone. Directly affects the #62 port of `660c59a` — see drift note. |
| `63cb367` | Config update (examples/ariadne/config.yaml) | Reference config refresh; fold into the Wave 12 config surface work. |

## Drift notes (must-resolve items)

1. **`660c59a` supersession (issue #62, wave 9) — RESOLVED.** Issue #62 cites `660c59a`
   (disable preserve_thinking by default when MazeMaker is enabled; send
   `chat_template_kwargs.preserve_thinking=false`; drop-all reasoning path). Two commits later
   upstream removed the forced kwarg and the drop-all path entirely (`f213e3e`, `8607751`):
   reasoning now spills by `reasoning_window` alone. **Alignment rule:** port `660c59a` as cited
   for #62 (historical fidelity, tested both ways), then during integration replace the wire-level
   `preserve_thinking` kwarg forcing with the newer `reasoning_window`-only spill so the tree ends
   aligned with `63cb367`. The replay-cut default (memory integration → cut replayed reasoning)
   remains correct in both states.
   **Resolution (wave 9, branch `feat/62-demand-tape-context`):** the port landed directly on the
   superseding end state — epoch-boundary reasoning-window spill (`TapeWindow::apply_epoch_policies`,
   cut marker + soak hand-off) with no `preserve_thinking` flag and no forced wire kwarg, since
   #88 ports the rest of `f213e3e`/`63cb367` next and a port-then-remove cycle would churn the
   same lines twice. The replay-cut default holds: cut reasoning rides as `reasoning_content: ""`.
2. **`ae07a23` (#63)** predates the baseline — no drift; port as cited.
   **Resolution (wave 10, branch `feat/session-resume`):** landed as cited, with one documented
   deviation: upstream's final MazeMaker-label resume fallback is replaced by reconstruction from
   the local `harness.jsonl` transcript, because the Rust MCP memory client exposes no
   label-prefix lookup. Keyed index → session files → harness.jsonl covers every resumable case
   offline; the maze path would only add sessions that were never persisted locally anyway.
3. **Desktop chain (#64)**: `43bbd5a → 62b7b5a → d7a86a3 → 9d90693` are all pre-baseline and cited
   by the issue; `686bac7` is the only post-baseline desktop commit and is tracked above.

## Open-issue ↔ upstream citation map

| Issue | Cites | Status branch |
|---|---|---|
| #59 cron pipeline | (parity, no single cite) | `feat/cron-pipeline` |
| #60 delegation | RC-0.3.0 delegate contract | `feat/delegation-slots-metrics` @ `0359783` ✅ |
| #61 slots/metrics | RC-0.3.0 monitoring | `feat/delegation-slots-metrics` @ `f9828ab` ✅ |
| #62 wave 9 | `aaf0d30`, `68c3752`, `660c59a`(→ end state) | `feat/62-demand-tape-context` |
| #63 wave 10 | `ae07a23` | `feat/session-resume` |
| #64 wave 11 | `43bbd5a`, `62b7b5a`, `d7a86a3`, `9d90693` | `feat/desktop-w20` |
| #67 stack manifest | integration programme | `feat/stack-manifest` @ `9f3b1b0` ✅ |
| #68 roadmap | programme umbrella | tracking |
| #73 dependabot/audit | improvement pass | `feat/ci-release-trust` |
| #75 README screenshots | UX | `feat/readme-screenshots` |
| #76 first-run guidance | UX | `feat/first-run-guidance` |
| #77 release-binary trust | Release | `feat/ci-release-trust` |

## Follow-up backlog created from this sync

- Wave 12 — issue **#88**: `f213e3e` + `63cb367` (continuation-aware anchoring, scored recall,
  standing terms/memories, config refresh). Ports after #62 lands.
- Learn rhythm/wait budget — issue **#89**: `94a8a95` + `890f301` (needs a Rust guidance module
  first; after #62's learn lifecycle work).
- Desktop warm-frame poller — issue **#90**: `686bac7` (after #64).
- Panel binary parity: `539f98c` (optional; upstream ships a separate C++ tool — no issue filed;
  revisit if the ecosystem roadmap calls for it).

## Sync procedure (keep this current)

1. `git -C /home/michiel/projects/ariadne-src fetch origin` then compare
   `origin/RC-0.3.0` against the newest checkpoint row above.
2. For each new commit: classify (parity-relevant / build-only / N-A), file or extend an issue,
   add a disposition row here, commit this file.
3. Never fast-forward the mirror's checked-out branch while worker sessions are reading it —
   update only the remote-tracking ref (`git fetch origin +RC-0.3.0:refs/remotes/origin/RC-0.3.0`).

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