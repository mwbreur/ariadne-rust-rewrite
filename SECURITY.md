# Security Policy

Ariadne executes shell, filesystem, desktop and MCP tools on your machine, so
security reports are taken seriously.

## Supported versions

Only the latest release line receives security fixes (currently the 1.8.x
line, latest release 1.8.1; older lines are unsupported). Please reproduce on
the latest release (or `main`) before reporting.

## Reporting a vulnerability

Please report privately via **GitHub Security Advisories**:
[Report a vulnerability](https://github.com/mwbreur/ariadne-rust-rewrite/security/advisories/new)

Do not open a public issue for a vulnerability, and do not include real API
keys, tokens, passwords, or private host details in a report — redact them;
the shape of the problem is what matters.

A useful report includes:

- Ariadne version (`ariadne --version` / release tag) and platform
  (Windows/Linux/Android/macOS).
- The affected surface (TUI, Web Mission Control, gateway pairing, cron,
  tool gate/sandbox, MCP, desktopd, …) and the relevant config
  (redacted `config.yaml` excerpt).
- Steps to reproduce, expected vs. actual behaviour, and impact.

You can expect an acknowledgement when the report is read and a fix or a
documented mitigation in a subsequent release. There is no bug-bounty
programme; this is a hobbyist open-source project.
