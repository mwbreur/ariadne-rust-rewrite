# Ariadne local stack manifest (`ariadne stack-manifest`)

Issue #67. A versioned, secret-free JSON description of the machine's configured local
inference stack (main / auxiliary / vision / MazeMaker-AFE), for optional external observers —
e.g. Realtime Atlas (coordinated via mwbreur/realtime-atlas#12/#27, by documentation only).
Ariadne neither starts, stops nor depends on any observer; everything works unchanged when no
observer is installed.

## Usage

```sh
ariadne stack-manifest            # short human summary
ariadne stack-manifest --json     # the manifest itself (deterministic JSON)
ariadne stack-manifest --probe    # opt-in liveness probe per endpoint (500 ms timeout)
```

The command is read-only with respect to configuration: it loads `<home>/stack.conf` without
writing defaults, reads `<home>/run/*.pid`, and maintains only tiny generation sidecars
(`<home>/run/<name>.gen`) that bump when an observed process identity changes.

## What the manifest contains

- `schema_version` (current: **2**) and `ariadne_version` (the build that emitted it).
- `stack_id`: stable stack instance identity, derived as a SHA-256 hash of the Ariadne home
  directory — never random per run, and the home path itself is never serialized.
- `generated_at`: unix seconds (injected by the caller; fixed under test).
- `endpoints`: one entry per role, in the fixed order main → auxiliary → vision → afe:
  - `id` / `role`: stable endpoint identity (`main`, `aux`, `vision`, `afe`) and role label
    (`main`, `main`, `vision`→`vision`, `afe`). Roles sharing one process keep their own entry —
    aux served as slot 0 of main is still a distinct `auxiliary` endpoint pointing at main's
    address and process.
  - `address`: host, port, protocol (`http`), `loopback` flag and `exposure`
    (`loopback` | `explicit-remote`). Loopback defaults are preserved verbatim; a non-loopback
    bind is reported explicitly, never normalised away. Addresses are validated (IPv4/IPv6
    literal or `localhost`, port 1–65535); anything unparseable yields `valid: false` plus the
    generic code `invalid-address` — the offending value is never echoed back.
  - `enabled` / `required` / `optional`: disabled and optional services are reflected as facts,
    not failures. An unreachable optional service (with `--probe`) reports
    `observed.available: false`; it never fails the manifest. Absence of probing leaves
    `observed` fields null — unknown, not failed.
  - `capabilities`: what the endpoint *declares* it offers (health/slots/metrics/telemetry/chat/
    vision vocabulary), kept separate from `observed` availability.
  - `metric_scope`: `process` (resource metrics belong to the serving process — dedupe by
    process identity), `endpoint` (a slot inside another endpoint's shared process), or `host`
    (reserved, forward-compatible). This stops consumers double-counting GPU/RAM counters across
    roles that share a process.
  - `process` (when a live pid file exists): `pid`, `generation`, procfs `start_ticks` on Linux
    (best effort elsewhere), executable **basename** only, and `identity` — a SHA-256 derivation
    over (pid, start ticks, executable). Two services on the same binary get distinct identities;
    a restart produces a new identity and bumps `generation`, so consumers can tell old metrics
    belong to a dead process.
  - `model.display`: deliberately limited identity — `<repo>/<file basename>`. Absolute model /
    cache paths collapse to the file name; directories never appear.
- `compatibility`: supported schema versions and the telemetry descriptor (Prometheus text
  exposition, `llamacpp:` namespace, version 1) so observers know what `/metrics` looks like
  without probing.

## What is never included

API keys, passwords, authorization headers, tokens, prompt text, generated content, private
session data, secret-bearing environment variables, absolute model/cache/install paths, and the
home directory as a string. The builder reads a fixed whitelist of stack.conf keys and no
environment variables; diagnostic errors are sanitized (no input values echoed). Tests assert
sentinel secrets stay absent from serialized output and error strings.

## Schema evolution & compatibility policy

- Readers must ignore unknown fields and tolerate missing optional fields; `parse_manifest` in
  `crates/ariadne-limbo/src/manifest.rs` implements exactly that (serde without
  `deny_unknown_fields`) and rejects unsupported schema versions with a sanitized error.
- Additive changes do not bump `schema_version`; removing or renaming a field does.
- Supported versions: **[1, 2]**. Version 1 was the draft shape circulated during the
  realtime-atlas coordination: no `metric_scope`, no `process` blocks, no `compatibility` block.
  A golden/compatibility test parses a v1 fixture with unknown legacy fields tolerated.
- Regenerate the golden fixture with `ARW_WRITE_GOLDEN=1 cargo test -p ariadne-limbo
  manifest::tests::golden_fixture`; the committed fixture lives at
  `crates/ariadne-limbo/tests/manifest_golden.json`.

## Determinism

Given fixed inputs (conf values, home path, timestamp, observed processes, generations), the
rendered bytes are stable: fixed endpoint order, alphabetically sorted keys, derived (never
random) ids. Probing is opt-in, so network state cannot perturb output unless requested.