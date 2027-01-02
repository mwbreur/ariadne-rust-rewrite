<p align="center">
  <img src="assets/ariadne.png" alt="Ariadne (Rust) logo" width="144" />
</p>

<h1 align="center">ARIADNE (Rust)</h1>

<h3 align="center">A native Rust agent harness built to outgrow its own assumptions.</h3>

<p align="center">
  <strong>One native binary. A live inference engine. A context architecture that knows when to forget.</strong><br />
  <em>Host-side Rust rewrite of <a href="https://github.com/ITERFORM/Ariadne">ITERFORM/Ariadne</a> (C++20) — reusing the existing pods and daemons while targeting Windows &amp; Linux first.</em>
</p>

<p align="center">
  <code>Rust 2024</code> · <code>Cargo Workspace (12 crates)</code> · <code>ratatui</code> · <code>reqwest + rustls</code> · <code>OpenAI-compatible /v1</code> · <code>Windows &amp; Linux</code>
</p>

---

**Quick links:** [`docs/`](docs/README.md) · [`docs/SETUP.md`](docs/SETUP.md) · [`docs/PARITY_MATRIX.md`](docs/PARITY_MATRIX.md) · [`docs/RC_0.3.0_GAP_AUDIT.md`](docs/RC_0.3.0_GAP_AUDIT.md) · [`PLAN.md`](PLAN.md) · [`CHANGELOG.md`](CHANGELOG.md) · [`docs/PODS.md`](docs/PODS.md)

## Try it in two minutes

1. Download the binary for your platform from
   [GitHub Releases](https://github.com/mwbreur/ariadne-rust-rewrite/releases)
   (Windows, Linux, Android; macOS best-effort) — or build from source below.
2. You need an OpenAI-compatible inference endpoint. The defaults assume
   `limbo` at `http://127.0.0.1:8080/v1` and MazeMaker at
   `http://127.0.0.1:8765`; llama.cpp, Ollama, LM Studio, vLLM, OpenRouter
   and OpenAI also work — copy-paste configs are in
   [`docs/SETUP.md`](docs/SETUP.md), including running without MazeMaker.
3. Scaffold config, verify the connection, launch:

```bash
ariadne init     # creates ~/ariadne/ (or %USERPROFILE%\ariadne\ on Windows)
ariadne doctor   # checks endpoint, memory, tools — start here when stuck
ariadne          # TUI; or `ariadne web` for Web Mission Control
```

<p align="center">
  <img src="assets/tui-screenshot.png" alt="Ariadne TUI mid-conversation: reasoning card, streamed markdown answer and the live session, engine, tape and tools sidebar (neural skin)" width="960">
</p>
<p align="center"><em>The TUI mid-conversation — reasoning cards, streamed answers and the live telemetry sidebar (<code>neural</code> skin). Demo session with synthetic content; no private data in frame.</em></p>

**Status, honestly:** this is an actively developed Rust rewrite chasing
parity with upstream C++ Ariadne. The core loop, TUI, web UI, cron, gateway
and learning systems work and are CI-tested on Windows + Linux, but some
upstream behaviours are still partial — the
[parity matrix](docs/PARITY_MATRIX.md) says exactly which, and the open
issues track the rest. Expect a capable tool that is still growing, not a
finished product.

<p align="center">
  <img src="assets/ariadne-help.svg" alt="Terminal window showing the exact text printed by ariadne --help (v1.7.5): commands for the TUI, Web Mission Control, ask, init, doctor, cron, gateway, provider and more, plus all CLI flags" width="100%" />
</p>

<p align="center"><em>The real <code>ariadne --help</code> output (v1.7.5), rendered as text from the source string — not a mock-up.</em></p>

## What is Ariadne (Rust)?

**Ariadne (Rust)** is a standalone, single-binary Rust rewrite of upstream C++20 `ITERFORM/Ariadne`. It intentionally **reuses the existing pods and daemons** (`desktopd` in Podman, `strata`/`limbo`/OpenAI `/v1` inference servers, MazeMaker, and MCP servers) so development stays focused on the host `ariadne` executable.

It combines:

- A shared native agent execution loop across the TUI, headless CLI, and HTTP server.
- An execution fabric for typed tool contracts, capability-grant validation, conflict-aware scheduling, durable journaling, optional verification, and OS sandbox integration.
- Live OpenAI-compatible `/v1` SSE streaming with `/props` probing, reasoning effort ladder, OpenRouter attribution headers, `model.extra` passthrough, and `Retry-After` total-budget handling.
- Runtime-discovered Model Context Protocol (MCP) tools and native coding, patch, shell, vision, web, skills, cron, MazeMaker, and `desktopd` tools.
- An append-oriented `TapeWindow` designed for inference-prefix reuse, explicit epochs, KV watermarks, and `/rebase`.
- External long-term memory through MazeMaker (auto-recall, redacted background turn soak, revisioned `/plan` ledger).
- Cron scheduling with the full execution pipeline: per-job provider routing (with model/base-URL overrides), confined pre-run scripts, skill injection into the composed prompt, cross-process tick locking, arbitration with interactive turns, and a per-job watchdog (`cron.timeout_seconds`, default 600s). A cron reply of exactly `[SILENT]` suppresses the session record while keeping the auditable output file; see the [cron parity rows](docs/PARITY_MATRIX.md#5-tools-persistence-cron-gateway--security).
- A concurrent `ratatui` TUI matching the upstream look and feel, with 7 skins and clickable copy icons.
- An embedded **Web Mission Control** UI launchable in one step via `ariadne web` or `/web`.

No Python or Node runtime is required to run `ariadne`.

## Architecture

```mermaid
flowchart TB
    OP["Operator"] --> UI["TUI / CLI / Web Mission Control"]
    UI --> AGENT["Rust Agent Runtime (ariadne)"]

    AGENT --> KNOW["Knowledge Router (BM25F + Priors)"]
    AGENT --> TAPE["TapeWindow Context Engine"]
    AGENT --> TOOLS["Tool Registry & Gate"]
    AGENT --> WIRE["OpenAI /v1 Transport (rustls)"]

    KNOW --> LOCAL["Local SKILL.md Catalogue"]
    KNOW --> MAZE["MazeMaker Memory Graph"]

    TAPE --> EPOCH["Context Epochs"]
    EPOCH --> PREFIX["Stable Prompt Prefix"]
    EPOCH --> REBASE["Watermark /plan Rebase"]

    TOOLS --> FS["Filesystem & apply_patch"]
    TOOLS --> SHELL["Terminal (interruptible)"]
    TOOLS --> DESK["desktopd v1 Pod"]
    TOOLS --> MCP["MCP Servers"]
    TOOLS --> DEL["Bounded delegate_task"]

    WIRE <--> LLM["Inference Endpoint (/v1 + /props)"]

    AGENT --> SOAK["Background Turn Soak"]
    SOAK --> MAZE

    style AGENT fill:#241b38,stroke:#bf9cff,color:#fff
    style TAPE fill:#172b3b,stroke:#6dd6ff,color:#fff
    style MAZE fill:#20352b,stroke:#8be0a2,color:#fff
```

| Component | Responsibility |
|---|---|
| **Agent Runtime** | Runs the single `Agent::run` loop, coordinates tools, enforces approvals, redacts secrets, handles instant `Esc` / `Ctrl+C` interrupts |
| **Context Engine** | Prefix-stable `TapeWindow`, `/props` KV sizing, window-refusal collapse, `/compact`, and epoch-bumping `/rebase` |
| **Knowledge & Memory** | BM25F skill routing with `ariadne-learn` priors, MazeMaker auto-recall (upstream row format), redacted auto-soak, and `/plan` ledger |
| **Transport & Gateway** | `reqwest` SSE streaming, `/props` capability gating, `model.extra` + effort ladder, `fs2`-locked device pairing, and nonce replay cache |

## Highlights

- **Upstream-faithful TUI (`ratatui`)**: `ARIADNE` / `C++` / `AGENTS` / `HISTORY` / `OPTIONS` tabs (`F1`–`F5`, `Ctrl+←/→`), gradient splash logo, 4-box telemetry sidebar (`gen`/`prefill` `t/s`, `ctx`, `reuse`, `tape · epoch N`, live MazeMaker `nodes · edges`), all **7 exact upstream skins** (`neural`, `sable`, `slate`, `amber`, `mint`, `graphite`, `paper`), dashed `◈ thought` boxes (`hide`/`tail`/`full`), boxed tool & `◈ mazemaker` recall cards, aligned Unicode Markdown tables, clickable `❐` copy icons on every card and code block, `turn N` dividers, bracketed paste, and instant `Esc` interrupt (≤50ms).
- **Rich slash commands**: `/web [port]`, `/plan [show|clear|<text>]`, `/rebase [note]`, `/context`, `/effort [level]`, `/tab <name>`, `/history`, `/provider`, `/compact`, `/confirm`, `/doctor`, `/status`, `/tools`, `/model [name]`, `/skills [q]`, `/cron [...]`, `/gateway [...]`, `/sessions`, `/resume <id>`, `/learn`, `/pin <note>`, `/maze <q>`, `/reasoning`, `/verbose`, `/skin [name]`, `/copy`, `/save <path>`, `/clear`, `/help` (`F12`).
- **One-step Web Mission Control**: launch via `ariadne web`, `/web` inside the TUI, or `ariadne --serve 127.0.0.1:8090 --open`. Includes streaming SSE chat, vision paste, Voice Mic, live Git diff viewer, model switcher, Doctor/Cron/Gateway/MazeMaker/Learn/Skills CRUD, collapsible **Live Desktop Preview** (`GET /api/desktop/snapshot`), and `X-Ariadne-Nonce` / `X-Ariadne-Timestamp` replay protection.
- **Native Windows & Linux polish**: embedded Windows app icon (`assets/ariadne.ico` via `winresource`), BOM-free Win32 `CF_UNICODETEXT` clipboard copy/paste, **OSC 52 SSH clipboard copy** (`\x1b]52;c/p;...`, tmux passthrough, async `wl-copy`/`xclip`/`xsel`/`pbcopy` fallback, `DD_CLIP`), transient idle copy/paste status feedback, UTF-8 `cmd.exe` (`chcp 65001` + `PYTHONUTF8`), CRLF-preserving edits/patches, key repeat, transient rename retries, and `GetLocalTime` local timestamps.
- **Security & reliability invariants**: tool-output secret redaction (PEM keys, `Bearer`, `sk-`, `ghp_`, `github_pat_`, `AKIA`, `xox*-`, `AIza`), canonicalized SSRF guard + `WebsitePolicy`, `ToolGate` (`--read-only` / `--confirm` / `tools.disabled`), constant-time Bearer token & device hash verification, and `NonceCache` replay defense.

## Quick Start

> **Built for [`ITERFORM/limbo`](https://github.com/ITERFORM/limbo) + MazeMaker.** Ariadne works out of the box with `limbo` (`http://127.0.0.1:8080/v1`) and MazeMaker (`http://127.0.0.1:8765`), and also supports llama.cpp, Ollama, LM Studio, vLLM, OpenRouter, OpenAI, and any OpenAI-compatible `/v1` API — see **[`docs/SETUP.md`](docs/SETUP.md)** for copy-paste configs.

### Prebuilt Releases

Download the latest binary from [GitHub Releases](https://github.com/mwbreur/ariadne-rust-rewrite/releases):

- **Windows:** `ariadne-vX.Y.Z-windows-x86_64.exe` (with embedded Ariadne icon & version info)
- **Linux:** `ariadne-vX.Y.Z-linux-x86_64` (`chmod +x ariadne-vX.Y.Z-linux-x86_64`)
- **Android:** `ariadne-vX.Y.Z-android-arm64.apk` (one-tap APK) & `ariadne-vX.Y.Z-android-arm64` (Termux)
- **macOS (best-effort):** `ariadne-vX.Y.Z-macos-aarch64`

#### Verify your download (checksums) & OS trust prompts

Every release publishes SHA-256 checksums next to the binaries:
`SHA256SUMS.txt` covers the Windows, Linux and Android assets, and
`SHA256SUMS-macos.txt` covers the macOS asset (it is built by a separate
workflow). Download the checksum file from the same release as your binary,
then verify before running anything:

```powershell
# Windows (PowerShell) — compare with the matching line in SHA256SUMS.txt
Get-FileHash .\ariadne-vX.Y.Z-windows-x86_64.exe -Algorithm SHA256
```

```bash
# Linux — verifies every downloaded asset listed in the file
sha256sum -c SHA256SUMS.txt --ignore-missing

# macOS
shasum -a 256 -c SHA256SUMS-macos.txt
```

**These binaries are unsigned** (no code-signing certificate / Apple
notarization yet), so your OS will warn you the first time — that warning is
expected for an unsigned hobbyist build, and the checksum above is how you
know the file is the one the release workflow produced:

- **Windows SmartScreen** ("Windows protected your PC"): click **More info**,
  check the app name is the `ariadne-...exe` you downloaded, then
  **Run anyway** — only if the checksum matched and you downloaded it from
  this repo's Releases page.
- **macOS Gatekeeper** ("cannot be opened because the developer cannot be
  verified"): right-click (Control-click) the binary → **Open** → **Open**;
  or allow it under System Settings → Privacy & Security → **Open Anyway**.
  Again: only after the checksum matched.
- **Android**: installing the APK outside an app store asks you to allow
  installs from your browser/file manager; the checksum check applies the
  same way.

If a checksum does **not** match, do not run the file — re-download both
files from the official release; if it still mismatches, please report it
(see [SECURITY.md](SECURITY.md)). Prefer not to trust a prebuilt binary at
all? Build from source below — that is the other trust anchor.

### Build from Source

Requires Rust `1.85+` (edition 2024). Run all commands from inside the repository root.
(Or install straight from git: `cargo install --git https://github.com/mwbreur/ariadne-rust-rewrite ariadne-tui`.)

```bash
git clone https://github.com/mwbreur/ariadne-rust-rewrite.git
cd ariadne-rust-rewrite
cargo test --workspace
cargo build --release --bin ariadne
```

**Windows (PowerShell):**

```powershell
# Interactive TUI (default when stdin is a TTY)
.\target\release\ariadne.exe

# Launch Web Mission Control and open your browser (auto-falls back if 8090 is busy)
.\target\release\ariadne.exe web
.\target\release\ariadne.exe web 8095
.\target\release\ariadne.exe --serve 127.0.0.1:8090 --open --desktop

# Headless & diagnostics
.\target\release\ariadne.exe ask "Summarize this repository"
.\target\release\ariadne.exe init
.\target\release\ariadne.exe status
.\target\release\ariadne.exe doctor
.\target\release\ariadne.exe tools
.\target\release\ariadne.exe desktop-health
```

**Linux / macOS:**

```bash
# Interactive TUI (default when stdin is a TTY)
./target/release/ariadne

# Launch Web Mission Control and open your browser (auto-falls back if 8090 is busy)
./target/release/ariadne web
./target/release/ariadne web 8095
./target/release/ariadne --serve 127.0.0.1:8090 --open --desktop

# Headless & diagnostics
./target/release/ariadne ask "Summarize this repository"
./target/release/ariadne init
./target/release/ariadne status
./target/release/ariadne doctor
./target/release/ariadne tools
./target/release/ariadne desktop-health
```

## Workspace Layout

| Crate | Purpose |
|---|---|
| `ariadne-core` | Wire message model (`Message`, `ToolCall`, `ImageRef`), invariant helpers, YAML config + `DD_*` env overrides, sessions, rotating `Logbook`, home paths |
| `ariadne-desktop` | `desktopd` v1 binary framing, JSON envelopes, error codes, action verification states, Unix & TCP clients |
| `ariadne-agent` | `TapeWindow` + refusal parser + `rebase`, SSE accumulator, `OpenAiClient` + `/props` + retry budget, secret redaction, shared `Agent` loop |
| `ariadne-exec` | Execution graph and tool contracts, capability-grant validation, conflict-aware scheduler, durable WAL/artifacts, commit-gate verifier, and Linux sandbox launcher primitives |
| `ariadne-lab` | Evolution laboratory for isolated candidate evaluation in Git worktrees, scoring, gated promotion, and rollback |
| `ariadne-limbo` | Native local inference stack manager for supervising model servers and routing configurations |
| `ariadne-cron` | Cross-platform `fs2`-locked cron job store and schedule parser, confined pre-run scripts, prompt composition, and `cron_*` tools |
| `ariadne-gateway` | Cross-platform `fs2`-locked device registry, CSPRNG pairing, constant-time verification, and bounded `NonceCache` |
| `ariadne-know` | Local `SKILL.md` catalogue with BM25F search (prior-boosted) and strict path-contained `view()` |
| `ariadne-learn` | Cross-platform multi-instance safe shared learning ledger (`fs2` file locks + rotating CRC32C journal + priors) |
| `ariadne-tools` | `ToolRegistry` (`execute`, `openai_tools`), `fs`/`apply_patch`/`shell`/`vision`/`web`/`maze`/`mcp` tools, and executable `desktop_*` handlers |
| `ariadne-tui` | Binary crate producing the **`ariadne`** executable (TUI, Web Mission Control server, headless CLI, Windows icon `build.rs`) |

## Platform Support & CI

- **Windows & Linux (primary):** tested and released via [`.github/workflows/ci.yml`](.github/workflows/ci.yml) and [`.github/workflows/release.yml`](.github/workflows/release.yml).
- **macOS (best-effort, non-blocking):** runs in a separate workflow ([`.github/workflows/macos.yml`](.github/workflows/macos.yml)) triggered on release tags (`v*`) and manual dispatch so it never blocks Windows or Linux CI/releases.

## Using Existing Pods

Read [docs/PODS.md](docs/PODS.md) for how `ariadne` connects to:

- **`ariadne-desktop` (`desktopd`)** over Unix socket (Linux) or TCP/SSH tunnel (Windows / remote)
- **Inference servers** (`strata` / `limbo` / any OpenAI-compatible `/v1` endpoint)
- **MazeMaker** (external long-term semantic memory graph)
- **MCP servers** (external Streamable HTTP tool servers)

## Support

**Using Ariadne? I'd genuinely love to hear about it.** Say hi, ask a question, share your setup, or suggest an idea in [Discussions](https://github.com/mwbreur/ariadne-rust-rewrite/discussions) — it's a hobby project, and hearing from people who actually use it is the best encouragement there is.

This is a hobby project and free to use. If you find it useful and would like to chip in toward the time and hosting behind it, you can do so via [PayPal](https://paypal.me/MichielBreur) — entirely optional, and appreciated.

## License

[AGPL-3.0-or-later](LICENSE) (matching upstream [`ITERFORM/Ariadne`](https://github.com/ITERFORM/Ariadne) and `ariadne-desktop`).

Contributions: see [`CONTRIBUTING.md`](CONTRIBUTING.md) and the
[Code of Conduct](CODE_OF_CONDUCT.md). Security reports:
see [`SECURITY.md`](SECURITY.md) — please report privately, not as a public
issue.
