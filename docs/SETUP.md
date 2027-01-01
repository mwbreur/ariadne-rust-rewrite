# Connecting Ariadne to Your LLM & Memory Stack

Ariadne was built **first and foremost** to run with **[`ITERFORM/limbo`](https://github.com/ITERFORM/limbo)** and **MazeMaker** — and it also works cleanly with any OpenAI-compatible `/v1` server (llama.cpp, Ollama, LM Studio, vLLM, OpenRouter, OpenAI, Groq, Together, DeepSeek).

---

## 1. Recommended Stack: `ITERFORM/limbo` + MazeMaker

Ariadne is designed from the ground up around the ITERFORM ecosystem:

- **[`ITERFORM/limbo`](https://github.com/ITERFORM/limbo)** — the primary inference stack. Connecting Ariadne to `limbo` (default `http://127.0.0.1:8080/v1`) unlocks:
  - Automatic `/props` capability probing (vision support + KV pool `n_ctx` sizing)
  - Prefix-stable KV cache reuse (`reuse %` telemetry in the TUI sidebar)
  - Live `gen` and `prefill` `t/s` throughput gauges and sparkline
  - Graceful context-window refusal parsing and epoch-bumping `/rebase`
- **MazeMaker** — the persistent semantic memory graph (default `http://127.0.0.1:8765`). With MazeMaker connected, Ariadne adds:
  - Automatic turn-start memory recall rendered in upstream row format (`#id thought/turn MM-DD HH:MM  “user” → assistant`)
  - Redacted background post-turn soaking (`auto_soak`, disable with `DD_NO_SOAK=1`)
  - Revisioned cross-session `/plan` ledger (`ariadne:plan:<session>:<rev>`)
  - Live `nodes · edges` corpus counts in the sidebar
  - Full read/write tools (`mazemaker_recall`, `mazemaker_get`, `mazemaker_think`, `mazemaker_browse`, `mazemaker_remember`)
- **`ariadne-desktop` (`desktopd`)** *(optional)* — isolated Linux X11 desktop pod for grounded GUI actions and Web Mission Control's Live Desktop Preview. See [`docs/PODS.md`](PODS.md).

### Default `config.yaml` (zero-config for `limbo` + MazeMaker on localhost)

```yaml
model:
  base_url: "http://127.0.0.1:8080/v1"
  name: "qwen4-35b-a3b-gsq-rco-iq2_s"
  api_key: ""
  vision: true

memory:
  mazemaker_url: "http://127.0.0.1:8765"
  auto_recall: true
  auto_soak: true
  deep:                      # optional — layered & deferred recall (#95); defaults shown
    deep_ms: 8000            # turn-start wait ceiling for the pod's recall
    deep_recall_ms: 20000    # past-questions / measured-patience ceiling / before-final budget
    shift_deep_per_turn: 2   # max mid-turn topic-shift recalls per turn
    proactive: true          # end-of-turn prefetch when the ledger is open
    deep_required: true      # wait before finalizing when a turn's recall is pending
```

### Remote homelab / SSH tunnel

If `limbo` and MazeMaker run on another machine, forward their ports locally and keep the default `127.0.0.1` URLs:

```bash
ssh -N \
  -L 8080:127.0.0.1:8080 \
  -L 8765:127.0.0.1:8765 \
  user@your-llm-host
```

Verify everything is reachable:

```bash
# Linux / macOS
./target/release/ariadne doctor

# Windows (PowerShell)
.\target\release\ariadne.exe doctor
```

---

## 2. 60-Second Quick Setup

1. Scaffold your config directory (`~/ariadne/` on Linux/macOS, `%USERPROFILE%\ariadne\` on Windows):
   ```bash
   ariadne init
   ```
2. Edit `config.yaml` using one of the templates below — or skip editing and pass `--base-url`, `--model`, and `--api-key` (or `DD_*` env vars).
3. Test your connection:
   ```bash
   ariadne doctor
   ```
4. Launch the TUI (`ariadne`) or Web Mission Control (`ariadne web`).

---

## 3. Using Other LLM Backends

Any endpoint implementing OpenAI's `/v1/chat/completions` (and optionally `/v1/models` and `/props`) works out of the box.

### llama.cpp (`llama-server`)

```yaml
model:
  base_url: "http://127.0.0.1:8080/v1"
  name: "your-loaded-model"
  api_key: ""
  vision: true # auto-disabled if /props reports no vision support
```

### Ollama

```yaml
model:
  base_url: "http://127.0.0.1:11434/v1"
  name: "qwen2.5-coder:32b"
  api_key: "ollama"
  vision: false
```

Quick test without editing config:

```bash
ariadne --base-url http://127.0.0.1:11434/v1 --model qwen2.5-coder:32b --no-vision
```

### LM Studio

Enable the Local Server in LM Studio (default port `1234`):

```yaml
model:
  base_url: "http://127.0.0.1:1234/v1"
  name: "loaded-model-identifier"
  api_key: "lm-studio"
  vision: false
```

### vLLM

```yaml
model:
  base_url: "http://127.0.0.1:8000/v1"
  name: "Qwen/Qwen2.5-Coder-32B-Instruct"
  api_key: ""
  vision: false
```

### OpenRouter

Ariadne supports OpenRouter attribution headers, the reasoning effort ladder (`off`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`), and `model.extra` passthrough for provider routing:

```yaml
model:
  base_url: "https://openrouter.ai/api/v1"
  name: "anthropic/claude-sonnet-4"
  api_key: "sk-or-v1-..."
  vision: true
  reasoning_effort: "medium"
  referer: "https://github.com/mwbreur/ariadne-rust-rewrite"
  app_title: "Ariadne"
  extra:
    provider:
      allow_fallbacks: true
```

### OpenAI / Groq / Together / DeepSeek

```yaml
model:
  base_url: "https://api.openai.com/v1" # or https://api.groq.com/openai/v1, https://api.deepseek.com/v1, etc.
  name: "gpt-4.1"
  api_key: "sk-..."
  vision: true
```

> **Tip:** Prefer setting `DD_API_KEY` in your shell environment rather than committing keys to `config.yaml`.

---

## 4. Optional Integrations & Standalone Mode

### Running without MazeMaker (standalone)

If you don't run MazeMaker yet, clear `mazemaker_url` so Ariadne starts cleanly without memory probing:

```yaml
memory:
  mazemaker_url: ""
  auto_recall: false
  auto_soak: false
```

*(You can still keep MazeMaker enabled for recall while disabling automatic turn soaking with `DD_NO_SOAK=1`.)*

### Adding External MCP Servers

```yaml
mcp:
  servers:
    docs:
      url: "http://127.0.0.1:9100/mcp"
      headers:
        Authorization: "Bearer ${DOCS_TOKEN}"
      timeout_ms: 30000
      enabled: true
```

### Connecting `desktopd`

See [`docs/PODS.md`](PODS.md) for configuring `desktop.socket_path` (Linux Unix socket) or `desktop.tcp_addr` (Windows / SSH-forwarded TCP bridge).

---

## 5. Environment Variables & CLI Flags

Environment variables override `config.yaml`; CLI flags override both.

| Variable | Effect |
|---|---|
| `DD_HOME` | Override Ariadne home directory (default `~/ariadne`) |
| `DD_BASE_URL` | Override `model.base_url` |
| `DD_MODEL` | Override `model.name` |
| `DD_API_KEY` | Override `model.api_key` |
| `DD_REASONING_EFFORT` | Set `off` / `low` / `medium` / `high` / `xhigh` / `max` / `ultra` |
| `DD_MAX_TURNS` | Override `agent.max_iterations` (default `64`) |
| `DD_NO_SOAK` | Set to `1`/`true` to disable automatic post-turn MazeMaker soaking |
| `DD_WIRE_ATTEMPTS` | Retry attempts on transient transport/429/5xx errors (default `3`) |
| `DD_WIRE_BUDGET_MS` | Per-call retry budget in ms (default `60000`) |
| `DD_WIRE_CAP_MS` | Max single `Retry-After` sleep in ms (default `300000`) |
| `DD_WIRE_TOTAL_MS` | Total `Retry-After` wait budget in ms (default `240000`) |
| `DESKTOPD_SOCKET` | Override Linux `desktopd` Unix socket path |
| `DESKTOPD_TCP_ADDR` | Override `desktopd` TCP address (e.g. `127.0.0.1:9443`) |

---

## 6. Execution Fabric — sandboxed shells, capability grants and verified commits

Everything lives under `execution.fabric` in your `config.yaml`. It is **off by default** — with the defaults, shells run exactly as they did before the fabric existed and no independent verification happens. `ariadne doctor` tells you what is actually configured: a `fabric` line (enabled/disabled + effective profile), this host's real sandbox capability lines, and the commit-gate roster — or an explicit *"mutating nodes are NOT verified"* warning when no adapters are configured.

### Defaults, honestly

| Setting | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | The fabric is entirely inactive |
| `process_profile` | `"full"` | Documented pass-through (below). An *unknown* profile name also falls back to `full` — check with `ariadne doctor`. |
| `grants` | `[]` | No capability grants |
| `commit_gate_adapters` | `[]` | Mutating nodes are **not** independently verified |
| `journal_dir`, `artifact_dir` | `""` | Empty = no durable exec journal (the coordinator runs without a WAL; a configured-but-unopenable journal dir is refused fail-closed) |
| `max_parallel` | `1` | One coordinated node at a time |

### Profiles: `full` → `restricted` → `sandboxed`

- **`full`** — explicit pass-through on every platform. No env strip, rlimits, namespaces, Landlock or seccomp is applied, *by configuration*; each command result's `sandbox` key says so.
- **`restricted`** — Linux only. The child environment is stripped to hygiene-filtered variables; configured rlimits apply; user + mount namespaces are established (plus a private network namespace unless a live `net.read` grant allows host network); `no-new-privs` is set. Landlock and seccomp are applied best-effort — what the kernel actually accepted is reported per command, never silently assumed. Works on every Linux architecture.
- **`sandboxed`** — `restricted`, plus Landlock and seccomp-bpf become *required*: if either is unavailable the command is refused fail-closed. seccomp additionally needs a verified syscall table, which exists for x86_64-linux only; other architectures (e.g. aarch64) are refused up front with the reason — never silently downgraded. Use `restricted` there.
- On Windows/macOS/Android both hardened profiles are refused fail-closed with an explicit reason (`sandbox unavailable on {os}`); use `full` there.

Per-command tool output carries a `sandbox` key describing what the kernel **actually** enforced, while `ariadne doctor` shows what is **configured**. Read both before trusting any isolation claim — including `REFUSED by sandbox` results, which are fail-closed refusals, not bugs.

### Grants: least privilege, expiry and budgets

```yaml
execution:
  fabric:
    enabled: true
    process_profile: restricted
    grants:
      - capability: fs.read      # shapes the sandbox policy's directory allow-list
        scope: "*"               # "*" or empty = the workspace dir; else a literal path
        budget: 0                # budgets are consulted for net.read (must be > 0)
        expires_unix: 0          # unix seconds; 0 = never expires
```

- Sandbox-shaping capabilities today: `fs.read`, `fs.write`, `net.read`. (`process.spawn`/`ext.write` exist in the grant ledger for delegation and do not widen or narrow kernel isolation.)
- Without a **live** `net.read` grant (budget > 0 and unexpired), children get a private network namespace, and socket syscalls are killed where seccomp applies. Expired or budget-exhausted grants stop being honoured; delegated child agents receive strictly attenuated copies of the parent grants (unspent budget only, wildcard write/process scopes narrowed to the workspace).

### Commit-gate adapters — verified commits, and their honest limit

```yaml
    commit_gate_adapters:
      - kind: build                        # or test | invariant
        command: "cargo check --workspace" # required for build/test kinds
        timeout_secs: 300                  # 0 = default 120 s; hard cap 3600 s
        max_output_bytes: 0                # 0 = default 1 MiB; exec clamps to 64 MiB
      - kind: invariant
        must_exist: ["Cargo.toml"]         # at least one path rule required
```

Unknown `kind`, a missing `command`, or a pathless invariant is rejected **at config load** with the reason — invalid gate configs never ship silently. An empty adapter list means the gate verifies nothing, and doctor says so explicitly.

**Honest limit:** verification runs *after* the mutating operation; the gate decides whether the node's result is committed (`Verifying → Verified → Committed`, journaled) or marked `NodeFailed`. It cannot undo arbitrary side effects (writes outside the sandbox, API calls). The sandbox bounds blast radius; the journal records what happened; neither is a time machine.

### Templates

[`examples/config-fabric-starter.yaml`](../examples/config-fabric-starter.yaml) (any Linux arch, `restricted`) and [`examples/config-fabric-restrictive.yaml`](../examples/config-fabric-restrictive.yaml) (x86_64-linux, `sandboxed`, narrowed write scope, time-boxed network recipe) are checked in and **loaded + validated by the test suite on every `cargo test`**, so they cannot drift from the schema. Copy their `execution:` blocks into your own `config.yaml`.

---

## 7. Troubleshooting

Start with `ariadne doctor`: it probes the LLM endpoint's `/models` route,
checks that your configured `model.name` is actually offered, and prints a
`fix:` line naming the exact config key to change. It exits non-zero when
the LLM endpoint is unreachable or rejecting requests, so scripts can gate
on it. MazeMaker being offline is reported with guidance but does not fail
doctor — standalone mode is a supported first run.

- **`llm ERROR ... fix: is your inference server running`**: nothing answered
  at `model.base_url`. Start your engine, or correct the host/port (and keep
  the `/v1` suffix) in `config.yaml`, or pass `--base-url URL` for one run.
- **`llm ERROR HTTP 401/403`**: the endpoint needs a valid API key. Set
  `model.api_key` in `config.yaml`, or `DD_API_KEY` in the environment, or
  pass `--api-key`. Doctor tells you whether a key was configured at all.
- **`llm ERROR HTTP 404`**: no `/models` route at that URL — `model.base_url`
  probably misses the `/v1` suffix or points at the wrong port.
- **`llm WARNING ... model '...' not in endpoint list`**: the endpoint is up
  but does not list your `model.name`; doctor prints the models it does
  offer. Set `model.name` to one of those (or `--model NAME`). Ignore the
  warning if your endpoint accepts aliases it does not list.
- **`config not found — using built-in defaults`**: you have not run
  `ariadne init` yet, so the limbo-on-`127.0.0.1:8080` defaults apply.
  Run `init`, edit `config.yaml`, then `ariadne doctor` again.
- **`mazemaker offline`**: start MazeMaker, or clear `memory.mazemaker_url`
  (`""`) in `config.yaml` to run standalone without memory probing.
- **`connection failed` / refused port**: Run `ariadne doctor` to see which endpoint failed (`llm`, `mazemaker`, `desktopd`). Check that your server is listening on the expected host/port (and includes `/v1` in `model.base_url`).
- **Image/vision errors on text-only models**: Pass `--no-vision` or set `model.vision: false`. (For `limbo` / `llama.cpp`, `/props` auto-detects this.)
- **Rate-limit waits too long or too short**: Tune `DD_WIRE_CAP_MS` and `DD_WIRE_TOTAL_MS`.
- **Switch model or effort live inside the TUI**: Use `/model <name>` and `/effort <level>` without restarting.
- **Safer execution on unfamiliar repos**: Launch with `--confirm` (prompts `[y/N]` before mutating tools) or `--read-only`.
- **Windows port `19443` permission error (`os error 10013`)**: Windows Hyper-V/WSL reserves `19362–19461`; forward `127.0.0.1:9443 → remote:19443` and set `desktop.tcp_addr: "127.0.0.1:9443"`.
- **`REFUSED by sandbox` / `sandbox unavailable on windows`**: the execution fabric fails closed — hardened profiles require Linux (`sandboxed` additionally requires x86_64 plus Landlock/seccomp support). Use the default `full` profile there, or `restricted` on non-x86_64 Linux. See §6 and `examples/config-fabric-*.yaml`.

---

## 8. Verifying release downloads & OS trust prompts

Release binaries are **unsigned**, so Windows SmartScreen and macOS
Gatekeeper will warn on first run. That is expected for an unsigned
hobbyist build; the published SHA-256 checksums are the trust anchor.
Download `SHA256SUMS.txt` (Windows/Linux/Android) or
`SHA256SUMS-macos.txt` (macOS) from the same release as your binary and
verify before running it — full commands and the exact SmartScreen /
Gatekeeper click-paths are in the README's
[Verify your download](../README.md#verify-your-download-checksums--os-trust-prompts)
section. If a checksum does not match, do not run the file.

**Signing & distribution decision (recorded 2027-01-01, issue #77):** code
signing and Apple notarization are **explicitly deferred**. A code-signing
certificate plus the $99/year Apple Developer account and a notarization
pipeline cost more than this hobbyist project's distribution warrants at its
current size. The trust anchors are the published SHA-256 checksums and
building from source (Rust 1.85+; `cargo install --git` works today). Revisit
if the user base grows, if binaries start circulating outside this repo's
Releases page, or if store/distro distribution becomes a goal. Scoop/winget
manifests are deferred for the same reason — until release cadence proves
stable.
