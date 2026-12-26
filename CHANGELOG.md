# Changelog

All notable changes to `ariadne-rust-rewrite` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0-dev] - 2026-12-26

### Added
- Initial Cargo workspace producing the `ariadne` executable (`crates/ariadne-tui`).
- Project documentation: `PLAN.md`, `README.md`, `CHANGELOG.md`, and `docs/PODS.md` (guidelines for reusing existing `desktopd`, inference, MazeMaker, and MCP pods).
- `ariadne-core`:
  - `Message`, `ToolCall`, and `ImageRef` OpenAI-compatible wire types.
  - `collapse_system_messages()` enforcing the single-head-system-message invariant.
  - `extract_tool_images()` for lifting `[[IMAGE <sha256> <mime> <base64>]]` markers out of tool text.
  - `drop_image_parts()` for non-vision endpoints with omission markers.
  - `AriadneHome` directory layout helper (`--home` / `DD_HOME`).
- `ariadne-desktop`:
  - `desktopd` protocol v1 constants (`PROTOCOL_VERSION = 1`, 1 MiB metadata cap, 8 MiB binary cap).
  - Bounded little-endian frame encoder and incremental `FrameReader` (validates lengths before allocation).
  - Complete `ErrorCode` enum (all 15 snake_case wire codes) and `ActionState` verification enum (`REJECTED | DISPATCHED | EXECUTED | VERIFIED | FAILED | UNKNOWN`).
  - `RequestEnvelope` / `ResponseEnvelope` / `DesktopError` serialization and `DesktopClient` trait seam.
  - Default socket path helper (`~/.local/share/ariadne-desktop/run/desktop.sock` on Linux).
- `ariadne-agent`:
  - `TapeWindow` and `parse_window_refusal()` ported from upstream `ITERFORM/Ariadne` (`tape_window.hpp`/`tape_window.cpp`), with collapse-note merging and `estimate()`.
- `ariadne-tools`:
  - `ToolEntry`, `ToolRegistry`, and shared `desktop_*` tool metadata definitions matching `desktopd` v1.
- `ariadne-tui`:
  - Initial `ariadne` CLI binary (`--version`, `--help`, `status`, `tools`).
- `examples/config.yaml`: starter configuration template.
- Unit tests across `ariadne-core`, `ariadne-desktop`, `ariadne-agent`, and `ariadne-tools`.
