# ForgeMCP contributor instructions

These rules apply to the repository.

## Scope

- Start with `git status` and read [CONTRIBUTING.md](CONTRIBUTING.md). Preserve unrelated changes and stage only reviewed paths. Do not use a destructive reset, whole-file checkout or bulk staging to clean a worktree.
- Prefer focused changes. Keep the README, [tool descriptions](docs/tools.md) and [architecture](docs/forgemcp-4.0-architecture.md) consistent with observable behavior.
- This project uses local acceptance. Do not introduce, modify or run CI workflows unless explicitly requested.

## Boundaries

- Core is a local MCP server. The optional Tunnel adapter may call only the stable Core command. Keep transport configuration, credentials and lifecycle outside Core.
- Keep Shell and controlled Git inside MXC. Preserve project permissions, project-root Git metadata, private scratch, network restrictions and the ability to register this repository as a project. Never fall back to running a project command on the host.
- Never elevate on the user's behalf. Use temporary runtime copies and synthetic test inputs under a normal account. Keep tests away from installed applications, real settings, live tunnels and user projects.
- Do not publish, push, install to production, change machine permissions or disclose personal data as part of routine development. Use the exact scope of an explicit release request.

## Validation

- Follow the local commands in [CONTRIBUTING.md](CONTRIBUTING.md). Run the full Rust checks for workspace changes. Parse changed PowerShell files. Rebuild release binaries before native acceptance and run the relevant desktop, architecture and adapter checks.
- A mock, an ignored test and an ordinary host command do not demonstrate working Windows isolation. State what was exercised, what was skipped and why.
- Keep credentials, private machine paths, test outputs and build products out of commits. Review the staged diff and file list before any commit.
