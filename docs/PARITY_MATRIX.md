# Upstream Parity Matrix (`ITERFORM/Ariadne@RC-0.3.0`)

This matrix maps every user-facing subsystem, CLI/slash command, config key, tool, persistence store, and external integration in upstream C++20 `ITERFORM/Ariadne` to its status and evidence in `ariadne-rust-rewrite`. The upstream `RC-0.3.0` reference is a moving branch, not a tag; see [`UPSTREAM_SYNC.md`](UPSTREAM_SYNC.md) for the exact snapshot used by each audit.

**Status legend:**
- **Equivalent** — matches upstream contract and covered by automated test(s).
- **Improved** — matches upstream contract and fixes a known upstream bug or adds stronger cross-platform/security guarantees.
- **Partial** — core workflow works, with explicit documented limitations noted.
- **Intentionally Excluded** — outside this host-side rewrite's product boundary (external pod or platform out of scope).
- **Missing** — genuine upstream feature not yet ported (tracked gap, not claimed as complete).

---

## 1. Agent Runtime & Context Engine

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| Single `Agent::run` loop across TUI / headless / `--serve` | Equivalent | — | `crates/ariadne-agent/src/agent.rs` | `agent::tests::runs_tool_round_trip_to_final_answer` |
| System message head collapse (`collapse_system_messages`) | Equivalent | — | `crates/ariadne-core/src/message.rs` | `parity::wire_message_and_image_invariants` |
| Multimodal image extraction & non-vision stripping | Equivalent | — | `crates/ariadne-core/src/message.rs` | `message::tests::extracts_and_drops_image_markers`, `parity::wire_message_and_image_invariants` |
| `TapeWindow` refusal parsing, epochs, watermarks, `/compact` | Partial | Server-calibrated token tracking (`on_call`), `compression.*` watermarks, `protect_last_n`, blank/`length`/`wire_cut` recovery, and injected memory-note stripping landed (`v1.8.2`, PR #127); remains transcript collapse rather than RC's full retrieval-rebase + sidekick prewarm `TapeEngine` | `crates/ariadne-agent/src/tape.rs`, `agent.rs` | `tape::tests::*`, `parity::tape_window_refusal_epoch_and_watermark_parity` |
| Watermark / explicit `/rebase` with epoch advancement | Partial | Transcript collapse + epoch bump with optional plan/note; RC builds turn 0 from retrieval with prewarmed sidekick swap | `crates/ariadne-agent/src/tape.rs`, `agent.rs` | `tape::tests::rebase_preserves_system_note_and_latest_exchange`, `agent::tests::agent_rebase_updates_epoch_and_preserves_window` |
| Mid-turn steering + automatic prompt queue | Equivalent | — | `crates/ariadne-agent/src/agent.rs`, `crates/ariadne-tui/src/tui.rs` | `agent::tests::steer_hook_injects_user_prompts_between_tool_rounds`, `tui::tests::prompt_entered_while_busy_queues_and_esc_clears` |
| Turn-start auto-recall hook (`memory.auto_recall`) | Partial | `knowledge.deep_*` aliases now propagate into `memory.deep` (PR #130) and cross-turn `in_window` dedup is wired; uses `memory.mazemaker_url` rather than MCP pod discovery and router offers/catalogues differ | `crates/ariadne-tui/src/app.rs`, `crates/ariadne-know/src/deep.rs` | `agent::tests::recall_hook_prepends_memory_context_and_emits_event`, `deep::tests::*`, `config::tests::knowledge_deep_aliases_propagate_into_memory_deep` |
| Layered whole-body recall, memory head, graph neighbours and extracted facts | Equivalent | Budgeted layered render (knowledge/graph/facts/before) plus a curated memory head read into the first call; whole bodies via `mazemaker_get` batch fetch | `crates/ariadne-know/src/deep.rs`, `crates/ariadne-tui/src/app.rs` | `deep::tests::pipeline_layers_a_wide_recall_into_the_block`, `deep::tests::memory_head_is_read_not_pointed_at` |
| `knowledge.deep_required` wait before final answer | Equivalent | `before_final` hook awaits the deep job out to budget, rides the note onto the tape and re-asks once per turn (`await_deep`) | `crates/ariadne-agent/src/agent.rs`, `crates/ariadne-know/src/deep.rs` | `agent::tests::before_final_hook_rides_the_memory_and_asks_once`, `deep::tests::await_deep_waits_out_the_budget_and_holds_the_answer` |
| Mid-turn second recall on material topic shift | Equivalent | Call-observer trigger tracker decides Shift; bounded no-wait deep job (`shift_deep_per_turn`, default 2) issues only while this turn's own recall is not pending | `crates/ariadne-know/src/trigger.rs`, `crates/ariadne-know/src/deep.rs` | `deep::tests::shift_recalls_are_bounded_per_turn`, `trigger::tests::*` |
| Background turn soak (`memory.auto_soak`, `DD_NO_SOAK`) | Equivalent | — | `crates/ariadne-agent/src/agent.rs`, `crates/ariadne-tui/src/app.rs` | `agent::tests::soak_hook_fires_only_for_substantive_finished_replies` |
| Tool output secret redaction (`redact.hpp`) | Equivalent | — | `crates/ariadne-agent/src/agent.rs` | `agent::tests::redacts_secrets_and_pem_blocks_without_touching_normal_text` |

---

## 2. Inference Transport & `/props`

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| OpenAI `/v1/chat/completions` SSE streaming + JSON fallback | Equivalent | — | `crates/ariadne-agent/src/llm.rs`, `sse.rs` | `sse::tests::*`, `llm::tests::parses_non_streaming_completion_with_tool_calls`, `parity::sse_protocol_fragmentation_malformed_eof_and_cancellation_parity` |
| Pre-first-token retry ladder, `Retry-After` cap (300s) & total budget (240s) | Equivalent | — | `crates/ariadne-agent/src/llm.rs` | `llm::tests::helpers_classify_statuses_and_retry_after`, `llm::tests::retries_429_then_streams_over_real_http` |
| Instant `Esc` / `Ctrl+C` interrupt during prefill & SSE streaming | Equivalent | — | `crates/ariadne-agent/src/llm.rs` | `llm::tests::interrupts_stalled_prefill_promptly` |
| `/props` probing (auto vision gating + `n_ctx` window sizing) | Equivalent | — | `crates/ariadne-agent/src/llm.rs`, `crates/ariadne-tui/src/app.rs` | `llm::tests::parses_server_props_and_applies_request_options` |
| Reasoning effort ladder (`off`–`ultra`), OpenRouter attribution, `model.extra` | Equivalent | `off` is now sent verbatim (PR #130) | `crates/ariadne-agent/src/llm.rs`, `crates/ariadne-core/src/config.rs` | `config::tests::parses_model_effort_attribution_extra_and_retry_total`, `llm::tests::parses_server_props_and_applies_request_options` |
| API key CTL header validation | Equivalent | — | `crates/ariadne-agent/src/llm.rs` | `llm::tests::rejects_control_characters_in_api_key` |
| Live `/slots` + `/metrics` polling panel | Equivalent | Landed via #61 (PR #102); fixture tests cover parsing/tolerance/rejection, but a live-server probe remains required at release sign-off | `crates/ariadne-tui/src/server_status.rs`, polling in `serve.rs` | `server_status::tests::parses_slots_fixture`, `slots_tolerates_missing_optional_fields`, `slots_rejects_malformed_input`, `parses_metrics_fixture` |

---

## 3. TUI, Slash Commands & Web Mission Control

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| Tabs (`ARIADNE` / `C++` / `AGENTS` / `HISTORY` / `OPTIONS`), 7 exact skins, `F12` help | Equivalent | — | `crates/ariadne-tui/src/tui.rs`, `markdown.rs` | `tui::tests::tab_bar_switches_via_f_keys_and_options_toggles`, `markdown::tests::skin_parse_and_cycle_includes_matrix` |
| Boxed chat/thought/tool/memory/error cards + `❐` copy + Markdown tables | Improved | BOM-free Windows `CF_UNICODETEXT` + Unix/SSH OSC 52 clipboard | `crates/ariadne-tui/src/tui.rs`, `markdown.rs` | `markdown::tests::renders_aligned_markdown_tables`, `tui::tests::encodes_utf16le_with_bom_for_windows_clipboard`, `tui::tests::osc52_formats_plain_tmux_and_utf8_safe_truncation`, `tui::tests::cached_entry_vrows_match_word_wrap`, `tui::tests::formats_mazemaker_recall_json_cleanly` |
| Window title + `OSC 11` skin background sync + Win11 DWM titlebar/icon | Improved | Cross-platform polish | `crates/ariadne-tui/src/tui.rs` | `tui::tests::theme_window_rgb_and_colorref_match_skin` |
| Slash commands: `/help`, `/clear`/`/new`, `/compact`, `/context`, `/confirm`, `/copy`, `/cron`, `/doctor`, `/effort`, `/exit`/`/quit`, `/gateway`, `/interrupt`, `/learn`, `/maze`, `/mcp`, `/model`, `/pin`, `/plan`, `/reasoning`, `/rebase`, `/resume`, `/retry`, `/save`, `/sessions`, `/sidebar`, `/skills`, `/skin`, `/status`, `/tab`, `/tools`, `/turns`, `/verbose`, `/web` | Equivalent | — | `crates/ariadne-tui/src/tui.rs` | `tui::tests::parses_known_slash_commands`, `tui::tests::parses_plan_rebase_context_and_tab_slash_commands` |
| Session-key persistence + dd-key-first resume with harness.jsonl fallback (`ae07a23`, #63) | Equivalent (documented deviation) | Upstream's MazeMaker label fallback is replaced by local `harness.jsonl` transcript reconstruction — the MCP memory client has no label-prefix lookup (`docs/UPSTREAM_SYNC.md` note 2) | `crates/ariadne-core/src/session.rs`, `crates/ariadne-core/src/history.rs`, `crates/ariadne-tui/src/main.rs` | `session::tests::save_by_key_then_reload_by_key_across_simulated_restart`, `history::tests::resume_falls_back_to_harness_jsonl_when_no_session_file_exists`, `history::tests::saved_session_wins_over_history_summary` |
| `/log [level]` runtime log-level switcher | Equivalent | Runtime `Logbook::set_level` | `crates/ariadne-tui/src/tui.rs`, `crates/ariadne-core/src/logbook.rs` | `tui::tests::parses_known_slash_commands`, `logbook::tests::filters_entries_by_log_level_and_counts_written` |
| Dynamic `/<mcp-server> [tool] [--help]` MCP shortcut | Equivalent | Resolves configured servers and renders tool details | `crates/ariadne-tui/src/tui.rs` | `tui::tests::*` (dynamic MCP resolution coverage; add explicit regression tests if absent) |
| `/tools <name>` dedicated schema modal | Equivalent | Dedicated read-only overlay: name, description, required fields, property types and full input schema; scrolls (↑↓/jk/PgUp/PgDn/Home), clamped on narrow terminals, Esc/q closes; transcript untouched, no tool executed | `crates/ariadne-tui/src/tui.rs` | `tui::tests::tools_name_opens_the_schema_modal_without_touching_the_transcript`, `tui::tests::tools_modal_scrolls_long_schemas_and_clamps`, `tui::tests::tools_modal_renders_on_narrow_and_wide_terminals`, `tui::tests::tools_unknown_name_reports_and_opens_nothing` |
| Embedded Web Mission Control (`ariadne web`, `/web`, `--serve --open`) | Improved | Host addition with Mazemaker-docs dark/light theme, sidebar views, live SSE metrics & `window_adjusted` events (PR #129) | `crates/ariadne-tui/src/serve.rs`, `dashboard.html` | `serve::tests::*` |
| Serve HTTP contract (`--serve`, `serve.api_key` / `DD_SERVE_KEY`, non-loopback key check, off-loopback `403`, `/health/detailed`, `409` busy) | Equivalent | Non-loopback binds refuse to start without key or paired device; off-loopback cleartext returns `403`; concurrent `/v1/chat/completions` returns `409 busy` (PR #130) | `crates/ariadne-tui/src/serve.rs`, `crates/ariadne-core/src/config.rs`, `main.rs` | `serve::tests::non_loopback_bind_requires_auth_and_scopes_and_busy_409_work` |
| Standalone 3D telemetry Panel binary (`539f98c`) | Missing | C++ GLFW+GL viewer; out of scope for the TUI/web host binary | — | — |

---

## 4. CLI Commands & Config / Env Surface

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| `tui`, `web [ADDR|PORT]`, `ask` / `-p` / stdin, `init`, `status`, `doctor`, `logs`, `tools`, `learn`, `skills`, `cron`, `gateway`, `sessions`, `desktop-health` | Partial | Single-binary subcommand CLI (intentional difference vs upstream's 3 binaries/flags) | `crates/ariadne-tui/src/main.rs` | `parity::cli_and_config_contract_parity` |
| `--home`, `--base-url`, `--model`, `--api-key`, `--resume`, `--serve`, `--open`, `--serve-key`, `--desktop`, `--read-only`, `--confirm`, `--no-vision` | Partial | Core flags match; `DD_SERVE_KEY` & `serve.api_key` added (PR #130); missing-config exit-2 refusal differs (`DD_HOME`/`~/ariadne` defaults) | `crates/ariadne-tui/src/main.rs`, `crates/ariadne-core/src/home.rs` | `parity::cli_and_config_contract_parity` |
| `config.yaml` + `DD_BASE_URL`, `DD_MODEL`, `DD_API_KEY`, `DD_WIRE_*`, `DD_MAX_TURNS`, `DD_REASONING_EFFORT`, `DD_NO_SOAK`, `DESKTOPD_SOCKET`, `DESKTOPD_TCP_ADDR` | Equivalent | — | `crates/ariadne-core/src/config.rs` | `config::tests::*`, `parity::cli_and_config_contract_parity` |
| `ariadne limbo` native stack lifecycle (`start/stop/status/restart/setup/command/logs/conf/report/bench/tune/afe/watch`; single-model + llama-server router mode, AFE guard) | Equivalent | — | `crates/ariadne-limbo/src/stack.rs`, `stack_conf.rs`, `spawn.rs`, `proc.rs` | `limbo::tests::*`, integration suites `argv_builders`, `model_resolution`, `pid_state` |
| `ariadne lab` Evolution Laboratory (W11): detached-worktree runner, strict corpus loader, scoped command runner, journal-fold scorecard, gated promotion/rollback | Partial | Host workflow implemented (incl. `#118` `ExperimentProposed` WAL publish + `--from-journal`); corpus/journal format differs from C++ (no cross-read) | `crates/ariadne-lab/src/lib.rs`, `worktree.rs`, `runner.rs`, `scorecard.rs`, `store.rs`, `corpus.rs` | `lab::tests::*`, integration suite `lab_cli` (worktree cleanup, quality-gated promote/rollback, tampered-journal refusal, usage errors) |
| Android APK & native binary packaging | Improved | Built & published via `.github/workflows/android.yml` and `release.yml` (dynamic Cargo version, WebView dashboard shell) | `android/`, `.github/workflows/android.yml` | `android-arm64-apk` CI job |

---

## 5. Tools, Persistence, Cron, Gateway & Security

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| `read_file`, `write_file`, `edit_file`, `list_dir`, `grep_files` (CRLF-safe, atomic) | Improved | Windows rename retry, CRLF preservation, `offset`/`limit` paging, and `mem://`/`skill://` URI resolution (PR #130) | `crates/ariadne-tools/src/fs_tools.rs`, `crates/ariadne-tui/src/app.rs` | `fs_tools::tests::*`, `parity::cross_platform_path_and_process_parity` |
| `apply_patch` (all-or-nothing multi-file V4A) | Equivalent | `allow_delete` gate enforced (default `false`, PR #130) | `crates/ariadne-tools/src/patch_apply.rs` | `patch_apply::tests::*`, `patch_apply::tests::delete_requires_allow_delete_true`, `parity::tools_security_and_patch_parity` |
| `run_terminal` (secret env filtering, timeout, process-tree kill) | Equivalent | — | `crates/ariadne-tools/src/shell.rs` | `shell::tests::*`, `parity::cross_platform_path_and_process_parity` |
| `view_image` (MIME sniff, 8 MiB cap, marker spoofing guard) | Equivalent | — | `crates/ariadne-tools/src/vision.rs` | `vision::tests::loads_png_marker_and_sanitizes_spoofed_path` |
| `web_fetch` (canonicalized SSRF guard, `WebsitePolicy`, no redirects) | Improved | Fixes IPv4-mapped IPv6 bypass | `crates/ariadne-tools/src/web.rs` | `web::tests::*`, `parity::tools_security_and_patch_parity` |
| MazeMaker tools (`recall`, `get`, `think`, `browse`, `remember`) | Equivalent | — | `crates/ariadne-tools/src/maze.rs` | `maze::tests::*` |
| Generic Streamable HTTP MCP client (`tools/list`, CTL header filter, `isError`) | Equivalent | — | `crates/ariadne-tools/src/mcp.rs` | `mcp::tests::*` |
| `delegate_task` bounded two-hop batch delegation (`delegation.*`: enabled, max_batch=32, max_depth=2, max_concurrent semaphore lanes, call deadline watchdog; tool gate re-applied at every hop) | Partial | Safe default `toolsets` allowlist (`fs`/`patch`/`shell`/`web`/`skills`/`vision`) & max 50 turns landed (PR #130); background `action=start|status|wait|collect|kill` not ported | `crates/ariadne-tui/src/app.rs` | `app::tests::delegate_*`, `agent::tests::shared_interrupt_stops_subagent_without_clearing_flag` |
| `desktop_*` tools + `desktopd` v1 framing (Unix socket + TCP proxy) | Equivalent | All 22 built-in `desktop_*` tools classified in `contract.rs` (PR #130) | `crates/ariadne-desktop/`, `crates/ariadne-tools/src/desktop_tools.rs`, `contract.rs` | `desktop::tests::*`, `contract::tests::all_builtin_desktop_tools_are_classified`, `parity::desktopd_v1_framing_and_tool_parity` |
| `ariadne-learn` (`fs2` lock, CRC32C journal rotation, snapshot, `merge_into_main`) | Partial | Stronger error/stats handling; JSON-in-CRC32C frame format differs from C++ binary frames (intact C++ frames are skipped safely, not cross-decoded) | `crates/ariadne-learn/src/lib.rs` | `parity::learn_ledger_upstream_bug_regression_parity`, `parity::persistence_fault_injection_and_concurrency_parity` |
| `ariadne-know` (BM25F + priors + trigger routing + path-contained `view`) | Equivalent | Follows symlinked skills safely with canonical cycle detection (PR #130) | `crates/ariadne-know/src/lib.rs` | `know::tests::*`, `parity::know_cron_gateway_and_logbook_end_to_end_parity` |
| `ariadne-cron` job CRUD, schedule parsing, CLI and `cron_*` tool contracts | Partial | Supports both 5-field UTC cron expressions (PR #130) and `hourly`/`every:<secs>`/`daily:HH:MM`/`once:<unix>`; `jobs.json` schema differs from C++ | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/main.rs` | `cron::tests::*`, `cron::tests::parses_5_field_utc_cron_expressions`, `parity::cli_and_config_contract_parity` |
| Cron per-job `model` / `base_url` overrides | Equivalent | Explicit endpoint overrides on top of shared provider routing | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs` | `cron::tests::routing_fields_roundtrip_and_default_cleanly`, `app::tests::cron_provider_routing_selects_profile_and_flags_unknown` |
| Cron provider selection (`job.provider`, smart routing) | Superset | Per-job `provider` resolution reuses the interactive routing policy (global defaults < active profile < `job.provider` < `job.model`/`job.base_url`) instead of forking credential logic; unknown providers fail with a distinct recorded error. Upstream `RC-0.3.0` ignores `job.provider` entirely, so this exceeds upstream; credential pools remain unmodeled in both | `crates/ariadne-tui/src/app.rs` | `app::tests::cron_provider_routing_selects_profile_and_flags_unknown` |
| Cron pre-run scripts (path confinement, bounded execution, process-group cancellation) | Equivalent | `ariadne-cron::script`: canonical-path confinement (traversal/symlink escapes rejected), argv-exact spawn, 1 MiB/stream bound, process-group kill on timeout; failing scripts gate the model run with a distinct recorded error | `crates/ariadne-cron/src/script.rs`, `crates/ariadne-tui/src/app.rs` | `cron::script::tests::*`, `app::tests::cron_script_failure_gates_model_run` |
| Cron skills injection and cron-specific prompt hint | Equivalent | Hint, script output, configured skill bodies, verbatim instruction; missing skills flagged in the audit, never silently dropped | `crates/ariadne-cron/src/prompt.rs`, `crates/ariadne-tui/src/app.rs` | `cron::prompt::tests::*`, `app::tests::cron_composes_prompt_with_script_output_and_skills` |
| Cron `[SILENT]` output suppression | Equivalent | Exact `[SILENT]` reply suppresses the session record; output file, job state, and learning record remain auditable. No external sender exists to suppress (see delivery row below) | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs` | `cron::tests::silent_output_marker_is_exact`, `app::tests::cron_silent_reply_suppresses_session_but_keeps_audit` |
| Cron non-blocking tick lock and shared active-turn arbitration | Equivalent | `TickLock` makes a contended tick a no-op (jobs stay due); serve-mode interactive turns claim the in-process gate so a cron run never interleaves on a single-sequence endpoint; two-phase `begin_run`/`record_result` bookkeeping survives mid-run crashes | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs`, `crates/ariadne-tui/src/serve.rs` | `app::tests::cron_tick_lock_makes_concurrent_tick_a_noop`, `app::tests::cron_parks_due_jobs_while_interactive_turn_holds_gate` |
| Cron per-job watchdog (`cron.timeout_seconds`) | Equivalent | Worker-thread run bounded by `timeout_seconds` (per job or `cron` default); interrupt flag plus grace window; timed-out runs recorded with a distinct `[cron watchdog]` result | `crates/ariadne-tui/src/app.rs` | `app::tests::cron_watchdog_records_distinct_timeout_result` |
| Cron local output files and session transcript persistence | Partial | Local artifacts exist and write failures are surfaced in runner results and `last_error` | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs` | `app::tests::run_due_cron_jobs_surfaces_partial_persistence_failure` |
| Cron external platform delivery adapters (Telegram/Discord/email senders) | Intentionally Excluded | Product boundary | — | Outputs saved to `<home>/cron/outputs/<job_id>/` and `<home>/state/sessions/cron-*.json`; no silent no-op delivery claims |
| `ariadne-gateway` device pairing (CSPRNG, SHA-256 hash, const-time eq, `NonceCache`, scopes) | Partial | Scoped device tokens (`chat`/`memory`/`tools`/`admin`) enforced on `--serve` (PR #130); full C++ relay / E2E / `/bridge/stream` / QR pairing protocol not ported | `crates/ariadne-gateway/src/lib.rs`, `crates/ariadne-tui/src/serve.rs` | `gateway::tests::*`, `serve::tests::replay_headers_and_desktop_snapshot_guard_work`, `serve::tests::non_loopback_bind_requires_auth_and_scopes_and_busy_409_work` |
| Rotating `Logbook` (PID per write, size rotation, `tail`) | Improved | Avoids stale cached PID across `fork()` | `crates/ariadne-core/src/logbook.rs` | `logbook::tests::rotates_log_files_when_max_bytes_exceeded` |

---

## 6. Manual-Only Verification

These require live external pods or an interactive terminal emulator and are not mocked in CI:

- Live `ITERFORM/limbo` `/v1` + `/props` + KV prefix reuse against GPU hardware (`ariadne doctor`).
- Live MazeMaker pod (`mazemaker_health`, `recall`, `get`, `think`, `browse`, `remember`).
- Live `ariadne-desktop` (`desktopd`) Podman pod over Unix socket or SSH TCP bridge (`ariadne desktop-health`, `desktop_snapshot` in Web Mission Control).
- Visual inspection of Windows 11 `DwmSetWindowAttribute` dark/tinted titlebar and `WM_SETICON` on classic Console Host, plus `OSC 11` background sync in Windows Terminal / Linux / macOS terminals.
- Real interactive clipboard paste / key-repeat / mouse-wheel UX in Windows Terminal and Linux terminals.


## 7. Autonomous Execution Loop (W17)

The upstream `RC-0.3.0` branch now documents W17 as implemented and verified. Its contract includes a model-proposed execution graph, runtime-owned trusted fields, durable revision journaling, task-level acceptance checks, bounded replanning/resume, verified-outcome learning, and lab hypotheses derived from execution journals. **Status (issue #94): implemented.** The W17 user-visible workflow is ported: a model-proposed execution graph rides a compatible tool interface, every node stays under validation/authorization/scheduling/journaling/verification, task-level acceptance criteria gate the terminal state, committed nodes are immutable and replay without side effects, verified outcomes feed the learn pipeline with journal references, and lab hypotheses derive from journaled bottlenecks. Requirement-by-requirement mapping:

| Upstream requirement | Rust implementation | Tests |
|---|---|---|
| Model proposes a structured execution graph through the compatible tool interface | `ariadne_exec::proposal` (`PROPOSAL_TOOL_NAME`, schema, trusted-field stripping); `Agent` intercepts proposals before registry dispatch and answers on the original call id | `proposal.rs`: `parses_a_valid_proposal`, `rejects_grants_in_task`, `tool_schema_matches_accepted_keys`, `stub_handler_fails_closed`; `agent.rs`: `proposal_tool_is_intercepted_and_answered_on_the_original_call_id` |
| Validation, authorization, scheduling, execution, journaling and verification enforced for every node | Coordinator pipeline: `validate_graph` → trusted grant set → scheduler waves → hash-chained WAL → verifier; fail-closed without a durable journal | `coordinator.rs`: `run_proposal_cannot_escape_the_trusted_grant_set`, `run_proposal_respects_depends_on_waves`, `run_proposal_requires_a_durable_journal`, `run_proposal_fail_closed_leaves_no_side_effects` |
| Task-level acceptance criteria; failed criteria produce a bounded, explainable replan/resume path | Shell-free criterion grammar (`task:all_committed`, `result:<node>:ok`, `invariant:...`) evaluated after execution; `TaskCheckPassed`/`TaskCheckFailed` WAL events; proposal `resume_task_id` + budgets | `verifier.rs`: `grammar_accepts_only_the_shell_free_forms`, `all_committed_and_node_results_evaluate_from_commitment`; `coordinator.rs`: `run_proposal_task_state_requires_every_criterion_to_pass` |
| Committed nodes never rewritten or re-executed; explicit recovery for uncertain side effects | `GraphRevisionAccepted` anchors each revision; `replaces` targets **failed** nodes only; committed nodes replay from the journal with a side-effect counter at zero | `coordinator.rs`: `run_proposal_resume_replays_committed_without_side_effects`, `run_proposal_cannot_replace_committed_node`, `run_proposal_failed_node_is_replaceable`; `verifier.rs`: `wal_crash_between_verified_and_committed_recovers_as_uncommitted` |
| Verified outcomes feed learning with traceable journal references | `ariadne-learn::task_outcome`: ingestion gate rejects records without task id + graph digest; drafts ride the existing Reviewer/probation/kill-switch/cap path; producer-side hook on the agent thread (wired in `app.rs`) | `task_outcome.rs`: gate rejection, strategy/failure-cause candidates, byte-for-byte determinism; `agent.rs`: `verified_outcome_hook_fires_only_for_executed_rounds` |
| Lab hypotheses derived from verified execution history cite the bottleneck's event seq | `ariadne-lab::derive`: pure fold over journal bytes → `BottleneckHypothesis` with cited seqs; CLI `ariadne lab derive --journal <dir>` | `derive.rs`: `hypotheses_cite_journaled_bottleneck_seqs`, `node_check_failures_become_hypotheses_too`, `clean_journals_derive_nothing` |
| Cancellation, partial failure, restart/recovery, denied capabilities, exhausted retry budgets covered by tests | Scheduler external cancel; WAL crash recovery; fail-closed grants; bounded replan budgets in the proposal schema | `scheduler.rs`: `external_cancel_prevents_execution`; `journal.rs`: `tampered_mid_chain_blocks_for_operator`, `scan_records_refuses_torn_and_blocked_journals`; coordinator/verifier rows above |

**Documented deviations (compatibility rationale):**
1. ~~Synchronous verified-outcome ingest~~ **Resolved by #117**: ingestion now runs on a dedicated consumer thread behind a bounded, drop-on-full queue sink (`ariadne-learn::task_outcome::VerifiedOutcomeSink`, capacity 64); the agent thread only does an O(1) `try_send`, so ledger IO never lands in the tool round. Push-only invariant (I9) still holds — only the producer side calls in, the consumer never pulls from the agent.
2. ~~No `ExperimentProposed` WAL publication from derive~~ **Resolved by #118**: `ariadne lab derive --journal <dir> --publish [--out-journal <dir>]` durably journals `JournalEntryKind::ExperimentProposed` events (idempotent per `(signature, cited_seqs)`, refuses tampered/blocked journals), and `ariadne lab run --from-journal <dir> --seed-cmd <prog>` consumes them as candidate seeds.
3. The criterion grammar is the shell-free subset of upstream's evaluator (documented in `verifier.rs`); free-form shell criteria are rejected at parse time rather than evaluated.

## 8. Moving RC-0.3.0 Baseline Notes

`ITERFORM/Ariadne@RC-0.3.0` is a moving branch, not an immutable tag. Never cite it as a tag or assume an earlier commit remains the baseline. Record the exact upstream branch SHA, Rust main SHA, and audit date in [`UPSTREAM_SYNC.md`](UPSTREAM_SYNC.md). The current snapshot is documented there. Matrix statuses describe only evidence reviewed for that snapshot; revalidate them after either branch moves.
