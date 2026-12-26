# Reusing Existing Pods & External Services

`ariadne-rust-rewrite` is strictly the **host-side `ariadne` binary**. Do not copy, fork, or rewrite any of the pods/daemons below into this repository.

## 1. `ariadne-desktop` (`desktopd` pod)

- **Source of truth:** `itsXactlY/ariadne-desktop` (`private/desktop`, `docs/desktop/PROTOCOL.md`).
- **What runs in the pod:** C++20 `desktopd` (PID 1), Xvfb `:0`, i3, D-Bus, x11vnc, and configured GUI apps inside rootless Podman.
- **How `ariadne` connects:**
  - **Linux:** Unix domain socket at `~/.local/share/ariadne-desktop/run/desktop.sock` (container path `/run/ariadne/desktop.sock`, `chmod 0600`).
  - **Windows / remote host:** `desktopd` binds `AF_UNIX` only. To drive it from Windows, forward the socket over SSH or a lightweight local TCP→Unix proxy on the Linux host (e.g. `socat` or `ssh -L`). Keep transport behind the `DesktopClient` trait in `ariadne-desktop`.
- **Wire rules:**
  - 8-byte LE header (`meta_len: u32`, `bin_len: u32`) + JSON metadata + optional PNG binary payload.
  - Validate lengths **before allocation** (`meta_len <= 1 MiB`, `bin_len <= 8 MiB`).
  - One request per connection (daemon closes after each response).
  - Always pass fresh `capture_id` + `revision` on `desktop_click` and `desktop_scroll` or expect `stale_session`.
  - Treat `DISPATCHED` as *not* verified; only `VERIFIED` confirms postconditions.
- **Security rules (inherited from `PLAN.md` §1.3):**
  - Never mount the host X11/Wayland/D-Bus/Podman socket, SSH keys, or model credentials into the desktop pod.

## 2. Inference Server (`strata` / `limbo` / OpenAI `/v1`)

- `ariadne` talks to any OpenAI-compatible `/v1/chat/completions` SSE endpoint. The default (`http://127.0.0.1:8080/v1`, model `qwen4-35b-a3b-gsq-rco-iq2_s`) targets `strata`/`limbo` on `192.168.1.15` over the local SSH tunnel (other examples: `ariadne-serve` on `127.0.0.1:8088`, llama.cpp, OpenRouter).
- Respect prefix stability within a context epoch so server-side KV caches stay hot.
- End streaming turns on the SSE `[DONE]` terminator, not EOF.
- Only retry when **no output tokens have been emitted yet** (408/429/5xx or connection refused), honoring `Retry-After` up to the configured budget.
- Strip image parts when the server reports no vision support (keep digest omission marker in text).

## 3. MazeMaker (Long-Term Memory)

- Keep MazeMaker external; the default endpoint (`http://127.0.0.1:8765`) targets MazeMaker on `192.168.1.15` over the local SSH tunnel. `ariadne` queries/records via its configured endpoint and degrades cleanly when unreachable.
- Do not block TUI startup on MazeMaker availability.

## 4. MCP Servers

- External MCP servers stay external and are configured in `config.yaml`.
- Sanitize all HTTP header values against CTL characters (`<= 0x1F` or `0x7F`) and check HTTP status errors explicitly.

## 5. Development Workflow

When working on `ariadne-rust-rewrite`:

1. Assume the pods/servers above are already running (or use protocol fakes/unit tests in `cargo test`).
2. Never put containerfiles, X11 code, or Podman lifecycle scripts inside `ariadne-core` / `ariadne-agent` / `ariadne-tools`.
3. Keep platform-specific code isolated behind `#[cfg(unix)]` / `#[cfg(windows)]` so `cargo test` stays green on both OSes.
