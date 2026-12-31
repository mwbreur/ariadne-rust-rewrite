# RC-0.3.0 parity gap audit

**Reference:** `ITERFORM/Ariadne@RC-0.3.0`  
**Upstream commit:** `aaf0d30c1e2ceea54c7e5fb3d6e32d4e162e5b29`  
**Rust snapshot reviewed:** `mwbreur/ariadne-rust-rewrite@251921e1a463e73fe3fc47bba894bcf1409ef634`

This is a focused gap ledger, not a claim that the Rust project is incomplete overall.
The rewrite contains substantial additional functionality. Items below are the
remaining parity work or verification gaps found when comparing the RC tag's
`docs/PARITY.md` contract with the Rust implementation and its current parity matrix.

## Confirmed implementation differences

### 1. Cron provider routing

The Rust job model supports per-job `model` and `base_url` overrides, but does
not model the upstream `job.provider` selection, smart routing, or credential
pools. A job requiring a particular provider therefore cannot express the same
routing contract as upstream.

**Acceptance criteria**
- Add an optional provider selector to the persisted job schema without breaking
  existing jobs.
- Resolve provider selection through the same provider-routing policy used by
  interactive turns; do not duplicate credential selection logic.
- Define deterministic precedence between job provider, model/base URL overrides,
  and global defaults.
- Add migration/round-trip tests and integration tests for missing, disabled,
  and credential-less providers.

### 2. Cron pre-run scripts

The Rust runner does not currently execute the upstream pre-run script hook.

**Acceptance criteria**
- Restrict scripts to a configured scripts directory and reject traversal,
  absolute paths, symlink escapes, and non-regular files.
- Execute with argv-safe semantics (never shell-concatenate user-controlled data).
- Bound wall-clock time and captured output; terminate the process group on timeout
  and cancellation.
- Keep stdout and stderr distinct and redact secrets before persistence.
- Test path confinement, exit status, timeout, cancellation, and output limits.

### 3. Cron prompt preparation and silent output

The current runner submits the stored job prompt directly. It does not yet match
upstream skill injection / cron-specific prompt context or the `[SILENT]`
suppression behavior.

**Acceptance criteria**
- Build the cron prompt through a dedicated, testable composer.
- Inject only explicitly configured/eligible skills and identify them in the
  resulting execution context.
- Preserve the original prompt and make the injected context inspectable.
- Suppress user-facing delivery for `[SILENT]` while still recording an auditable
  execution result.

### 4. Cron concurrency, arbitration, and watchdog

The Rust runner has a background ticker, but the upstream contract includes a
non-blocking tick lock, shared active-turn arbitration, and per-job watchdog.

**Acceptance criteria**
- Ensure only one scheduler tick can claim due jobs at a time across processes.
- Do not interleave a scheduled run with an interactive turn on a single-sequence
  model endpoint.
- Enforce per-job timeout, interrupt the active execution, and persist a distinct
  timeout result.
- Ensure shutdown and crash recovery do not incorrectly mark an unfinished job
  successful or lose its schedule advancement.
- Add concurrency and fault-injection tests, including two scheduler processes and
  an interactive turn racing a due job.

### 5. Sub-agent depth and batch parity

The Rust implementation currently documents bounded, non-nesting delegation.
The RC-0.3.0 upstream contract supports a two-hop delegation tree and batched
tasks (up to 32 requested tasks, bounded by available execution slots).

**Acceptance criteria**
- Support one child level below a delegated child, while preventing delegation
  beyond the depth ceiling.
- Support bounded task batches with stable result ordering and a hard maximum.
- Preserve parent tool-gate/security policy for all descendants.
- Propagate cancellation and deadlines through the whole delegation tree.
- Test depth, width, ordering, partial failures, cancellation, and tool-gate
  inheritance.

## Remaining feature gaps already recorded in the matrix

- Live `/slots` and `/metrics` polling panel.
- Dedicated modal presentation for `/tools <name>` (tool detail currently appears
  as a transcript notice).

## Matrix corrections made during this audit

- Rebased the matrix header and feature labels from the old `23b7bf6` snapshot
  to the requested `RC-0.3.0` tag.
- Corrected `/log [level]`: it is implemented through `Logbook::set_level`
  and must not remain listed as missing.
- Corrected the dynamic `/<mcp-server>` shortcut: it is implemented. The
  remaining UI difference is the dedicated schema-modal presentation, not
  server shortcut resolution.

## Verification still required

The source comparison establishes the implementation differences above, but this
audit has not run the Rust workspace test suite or performed live terminal,
multi-process, or GPU-backed checks. Before treating any gap as closed, run the
relevant unit/integration tests on Linux, Windows, and macOS where applicable,
then update this ledger with the exact command and result.
