<p align="center">
  <img src="assets/ariadne.png" alt="Ariadne logo" width="128" />
</p>

# ariadne-rust-rewrite

Host-side Rust rewrite of [ITERFORM/Ariadne](https://github.com/ITERFORM/Ariadne) targeting **Windows** and **Linux** (TUI, headless agent, and server). **macOS is out of scope for now.**

This rewrite intentionally **reuses the existing pods and daemons** (`desktopd` in Podman, `strata`/`limbo`/OpenAI `/v1` inference servers, MazeMaker, and MCP servers) so development stays focused solely on the host `ariadne` executable.

## Status

**v1.1.1** release: interactive `ratatui` TUI cloned to match upstream C++20 `ITERFORM/Ariadne` (exact `neural` palette, top tab bar `ARIADNE` / `C++` / `AGENTS` / `OPTIONS`, gradient logo splash, rounded `⟁ ARIADNE ⟁` cards, 4-box right sidebar with live `gen`/`prefill` `t/s` and `tape · epoch N` stats, `F5` help modal, 4 skins via `Ctrl+L`, multi-line input, `/compact`, `/cron`, `/gateway`, `/model`, `/copy`, `/save`), embedded **Web Mission Control UI** (`--serve <ADDR>` with streaming SSE chat, multi-turn history, vision paste, Voice Mic, live Git diff viewer, model switcher, Doctor/Cron/Gateway/MazeMaker/Learn/Skills CRUD, paired device auth, and rotating `Logbook`), headless runner (`ask` / `-p` / piped stdin), full CLI (`init`, `status`, `doctor`, `logs`, `tools`, `learn`, `skills`, `cron`, `gateway`, `sessions`, `desktop-health`), OpenAI-compatible `/v1` SSE streaming client (`reqwest` + `rustls`), `Agent::run` loop with prefix-stable `TapeWindow` epochs & watermarks, `ToolGate` (`--read-only` / `tools.disabled`), coding/vision/web tools (`WebsitePolicy` + SSRF guard), live MazeMaker MCP integration, and `desktopd` v1 protocol client + tool handlers.

See [PLAN.md](PLAN.md) for the roadmap and [CHANGELOG.md](CHANGELOG.md) for history.

## Workspace Layout

| Crate | Purpose |
|---|---|
| `ariadne-core` | Wire message model (`Message`, `ToolCall`, `ImageRef`), invariant helpers, YAML config + env overrides, session storage, home paths |
| `ariadne-desktop` | `desktopd` v1 binary framing, JSON envelopes, error codes, action verification states, Unix & TCP clients |
| `ariadne-agent` | `TapeWindow` + refusal parser, SSE accumulator, `OpenAiClient`, and shared `Agent` loop |
| `ariadne-cron` | Cross-platform `fs2`-locked cron job store, schedule parser, and `cron_*` tools |
| `ariadne-gateway` | Cross-platform `fs2`-locked device registry, CSPRNG pairing, constant-time verification |
| `ariadne-know` | Local `SKILL.md` catalogue with BM25F search (prior-boosted) and strict path-contained `view()` |
| `ariadne-learn` | Cross-platform multi-instance safe shared learning ledger (`fs2` file locks + rotating CRC32C journal + priors) |
| `ariadne-tools` | `ToolRegistry` (`execute`, `openai_tools`), `fs`/`apply_patch`/`shell`/`vision`/`web`/`maze` tools, and executable `desktop_*` handlers |
| `ariadne-tui` | Binary crate producing the **`ariadne`** executable (interactive TUI + headless CLI) |

## Build & Test

Requires Rust `1.85+` (edition 2024).

```bash
cargo build
cargo test
cargo run --bin ariadne -- --version
cargo run --bin ariadne -- --help
cargo run --bin ariadne -- init
cargo run --bin ariadne -- status
cargo run --bin ariadne -- doctor
cargo run --bin ariadne -- logs 40
cargo run --bin ariadne -- tools
cargo run --bin ariadne -- --confirm    # TUI with [y/N] mutating-tool approval
cargo run --bin ariadne -- --serve 127.0.0.1:8090  # API + Web Mission Control UI at /
cargo run --bin ariadne -- ask "Summarize this repository"
cargo run --bin ariadne           # starts the interactive TUI
```

Release binary:

```bash
cargo build --release --bin ariadne
# Linux:   target/release/ariadne
# Windows: target/release/ariadne.exe
```

## Using Existing Pods

Read [docs/PODS.md](docs/PODS.md) for how `ariadne` connects to:
- **`ariadne-desktop` (`desktopd`)** over Unix socket (Linux) or planned TCP/SSH tunnel (Windows / remote)
- **Inference servers** (`strata` / `limbo` / any OpenAI-compatible `/v1` endpoint)
- **MazeMaker** (external long-term memory)
- **MCP servers** (external tool servers)

## License

AGPL-3.0-or-later (matching upstream `ITERFORM/Ariadne` and `ariadne-desktop`).
