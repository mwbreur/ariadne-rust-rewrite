# Upstream Parity Matrix (`ITERFORM/Ariadne@RC-0.3.0`)

This matrix maps every user-facing subsystem, CLI/slash command, config key, tool, persistence store, and external integration in upstream C++20 `ITERFORM/Ariadne` (**baseline tag `RC-0.3.0` (commit `aaf0d30c1e2ceea54c7e5fb3d6e32d4e162e5b29`)**) to its current status and evidence in `ariadne-rust-rewrite`.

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
| `TapeWindow` refusal parsing, epochs, watermarks, `/compact` | Equivalent | — | `crates/ariadne-agent/src/tape.rs` | `tape::tests::*`, `parity::tape_window_refusal_epoch_and_watermark_parity` |
| Watermark / explicit `/rebase` with epoch advancement | Equivalent | — | `crates/ariadne-agent/src/tape.rs`, `agent.rs` | `tape::tests::rebase_preserves_system_note_and_latest_exchange`, `agent::tests::agent_rebase_updates_epoch_and_preserves_window` |
| Mid-turn steering + automatic prompt queue | Equivalent | — | `crates/ariadne-agent/src/agent.rs`, `crates/ariadne-tui/src/tui.rs` | `agent::tests::steer_hook_injects_user_prompts_between_tool_rounds`, `tui::tests::prompt_entered_while_busy_queues_and_esc_clears` |
| Turn-start auto-recall hook (`memory.auto_recall`) | Equivalent | — | `crates/ariadne-agent/src/agent.rs`, `crates/ariadne-tui/src/app.rs` | `agent::tests::recall_hook_prepends_memory_context_and_emits_event` |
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
| Reasoning effort ladder (`off`–`ultra`), OpenRouter attribution, `model.extra` | Equivalent | — | `crates/ariadne-agent/src/llm.rs`, `crates/ariadne-core/src/config.rs` | `config::tests::parses_model_effort_attribution_extra_and_retry_total`, `llm::tests::parses_server_props_and_applies_request_options` |
| API key CTL header validation | Equivalent | — | `crates/ariadne-agent/src/llm.rs` | `llm::tests::rejects_control_characters_in_api_key` |
| Live `/slots` + `/metrics` polling panel | Missing | Minor gap | — | Not yet ported |

---

## 3. TUI, Slash Commands & Web Mission Control

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| Tabs (`ARIADNE` / `C++` / `AGENTS` / `HISTORY` / `OPTIONS`), 7 exact skins, `F12` help | Equivalent | — | `crates/ariadne-tui/src/tui.rs`, `markdown.rs` | `tui::tests::tab_bar_switches_via_f_keys_and_options_toggles`, `markdown::tests::skin_parse_and_cycle_includes_matrix` |
| Boxed chat/thought/tool/memory/error cards + `❐` copy + Markdown tables | Improved | BOM-free Windows `CF_UNICODETEXT` + Unix/SSH OSC 52 clipboard | `crates/ariadne-tui/src/tui.rs`, `markdown.rs` | `markdown::tests::renders_aligned_markdown_tables`, `tui::tests::encodes_utf16le_with_bom_for_windows_clipboard`, `tui::tests::osc52_formats_plain_tmux_and_utf8_safe_truncation`, `tui::tests::cached_entry_vrows_match_word_wrap`, `tui::tests::formats_mazemaker_recall_json_cleanly` |
| Window title + `OSC 11` skin background sync + Win11 DWM titlebar/icon | Improved | Cross-platform polish | `crates/ariadne-tui/src/tui.rs` | `tui::tests::theme_window_rgb_and_colorref_match_skin` |
| Slash commands: `/help`, `/clear`/`/new`, `/compact`, `/context`, `/confirm`, `/copy`, `/cron`, `/doctor`, `/effort`, `/exit`/`/quit`, `/gateway`, `/interrupt`, `/learn`, `/maze`, `/mcp`, `/model`, `/pin`, `/plan`, `/reasoning`, `/rebase`, `/resume`, `/retry`, `/save`, `/sessions`, `/sidebar`, `/skills`, `/skin`, `/status`, `/tab`, `/tools`, `/turns`, `/verbose`, `/web` | Equivalent | — | `crates/ariadne-tui/src/tui.rs` | `tui::tests::parses_known_slash_commands`, `tui::tests::parses_plan_rebase_context_and_tab_slash_commands` |
| `/log [level]` runtime log-level switcher | Equivalent | Runtime `Logbook::set_level` | `crates/ariadne-tui/src/tui.rs`, `crates/ariadne-core/src/logbook.rs` | `tui::tests::parses_known_slash_commands`, `logbook::tests::filters_entries_by_log_level_and_counts_written` |
| Dynamic `/<mcp-server> [tool] [--help]` MCP shortcut | Equivalent | Resolves configured servers and renders tool details | `crates/ariadne-tui/src/tui.rs` | `tui::tests::*` (dynamic MCP resolution coverage; add explicit regression tests if absent) |
| `/tools <name>` dedicated schema modal | Partial | Tool details are rendered as transcript notices, not a dedicated modal | `crates/ariadne-tui/src/tui.rs` | Manual UI verification required |
| Embedded Web Mission Control (`ariadne web`, `/web`, `--serve --open`) | Improved | Host addition | `crates/ariadne-tui/src/serve.rs`, `dashboard.html` | `serve::tests::*` |

---

## 4. CLI Commands & Config / Env Surface

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| `tui`, `web [ADDR|PORT]`, `ask` / `-p` / stdin, `init`, `status`, `doctor`, `logs`, `tools`, `learn`, `skills`, `cron`, `gateway`, `sessions`, `desktop-health` | Equivalent | — | `crates/ariadne-tui/src/main.rs` | `parity::cli_and_config_contract_parity` |
| `--home`, `--base-url`, `--model`, `--api-key`, `--resume`, `--serve`, `--open`, `--serve-key`, `--desktop`, `--read-only`, `--confirm`, `--no-vision` | Equivalent | — | `crates/ariadne-tui/src/main.rs` | `parity::cli_and_config_contract_parity` |
| `config.yaml` + `DD_BASE_URL`, `DD_MODEL`, `DD_API_KEY`, `DD_WIRE_*`, `DD_MAX_TURNS`, `DD_REASONING_EFFORT`, `DD_NO_SOAK`, `DESKTOPD_SOCKET`, `DESKTOPD_TCP_ADDR` | Equivalent | — | `crates/ariadne-core/src/config.rs` | `config::tests::*`, `parity::cli_and_config_contract_parity` |
| `ariadne limbo` native stack lifecycle (`start/stop/status/restart/setup/command/logs/conf/report/bench/tune/afe/watch`; single-model + llama-server router mode, AFE guard) | Equivalent | — | `crates/ariadne-limbo/src/stack.rs`, `stack_conf.rs`, `spawn.rs`, `proc.rs` | `limbo::tests::*`, integration suites `argv_builders`, `model_resolution`, `pid_state` |
| `ariadne lab` Evolution Laboratory (W11): detached-worktree runner, strict corpus loader, scoped command runner, journal-fold scorecard, gated promotion/rollback | Equivalent | — | `crates/ariadne-lab/src/lib.rs`, `worktree.rs`, `runner.rs`, `scorecard.rs`, `store.rs`, `corpus.rs` | `lab::tests::*`, integration suite `lab_cli` (worktree cleanup, quality-gated promote/rollback, tampered-journal refusal, usage errors) |
| `android/build.sh` & native OS installer | Intentionally Excluded | Product boundary | — | Host binary distributed via GitHub Releases |

---

## 5. Tools, Persistence, Cron, Gateway & Security

| Upstream Feature (`RC-0.3.0`) | Status | Type | Rust Source | Test Evidence |
|---|---|---|---|---|
| `read_file`, `write_file`, `edit_file`, `list_dir`, `grep_files` (CRLF-safe, atomic) | Improved | Windows rename retry + CRLF preservation | `crates/ariadne-tools/src/fs_tools.rs` | `fs_tools::tests::*`, `parity::cross_platform_path_and_process_parity` |
| `apply_patch` (all-or-nothing multi-file V4A) | Equivalent | — | `crates/ariadne-tools/src/patch_apply.rs` | `patch_apply::tests::*`, `parity::tools_security_and_patch_parity` |
| `run_terminal` (secret env filtering, timeout, process-tree kill) | Equivalent | — | `crates/ariadne-tools/src/shell.rs` | `shell::tests::*`, `parity::cross_platform_path_and_process_parity` |
| `view_image` (MIME sniff, 8 MiB cap, marker spoofing guard) | Equivalent | — | `crates/ariadne-tools/src/vision.rs` | `vision::tests::loads_png_marker_and_sanitizes_spoofed_path` |
| `web_fetch` (canonicalized SSRF guard, `WebsitePolicy`, no redirects) | Improved | Fixes IPv4-mapped IPv6 bypass | `crates/ariadne-tools/src/web.rs` | `web::tests::*`, `parity::tools_security_and_patch_parity` |
| MazeMaker tools (`recall`, `get`, `think`, `browse`, `remember`) | Equivalent | — | `crates/ariadne-tools/src/maze.rs` | `maze::tests::*` |
| Generic Streamable HTTP MCP client (`tools/list`, CTL header filter, `isError`) | Equivalent | — | `crates/ariadne-tools/src/mcp.rs` | `mcp::tests::*` |
| `delegate_task` bounded non-nesting subagent | Equivalent | — | `crates/ariadne-tui/src/app.rs` | `agent::tests::shared_interrupt_stops_subagent_without_clearing_flag` |
| `desktop_*` tools + `desktopd` v1 framing (Unix socket + TCP proxy) | Equivalent | — | `crates/ariadne-desktop/`, `crates/ariadne-tools/src/desktop_tools.rs` | `desktop::tests::*`, `parity::desktopd_v1_framing_and_tool_parity` |
| `ariadne-learn` (`fs2` lock, CRC32C journal rotation, snapshot, `merge_into_main`) | Improved | Fixes upstream ignored error & stale-stats bugs | `crates/ariadne-learn/src/lib.rs` | `parity::learn_ledger_upstream_bug_regression_parity`, `parity::persistence_fault_injection_and_concurrency_parity` |
| `ariadne-know` (BM25F + priors + trigger routing + path-contained `view`) | Equivalent | — | `crates/ariadne-know/src/lib.rs` | `know::tests::*`, `parity::know_cron_gateway_and_logbook_end_to_end_parity` |
| `ariadne-cron` job CRUD, schedule parsing, CLI and `cron_*` tool contracts | Equivalent | Host-side CRUD surface | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/main.rs` | `cron::tests::*`, `parity::cli_and_config_contract_parity` |
| Cron per-job `model` / `base_url` overrides | Partial | Explicit endpoint overrides; not upstream provider routing | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs` | `cron::tests::routing_fields_roundtrip_and_default_cleanly` |
| Cron provider selection (`job.provider`, smart routing, credential pools) | Missing | Rust currently does not model upstream provider selection; model/base URL overrides are narrower | — | Not implemented / no parity test |
| Cron pre-run scripts (path confinement, bounded execution, process-group cancellation) | Missing | No Rust pre-run hook | — | Not implemented / no parity test |
| Cron skills injection and cron-specific prompt hint | Missing | Runner currently submits `job.prompt` directly | `crates/ariadne-tui/src/app.rs` | No parity test |
| Cron `[SILENT]` output suppression | Partial | Exact `[SILENT]` reply suppresses the session record; output file, job state, and learning record remain auditable. No external sender exists to suppress (see delivery row below) | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs` | `cron::tests::silent_output_marker_is_exact` |
| Cron non-blocking tick lock and shared active-turn arbitration | Missing | Duplicate-tick / interactive-turn coordination not yet shown equivalent | — | No parity test |
| Cron per-job watchdog (`cron.timeout_seconds`) | Missing | No per-job timeout enforcement in the runner | `crates/ariadne-tui/src/app.rs` | No parity test |
| Cron local output files and session transcript persistence | Partial | Local artifacts exist and write failures are surfaced in runner results and `last_error` | `crates/ariadne-cron/src/lib.rs`, `crates/ariadne-tui/src/app.rs` | `app::tests::run_due_cron_jobs_surfaces_partial_persistence_failure` |
| Cron external platform delivery adapters (Telegram/Discord/email senders) | Intentionally Excluded | Product boundary | — | Outputs saved to `<home>/cron/outputs/<job_id>/` and `<home>/state/sessions/cron-*.json`; no silent no-op delivery claims |
| `ariadne-gateway` device pairing (CSPRNG, SHA-256 hash, const-time eq, `NonceCache`) | Improved | Replay protection wired into `--serve` | `crates/ariadne-gateway/src/lib.rs`, `crates/ariadne-tui/src/serve.rs` | `gateway::tests::*`, `serve::tests::replay_headers_and_desktop_snapshot_guard_work` |
| Rotating `Logbook` (PID per write, size rotation, `tail`) | Improved | Avoids stale cached PID across `fork()` | `crates/ariadne-core/src/logbook.rs` | `logbook::tests::rotates_log_files_when_max_bytes_exceeded` |

---

## 6. Manual-Only Verification

These require live external pods or an interactive terminal emulator and are not mocked in CI:

- Live `ITERFORM/limbo` `/v1` + `/props` + KV prefix reuse against GPU hardware (`ariadne doctor`).
- Live MazeMaker pod (`mazemaker_health`, `recall`, `get`, `think`, `browse`, `remember`).
- Live `ariadne-desktop` (`desktopd`) Podman pod over Unix socket or SSH TCP bridge (`ariadne desktop-health`, `desktop_snapshot` in Web Mission Control).
- Visual inspection of Windows 11 `DwmSetWindowAttribute` dark/tinted titlebar and `WM_SETICON` on classic Console Host, plus `OSC 11` background sync in Windows Terminal / Linux / macOS terminals.
- Real interactive clipboard paste / key-repeat / mouse-wheel UX in Windows Terminal and Linux terminals.


## 7. RC-0.3.0 Baseline Notes

This matrix is anchored to the immutable upstream tag `RC-0.3.0`
(commit `aaf0d30c1e2ceea54c7e5fb3d6e32d4e162e5b29`), not the older
`23b7bf6` snapshot. The table records the Rust implementation observed at
the time of this audit; a status of Equivalent or Improved should be retained
only while its cited tests continue to pass.

The upstream release notes in `docs/PARITY.md` describe deeper sub-agent
delegation (up to two hops and batched tasks), a complete cron execution
pipeline, and layered deep recall. These contracts are tracked separately in
`docs/RC_0.3.0_GAP_AUDIT.md` because their differences are behavioral and
cannot be represented accurately by a single broad feature row.
