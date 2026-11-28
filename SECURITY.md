# Security policy

## Scope

rigsem is a local command-line tool. It has no server component, no network code, no telemetry
and no API keys. It reads and writes only:

- its config file and its SQLite database (see [docs/CONFIG.md](docs/CONFIG.md) for locations),
- process and memory counters of the machine, through Windows APIs.

Things that matter for security:

- **Commands run with your rights.** `rigsem run` starts the program you give it, with the same
  user, environment and working directory. It adds no privileges. It lowers priority only.
- **The database is shared by all rigsem processes of one user.** It stores kinds, command lines
  and resource numbers, not output. A local process running as the same user can edit it, which
  can only change queue order and plans, never run anything.
- **The Claude Code hook rewrites commands.** It wraps the command in `rigsem run` using
  quoting for Bash and an encoded command for PowerShell. It never adds commands of its own and
  fails open on any error.
- **Command lines are stored.** Do not put secrets in command-line arguments of jobs you run
  through rigsem; they land in the local database (as for shell history).

## Supported versions

Security fixes go into the latest release.

## Reporting a vulnerability

Please report vulnerabilities privately by email to
[aayberkuzun@gmail.com](mailto:aayberkuzun@gmail.com), not in a public issue. Include the
version, your Windows version, steps to reproduce and the impact you see. The maintainer aims to
reply within a week. Once a fix is released, you are welcome to be credited in the changelog.
