# Upstream sync tracker (ITERFORM/Ariadne RC-0.3.0)

Keeps the Rust rewrite aligned with the C++ reference. Local mirror: `/home/michiel/projects/ariadne-src`
(remote `origin` = https://github.com/ITERFORM/Ariadne.git, branch `RC-0.3.0`). Refresh with
`git -C /home/michiel/projects/ariadne-src fetch origin` and update the tables below.

## Checkpoints

| When (UTC) | Upstream RC-0.3.0 tip | Notes |
|---|---|---|
| 2026-12-31 ~17:00 | `358f664` feat(learn): call-rhythm fold | Baseline the rewrite's open issues were filed against |
| 2027-01-01 ~14:00 | `63cb367` Config update | Historical checkpoint |
| 2027-01-02 | `4b02cc6` Complete the autonomous execution loop | Current reviewed RC-0.3.0 tip (see snapshot table below) |

## Delta since baseline (`358f664..63cb367`) and disposition

| Upstream | Subject | Disposition in the Rust rewrite |
|---|---|---|
| `539f98c` | feat(panel): atlas Panel binary — GLFW+GL 3D telemetry viewer | Standalone C++ GUI tool; no open issue covers it. Candidate for a future parity wave; not blocking. |
| `7983048` | build(makefile): TEST_BINS guard | C++ build system only — N/A to Cargo. |
| `2e32ba5` | build(install): make install whole tree | C++ build system only — N/A to Cargo. |
| `94a8a95` | feat(learn): call rhythm gains a wait budget | **Landed** — `ariadne-learn::guidance` (`call_rhythm`, duration ring in `ToolStats`) under #89. |
| `890f301` | fix(learn): wait budget stops at timeout ceiling | **Landed** — same module, ceiling fallback (median alone at ≥120 s tail) under #89. |
| `686bac7` | feat(desktop): warm-frame poller so perceive_turn() reads a fresh frame | **Landed** — issue **#90**, PR #110 (`f062edd`): `frame_watcher`, shared parse, perceiver wiring, probe example. Builds on the `<desktop-live>` perception ported under #64 (PR #109). |
| `f213e3e` | refactor(context,know): continuation-aware anchoring, scored recall, standing terms | Large context/know refactor (engine anchoring, scored recall floor, standing-term BM25 index, prompt rewrites). **Supersedes part of `660c59a`** (below). **Landed** — Wave 12, issue **#88**, PR #111 (`9e8237b`). |
| `8607751` | docs+config: drop preserve_thinking, document standing_memories | Completes the removal started by `f213e3e`: the endpoint no longer forces `chat_template_kwargs.preserve_thinking`, prior reasoning spills by `reasoning_window` alone. Directly affects the #62 port of `660c59a` — see drift note. |
| `63cb367` | Config update (examples/ariadne/config.yaml) | **Landed** with Wave 12 (issue #88, PR #111) — config surface refreshed alongside the anchoring/standing-memory port. |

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

## Issue ↔ upstream citation map (all closed except the umbrella)

| Issue | Cites | Status |
|---|---|---|
| #59 cron pipeline | (parity, no single cite) | ✅ Closed — PR #104 (`27286b7`) + PR #70 (`007240f`) |
| #60 delegation | RC-0.3.0 delegate contract | ✅ Closed — PR #98 |
| #61 slots/metrics | RC-0.3.0 monitoring | ✅ Closed — PR #102 (`server_status.rs`) |
| #62 wave 9 | `aaf0d30`, `68c3752`, `660c59a`(→ end state) | ✅ Closed — PR #107 (`3c7379c`) |
| #63 wave 10 | `ae07a23` | ✅ Closed — PR #108 (`a89650c`) |
| #64 wave 11 | `43bbd5a`, `62b7b5a`, `d7a86a3`, `9d90693` | ✅ Closed — PR #109 (`ecfe148`) |
| #67 stack manifest | integration programme | ✅ Closed — PR @ `9f3b1b0` |
| #68 roadmap | programme umbrella | Open (umbrella, tracking only) |
| #73 dependabot/audit | improvement pass | ✅ Closed — `c254b86` direct to main |
| #75 README screenshots | UX | ✅ Closed |
| #76 first-run guidance | UX | ✅ Closed |
| #77 release-binary trust | Release | ✅ Closed (signing deferred, SETUP.md §8) |
| #88 wave 12 | `f213e3e` + `63cb367` | ✅ Closed — PR #111 (`9e8237b`) |
| #89 learn rhythm budget | `94a8a95`, `890f301` | ✅ Closed — PR #106 (`5ca3f0b`) |
| #90 warm-frame poller | `686bac7` | ✅ Closed — PR #110 (`f062edd`) |
| #94 W17 autonomous loop | upstream PLAN-AUTONOMOUS-LOOP.md | ✅ Closed — PR #116 (`1706832`); deviations → #117/#118 |
| #95 layered/deferred deep recall | upstream PARITY.md deep-recall contract | ✅ Closed — PR #114 (`d6e81b5`) |
| #112 tools schema modal | RC-0.3.0 tool details surface | ✅ Closed — PR #115 (`74ac437`) |

## Follow-up backlog created from this sync

- Wave 12 — issue **#88**: `f213e3e` + `63cb367`. **Landed** (PR #111, `9e8237b`).
- Learn rhythm/wait budget — issue **#89**: `94a8a95` + `890f301`. **Landed** (PR #106, `5ca3f0b`).
- Desktop warm-frame poller — issue **#90**: `686bac7`. **Landed** (PR #110, `f062edd`).
- Verified-outcome queue sink — deviation from #94: feed runs synchronously on the agent thread.
  Tracked as issue **#117**.
- Lab hypothesis publication — derive prints seq-cited hypotheses but does not journal
  `ExperimentProposed` events. Tracked as issue **#118**.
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
| Rust rewrite | `mwbreur/ariadne-rust-rewrite:main` | `1328d0d5b8999bd139b2f4826906bae7d7d7ac74` | fix(parity): RC-0.3.0 security, fabric, tool, memory, transport & cron fixes (#130) |

**Audit date:** 2027-01-02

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
| 2027-01-01 (late) | `4b02cc65b4608f86d259c442492efe9878ebd68c` (unchanged) | `170683251333fdd964da48e85e3f7f8e770dd8fa` | Post-wave reconciliation: #59/#61/#62–#64/#88–#90/#94/#95/#112 all merged; GAP_AUDIT rewritten with per-item evidence; PARITY §7 requirement→test table shipped. Per-PR workspace gates (clippy -D warnings + cargo test --workspace) green on every merge. |