# Architecture Baseline & Decision Record (Phase 0)

**Status:** living document; satisfies the Phase 0 deliverables of
[ECOSYSTEM_ROADMAP.md](ECOSYSTEM_ROADMAP.md) and tracks [#68](https://github.com/mwbreur/ariadne-rust-rewrite/issues/68).
Evidence links use issue/PR numbers; nothing here is marked complete without merged code or a
named-environment test run.

## 1. Component ownership and trust boundaries

| Component | Repo | Owner surface | Trust boundary |
|---|---|---|---|
| **Ariadne** (agent harness: CLI/TUI/serve/Web Mission Control) | mwbreur/ariadne-rust-rewrite | operator workstation; spawns tools, manages local stacks | trusts its local config + loopback endpoints; never trusted by inference engines |
| **Limbo** (local inference engine, llama.cpp-lineage) | mwbreur/Limbo | GGUF models on GPU; OpenAI-compatible HTTP surface | accepts loopback requests only by default; no auth material leaves the host |
| **Realtime Atlas** (optional observer dashboard) | mwbreur/realtime-atlas | reads telemetry/metrics from configured endpoints | pure observer; MUST NOT be required for inference; consumes versioned contracts only |
| **MazeMaker** (memory plane) | (separate pod boundary) | local memory API | data-plane privacy boundary preserved; integration is contract-only, no internals assumptions |
| **desktopd** (GUI automation daemon) | separate install | v1 socket protocol (`PROTOCOL_VERSION=1`) | Ariadne integrates over the documented wire protocol only; grounding via capture_id/revision; stale sessions rejected |

Rule: every arrow below crosses exactly one documented boundary; no component reaches into another's
internals (no private Rust/CUDA structs, no scraped config files).

## 2. Data-flow diagram (deployment-shaped, loopback defaults)

```
            operator
              │  (tty / browser)
              ▼
   ┌──────────────────────┐   v1 socket    ┌────────────┐
   │ Ariadne TUI/CLI/serve│◄──────────────►│  desktopd  │
   │  web :8090 (opt-in)  │                └────────────┘
   │  serve :8088 (ex.)   │   OpenAI-compatible HTTP (loopback, e.g. :8080)
   │  agent loops, cron   ├──────────────────────►┌────────────┐
   │  delegation (≤2-hop) │◄─ SSE tokens/telemetry ─│   Limbo    │
   └─────────┬────────────┘                        └─────┬──────┘
             │ mazemaker API (local, contract-only)      │ /metrics /slots /health
             ▼                                           ▼
   ┌──────────────────┐        versioned telemetry   ┌──────────────────┐
   │    MazeMaker     │◄── contract-only consume ────│  Realtime Atlas   │
   └──────────────────┘        (optional observer)   └──────────────────┘
```

Telemetry direction is strictly outward-from-source to observer; Atlas never writes back into the
inference path. Stack manifests ([#67](https://github.com/mwbreur/ariadne-rust-rewrite/issues/67))
are read-only, secret-free JSON consumed by optional observers.

## 3. Identity model (endpoint / role / process / host)

Per the manifest contract implemented on `feat/stack-manifest` (#67):

- **Stack identity**: derived hash of the home directory — stable across runs, never random.
- **Endpoint identity**: stable id + address + protocol; loopback-only defaults; remote exposure is
  explicit configuration, never discovery.
- **Role**: `main` / `auxiliary` / `vision` / `afe`; role-sharing preserved so one process can serve
  several roles without double-counting.
- **Process identity/generation**: pid + procfs start time (Linux), best-effort elsewhere; observers
  deduplicate shared processes and detect restarts via generation refresh.
- **Metric scope**: every metric declares `endpoint | process | host` so GPU/RAM counters are never
  summed across overlapping scopes.

## 4. Shared state vocabulary (roadmap Phase 0 item)

| State | Meaning | Example source |
|---|---|---|
| **live** | process exists and responds to liveness probe | `/health` 200 |
| **ready** | can serve its declared role now | model loaded, slot free |
| **degraded** | serving with reduced capability (partial context, missing aux endpoint) | slot n_ctx < configured |
| **unavailable** | endpoint refused/closed; dependent features skip, nothing crashes | connection refused |
| **stale** | last successful observation older than 2×poll interval (TUI marks age explicitly) | server_status.rs stale threshold |
| **incompatible** | peer speaks a different schema version; refusal is explicit, fixtures govern | manifest `schema_version`, telemetry contract |

Unsupported ≠ failure: 404/405/non-JSON from optional probes yields `unsupported`, never fatal
(#61 `PollFailure::Unsupported`; #67 unreachability never fails the manifest).

## 5. Supported-version policy & compatibility matrix format

- Manifest and telemetry payloads carry `schema_version`; consumers tolerate **unknown fields**
  (additive evolution) and reject only on major-version mismatch, with an explicit error payload.
- Compatibility policy lives in `crates/ariadne-limbo/src/manifest.rs` module docs +
  `docs/STACK_MANIFEST.md` (branch `feat/stack-manifest`, #67); previous-schema parsing is covered
  by a tolerant-parse regression test there.
- Matrix format (to fill as phases land): rows = component@version, columns = contract consumed /
  produced / evidence (test name + environment). Seed entries appear below as waves merge.

| Component | Contract | Produced | Consumed | Evidence |
|---|---|---|---|---|
| Ariadne ↔ Limbo | OpenAI-compatible chat/SSE + `/health` `/slots` `/metrics` | client | yes | ariadne-tui parser fixtures vs live engine shapes (#61) |
| Ariadne → observers | stack manifest `schema_version` 1 | yes (manifest.rs) | n/a | golden fixture + determinism tests (#67) |
| Ariadne ↔ desktopd | wire protocol v1 | client | yes | framing/parity tests (crates/ariadne-desktop/tests) |
| Atlas ↔ sources | telemetry contract (#12/#27) | — | planned | pending Atlas-side implementation |

## 6. Cross-project acceptance checklist (links all implementation issues)

A wave counts toward #68 only with: merged implementation in the owning repo + executable tests
(success AND failure paths) + named-environment evidence for hardware claims + updated docs.

- Ariadne parity waves: [#59 cron](https://github.com/mwbreur/ariadne-rust-rewrite/issues/59),
  [#60 delegation](https://github.com/mwbreur/ariadne-rust-rewrite/issues/60),
  [#61 monitoring](https://github.com/mwbreur/ariadne-rust-rewrite/issues/61),
  [#62 wave 9](https://github.com/mwbreur/ariadne-rust-rewrite/issues/62),
  [#63 wave 10](https://github.com/mwbreur/ariadne-rust-rewrite/issues/63),
  [#64 wave 11](https://github.com/mwbreur/ariadne-rust-rewrite/issues/64)
- Contracts/identity (Phase 2): [#67 manifest](https://github.com/mwbreur/ariadne-rust-rewrite/issues/67),
  Atlas #12/#19/#27, PR #26
- Security/privacy (Phase 1): redaction is enforced in #59 (secret-redacted cron output), #61
  (sanitized UI fields), #64 (redact_desktop_args), #67 (secret-absence scan test); dependency
  response process: [#73](https://github.com/mwbreur/ariadne-rust-rewrite/issues/73)
- Release maturity (Phase 5): [#77 checksums/trust](https://github.com/mwbreur/ariadne-rust-rewrite/issues/77)
- UX/onboarding (Phase 6): [#75 screenshots](https://github.com/mwbreur/ariadne-rust-rewrite/issues/75),
  [#76 first-run guidance](https://github.com/mwbreur/ariadne-rust-rewrite/issues/76)
- Upstream alignment: [UPSTREAM_SYNC.md](UPSTREAM_SYNC.md) + tracking issues
  [#88](https://github.com/mwbreur/ariadne-rust-rewrite/issues/88)
  [#89](https://github.com/mwbreur/ariadne-rust-rewrite/issues/89)
  [#90](https://github.com/mwbreur/ariadne-rust-rewrite/issues/90)
- Hardware evidence (Limbo): Limbo #9 (NVFP4 correctness) — remains open, named-GPU evidence only.

## 7. Decisions recorded

1. **Contracts over internals** — integrations use versioned schemas/fixtures; internal structures
   are never published API (roadmap principle 2, enforced by manifest design in #67).
2. **Loopback-only defaults, explicit opt-in for remote** — no LAN discovery anywhere (manifest,
   web UI nonce protection, engine binds).
3. **Atlas is optional** — inference path has zero Atlas dependency; observability degrades to
   `unsupported`/`stale` states instead of failing (#61, #67).
4. **MazeMaker is contract-only** — no internals changes under this programme.
5. **Desktop integration stays on the v1 socket protocol** — even while porting W20 precision tools
   (#64), desktopd itself is never rewritten or vendored.