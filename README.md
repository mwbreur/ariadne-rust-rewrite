# ariadne-rust-rewrite

Host-side Rust rewrite of [ITERFORM/Ariadne](https://github.com/ITERFORM/Ariadne) targeting **Windows** and **Linux** (TUI, headless agent, and server). **macOS is out of scope for now.**

This rewrite intentionally **reuses the existing pods and daemons** (`desktopd` in Podman, `strata`/`limbo`/OpenAI `/v1` inference servers, MazeMaker, and MCP servers) so development stays focused solely on the host `ariadne` executable.

## Status

Early foundation (`0.1.0-dev`): Cargo workspace, core wire types, `desktopd` protocol v1 framing/types, `TapeWindow` + window-refusal parser, `ToolRegistry` seam, and runnable `ariadne` CLI stub.

See [PLAN.md](PLAN.md) for the roadmap and [CHANGELOG.md](CHANGELOG.md) for history.

## Workspace Layout

| Crate | Purpose |
|---|---|
| `ariadne-core` | Wire message model (`Message`, `ToolCall`, `ImageRef`), invariant helpers, config/home paths |
| `ariadne-desktop` | `desktopd` v1 binary framing, JSON envelopes, error codes, action verification states, client seam |
| `ariadne-agent` | `TapeWindow` + refusal parser, retry/loop seams |
| `ariadne-tools` | `ToolRegistry`, `ToolEntry`, and `desktop_*` tool schema factory |
| `ariadne-tui` | Binary crate producing the **`ariadne`** executable |

## Build & Test

Requires Rust `1.85+` (edition 2024).

```bash
cargo build
cargo test
cargo run --bin ariadne -- --version
cargo run --bin ariadne -- --help
cargo run --bin ariadne -- status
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
