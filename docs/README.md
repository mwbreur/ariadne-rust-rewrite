# Ariadne documentation

Start with the [project README](../README.md) for what Ariadne is and how to
install it. The documents here go deeper:

| Document | What it covers |
|---|---|
| [SETUP.md](SETUP.md) | Connecting Ariadne to limbo/MazeMaker or another OpenAI-compatible endpoint (llama.cpp, Ollama, LM Studio, vLLM, OpenRouter, OpenAI, …), config templates, environment variables, troubleshooting, and verifying release downloads. |
| [PODS.md](PODS.md) | The external pods and services Ariadne reuses instead of vendoring: `desktopd`, inference servers, MazeMaker, and MCP servers. |
| [PARITY_MATRIX.md](PARITY_MATRIX.md) | Subsystem-by-subsystem parity status against upstream C++ `ITERFORM/Ariadne` (RC-0.3.0) — what is equivalent, partial, or still missing. |
| [RC_0.3.0_GAP_AUDIT.md](RC_0.3.0_GAP_AUDIT.md) | The focused parity gap ledger from the 2027-01-01 audit, with the exact upstream/Rust snapshots reviewed. |
| [UPSTREAM_SYNC.md](UPSTREAM_SYNC.md) | How the rewrite tracks the moving upstream RC-0.3.0 branch: checkpoints and drift notes. |
| [ARCHITECTURE.md](ARCHITECTURE.md) | Architecture baseline and decision record: component ownership, trust boundaries, and compatibility policy. |
| [ECOSYSTEM_ROADMAP.md](ECOSYSTEM_ROADMAP.md) | Production-readiness roadmap for the wider ecosystem (Ariadne, Limbo, Realtime Atlas, MazeMaker), tracked in issue #68. |
| [STACK_MANIFEST.md](STACK_MANIFEST.md) | The versioned, secret-free local stack manifest (`ariadne stack-manifest`) that optional observers such as Realtime Atlas can consume. |

Contributing: see [`../CONTRIBUTING.md`](../CONTRIBUTING.md). Questions and
ideas: [Discussions](https://github.com/mwbreur/ariadne-rust-rewrite/discussions).
Security reports: [`../SECURITY.md`](../SECURITY.md) — please report
privately, not as a public issue.
