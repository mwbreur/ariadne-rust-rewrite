# Contributing

Thanks for looking at Ariadne (Rust). It is a hobbyist project, but it aims
for professional quality: small, verified changes beat large speculative ones.

## Before you start

- Read [`AGENTS.md`](AGENTS.md) — architecture boundaries (pods/daemons are
  integrated, never vendored), platform invariants, and release rules.
- Check [`docs/PARITY_MATRIX.md`](docs/PARITY_MATRIX.md) and the open issues:
  much of the roadmap is upstream-parity work tracked there. Comment on an
  issue before starting anything large so effort is not duplicated.

## Development

Requires Rust 1.85+ (edition 2024). From the repository root:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin ariadne
```

All three must pass; CI runs the same checks on Ubuntu and Windows (plus an
aarch64 cross-check and the Android APK build). Windows and Linux are the
primary platforms — a change that only works on one needs a stated reason.

## Pull requests

- Work on a short-lived branch; open the PR against `main`.
- Keep the change focused; describe what changed, why, and how it was
  verified (tests added/run). State honestly what was *not* verified
  (e.g. "not tested on Windows").
- Never commit API keys, tokens, or private host details. Redact them from
  logs and screenshots too.
- Behaviour changes should update the README/docs in the same PR.
- User-visible changes get a short entry under `## [Unreleased]` in
  [`CHANGELOG.md`](CHANGELOG.md) in the same PR; the maintainer renames that
  section to the version number when cutting a release.

## Questions, and how fast things move

Setup questions, ideas and "is this just me?" belong in
[Discussions](https://github.com/mwbreur/ariadne-rust-rewrite/discussions);
reproducible bugs and concrete proposals belong in issues. This is a hobby
project maintained in spare time, so review can take a while — a friendly
ping on a quiet PR after a week or two is fine, and small focused PRs are
much easier to review than large ones. Everyone taking part is expected to
follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Security issues

Do not open a public issue — see [`SECURITY.md`](SECURITY.md).

## License

Contributions are accepted under the project's
[AGPL-3.0-or-later](LICENSE) license.
