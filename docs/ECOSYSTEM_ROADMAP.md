# Ariadne Ecosystem — Production Readiness Roadmap

**Status:** Active tracker (updated 2027-01-01). Ariadne-side Phase 2 anchor has landed: the versioned, secret-free stack manifest (#67) merged via PR #98. Dependency-vulnerability detection landed on the Ariadne side (weekly Dependabot + notify-only cargo-audit, #73). Artifact checksum verification is documented (#77); signing/SBOM deferred. Remaining phases and cross-component evidence are still pending; nothing is complete until its linked implementation and verification evidence exists.  
**Coordinator:** Ariadne Rust Rewrite (mwbreur/ariadne-rust-rewrite)  
**Participating components:** Ariadne, Limbo, Realtime Atlas, and the MazeMaker integration boundary.  
**Approach:** dependency-ordered phases with measurable exit gates; no calendar promises until scope and capacity are agreed.

## Mission

Deliver a modular local-AI platform that is reliable, secure, observable, diagnosable, upgradeable and understandable to operators and contributors. Components remain independently useful; integrations use documented, versioned contracts rather than private implementation details.

## Non-negotiable architecture principles

1. **Independent operation:** Ariadne, Limbo, MazeMaker and Atlas remain usable when any optional companion is absent or stopped. Atlas is an observer, never an inference/runtime dependency.
2. **Contracts over internals:** publish versioned schemas, capability negotiation, compatibility policy and fixtures. Do not expose unstable internal Rust/CUDA structures as public APIs.
3. **Local-first privacy:** loopback/local-only defaults; no prompt, generated content, private session data, credentials or raw model paths in telemetry. Remote access/sharing is explicit and documented.
4. **Correct identity and accounting:** distinguish stack, endpoint, role, process and host identity. Deduplicate shared-process and host-level metrics.
5. **Graceful degradation:** timeouts, partial outages, unsupported capabilities, malformed responses and restarts must not take down unrelated services.
6. **Evidence-based readiness:** no feature is marked complete based only on compilation, a mock, or a skipped hardware test. Record test evidence and supported environments.
7. **Safe operator control:** diagnostic tools may recommend actions; destructive changes, service restarts, downloads and configuration edits require explicit approval.
8. **Low overhead:** observability and diagnostics must be bounded and must not materially disrupt inference or normal operation.

## Roadmap phases

### Phase 0 — Baseline, ownership and architecture decisions

- [ ] Inventory current capabilities, open defects, release workflows and support boundaries in each writable repository.
- [ ] Publish an architecture decision record and data-flow diagram covering service ownership, endpoint roles, identity, lifecycle, ports, trust boundaries and telemetry flow.
- [ ] Agree on shared vocabulary for liveness, readiness, degraded, unavailable, stale and incompatible states.
- [ ] Define a supported-version policy and compatibility matrix format.
- [ ] Establish a single cross-project acceptance checklist and link all implementation issues to this roadmap.

**Exit gate:** each integration has an owner, a versioned contract or explicit decision not to integrate, and testable acceptance criteria.

### Phase 1 — Security, privacy and operational boundaries

- [ ] Review all local HTTP/API surfaces for authentication, authorization, bind-address defaults, CORS, proxy behavior and accidental exposure.
- [ ] Redact credentials, authorization headers, secret environment variables, prompts, generated content and private session data from logs, errors, exports and browser payloads.
- [ ] Document trust boundaries and data-flow for Ariadne, Limbo, Atlas and MazeMaker.
- [ ] Make remote access and telemetry sharing explicit opt-ins; no LAN scanning or cloud dependency by default.
- [ ] Add security regression tests for secret leakage, unsafe binds, unauthorized access and malformed/untrusted telemetry.
- [ ] Define a dependency vulnerability response and disclosure process. *(Ariadne-side detection landed 2027-01-01: weekly Dependabot + notify-only cargo-audit workflow, #73; the written response/disclosure procedure is still open.)*

**Exit gate:** privacy/security tests pass; defaults and operator-visible data flows are documented; no sensitive content is exposed by diagnostics.

### Phase 2 — Stable integration contracts and identity

- [ ] Define a versioned, schema-validated telemetry contract and capability negotiation.
- [x] Define Ariadne's read-only, secret-free stack manifest (schema/build version, stack identity, endpoint roles, endpoint/process generation identity, capabilities, readiness, optionality and metric scope). *(Implemented: #67 closed, merged via PR #98 — `ariadne stack` manifest with secret redaction; Atlas-side consumption still pending.)*
- [ ] Define metric scope explicitly: endpoint, process or host. Specify units, timestamps, staleness and aggregation semantics.
- [ ] Define stable health/readiness and compatibility behavior, including unknown fields and unsupported schema versions.
- [ ] Provide golden fixtures and current/previous-version compatibility tests.
- [ ] Preserve independent operation and legacy single-endpoint behavior.

**Existing anchors:** [Ariadne #67](https://github.com/mwbreur/ariadne-rust-rewrite/issues/67), [Atlas #12](https://github.com/mwbreur/realtime-atlas/issues/12).

**Exit gate:** an external observer can consume documented fixtures and a live manifest without scraping private config or receiving secrets; compatibility failures are explicit.

### Phase 3 — Correctness, resilience and multi-endpoint observability

- [ ] Harden Atlas request correlation across concurrent streams, public ID formats, errors, disconnects, timeouts, TTL cleanup and high concurrency.
- [ ] Ensure active requests are never silently evicted in a way that can misattribute telemetry; apply explicit backpressure or safe limits.
- [ ] Support explicitly configured local roles/endpoints (main, auxiliary, vision, AFE as applicable) while preserving the existing single-endpoint profile.
- [ ] Isolate endpoint failures; a missing optional service must not blank the whole dashboard.
- [ ] Deduplicate shared process and host GPU/RAM counters; refresh identity after restarts and reject stale metadata.
- [ ] Separate liveness from upstream readiness and expose actionable, redacted diagnostics.
- [ ] Add fault-injection tests for partial outages, malformed payloads, slow endpoints, authentication failures, restarts and cleanup paths.

**Existing anchors:** [Atlas PR #26](https://github.com/mwbreur/realtime-atlas/pull/26), [Atlas #19](https://github.com/mwbreur/realtime-atlas/issues/19), [Atlas #27](https://github.com/mwbreur/realtime-atlas/issues/27).

**Exit gate:** concurrent requests remain correctly correlated; endpoint failures are isolated; metrics are not double-counted; lifecycle cleanup and recovery are covered by executable tests.

### Phase 4 — Unified diagnostics and Stack Verification Suite

- [ ] Provide one operator-facing status/doctor entry point that reports component versions, configured roles, service reachability, readiness, capabilities, resource scope and recent redacted errors.
- [ ] Explain likely causes and suggested remedies instead of returning only pass/fail or raw error text.
- [ ] Add dependency/service topology output showing role-to-endpoint-to-process relationships and optional dependencies.
- [ ] Add a configuration doctor for schema, ports, permissions, model availability, GPU/runtime compatibility and conflicting services.
- [ ] Build a Stack Verification Suite covering connectivity, identity, contract compatibility, model/capability discovery, resource accounting, request correlation, timeouts, recovery, optional-service isolation, privacy and configuration.
- [ ] Produce human-readable and machine-readable (JSON) reports with passed/failed/skipped checks, severity, evidence and remediation guidance.
- [ ] Keep checks read-only by default; require approval before edits, restarts, downloads or other mutations.

**Exit gate:** a clean installation can produce a useful, reproducible diagnostic report; failure cases are actionable; the suite does not require Atlas or an LLM to function.

### Phase 5 — Upgrade, recovery and release engineering

- [ ] Add pre-upgrade compatibility and configuration checks.
- [ ] Back up configuration and state before migrations; define migration rollback/forward-recovery behavior.
- [ ] Verify artifacts with checksums and publish provenance/SBOM where practical. *(Ariadne side: SHA-256 checksums verified and documented, signing deferred to a future release with recorded rationale — #77/SETUP.md §8; SBOM still open.)*
- [ ] Run post-upgrade health and smoke checks; provide a documented safe rollback path.
- [ ] Test interrupted upgrades, failed migrations, incompatible component combinations and recovery after partial failure.
- [ ] Publish a tested compatibility matrix and reproducible release/install instructions.
- [ ] Define support policy, deprecation windows and release notes for cross-component changes.

**Exit gate:** release artifacts are verifiable; upgrade failure does not silently leave the stack unusable; supported combinations and recovery procedures are documented and tested.

### Phase 6 — UX, onboarding and optional intelligence

- [ ] Establish consistent terminology, status semantics, visual language and accessible UI behavior across operator surfaces.
- [ ] Provide guided first-run setup, clear configuration examples and troubleshooting journeys.
- [ ] Add optional local AI assistance that explains diagnostics and proposes plans using structured evidence.
- [ ] Keep AI assistance optional; it must not be required for operation or execute changes without explicit approval.
- [ ] Add workload/performance recommendations only when backed by measured data and clearly stated hardware/software conditions.

**Exit gate:** a new operator can install, configure, diagnose and update the stack using the documentation and built-in guidance; optional AI can be disabled without losing core functionality.

## Cross-project work allocation

| Component | Primary responsibilities |
|---|---|
| Ariadne | Stack manifest, service lifecycle/identity, configuration doctor, orchestration-facing diagnostics, compatibility policy and operator workflow |
| Limbo | Stable local health/capability/telemetry surface, accurate GPU/process metrics, request lifecycle correlation hooks where needed, hardware-backed correctness and performance evidence |
| Realtime Atlas | Optional observer, versioned contract consumer, multi-endpoint views, correlation correctness, readiness and privacy-safe diagnostics |
| MazeMaker | Preserve its local data-plane/privacy boundary; document and test only the explicit integration contract it exposes. Do not assume write access or change its internals as part of this roadmap without a separately authorized repository task. |

## Programme-wide definition of done

A roadmap item is complete only when:
- implementation is merged in the correct owning repository;
- automated tests cover success, failure and relevant compatibility paths;
- platform/hardware-specific claims have evidence from the named environments (not merely skipped CI jobs);
- docs, examples and changelog are updated where operator-visible behavior changes;
- security/privacy implications and failure behavior are reviewed;
- cross-project compatibility is tested where applicable;
- the roadmap and linked issue reflect the actual state.

## Current tracked entry points

- Ariadne: [#67 — versioned, secret-free stack manifest](https://github.com/mwbreur/ariadne-rust-rewrite/issues/67) — **closed**, implemented via [PR #98](https://github.com/mwbreur/ariadne-rust-rewrite/pull/98). Also landed on the Ariadne side: dependency scanning (#73), first-run guidance (#76), release-trust documentation (#77).
- Realtime Atlas: [#12 — versioned telemetry contract](https://github.com/mwbreur/realtime-atlas/issues/12), [#19 — liveness/readiness diagnostics](https://github.com/mwbreur/realtime-atlas/issues/19), [#27 — multiple configured endpoints](https://github.com/mwbreur/realtime-atlas/issues/27), [PR #26 — request correlation](https://github.com/mwbreur/realtime-atlas/pull/26)
- Limbo: [#9 — NVFP4 correctness across real GPU architectures](https://github.com/mwbreur/Limbo/issues/9) remains a hardware-validation item; it is not an ecosystem telemetry implementation issue.

This roadmap is intentionally staged. Do not start the dashboard or AI assistant before contracts, identity, privacy and correctness are stable.
