<!-- TODO: Add a logo above the title. -->

<h1 align="center">Gage</h1>

<p align="center">
  <strong>Unlock the value of your session logs.</strong>
  <br />
  Gage runs locally to manage, query, and scan your coding agent sessions.
</p>

<h3 align="center">
  <a href="https://docs.gage.io">docs.gage.io</a>
</h3>

<p align="center">
  <a href="https://gage.io">Website</a> ·
  <a href="https://docs.gage.io/start">Quick start</a> ·
  <a href="https://github.com/gageml/gage/issues">Report an issue</a>
</p>

<p align="center">
  <a href="https://github.com/gageml/gage/actions/workflows/build.yml"><img alt="Build" src="https://github.com/gageml/gage/actions/workflows/build.yml/badge.svg" /></a>
  <a href="https://github.com/gageml/gage/releases"><img alt="Release" src="https://img.shields.io/github/v/release/gageml/gage" /></a>
  <a href="LICENSE.txt"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue" /></a>
</p>

Your coding agent writes a log of every session. Those logs hold the design
discussions, the decisions, and the reasoning behind your code. Gage lets you
and your agent list, search, and query those sessions with SQL. Gage keeps a
copy of each session after your coding agent deletes the original. Gage also
scans sessions for issues and helps you resolve what the scans find.

## What you can do with Gage

- **Ask your agent about your session history.** Your agent queries your
  sessions through the Gage plugin. It answers questions about earlier
  decisions, unfinished tasks, and past work, and it cites the sessions it
  read.
- **Answer "why is this code this way?"** Gage traces a line of code to the
  session that wrote it. You see the design discussion, the assumptions, the
  decision, and the alternatives that were considered.
- **Manage sessions from the terminal.** List, view, find, store, move, and
  delete sessions with `gage session`.
- **Query sessions with SQL.** Sessions, messages, tool calls, and the files
  they touched are tables. There is no database to set up.
- **Take up one task in a new session.** Sessions wander as new ideas come up.
  A new session reads the earlier one through Gage and continues the task you
  name.
- **Back up sessions.** Coding agents delete old sessions. Gage keeps a copy
  and backs it up to a Git remote that you choose.
- **Scan sessions for issues.** Scanners turn a one-time question into a
  repeatable check. You can write a scanner for any policy, review, or
  measurement.

## Works with

Gage works with Claude Code, Codex, and Pi.

Support is planned for OpenCode, Cursor, Copilot CLI, Factory Droid, and Gemini
CLI.

## Quick start

Requirements:

- Linux (x86_64) or macOS (Apple Silicon)
- Git
- Claude Code, Codex, or Pi with an active login

```shell
# Install Gage
curl -fsSL https://gage.io/install.sh | sh

# Set up Gage in each coding agent that is installed
gage init

# List your recent sessions
gage session list

# Find the sessions that discussed a topic
gage session find "store layout"

# Query your sessions with SQL
gage query --native claude "select project, count(*) from session group by project"
```

Then start your coding agent and ask about your history:

```text
What did we decide about the store layout, and what did we rule out?
```

See [Install](#install) for other installation methods.

## Ask your agent about session history

`gage init` installs a plugin in your coding agent. The plugin gives the agent a
`query` tool that runs SQL over your sessions. You ask a question in plain
words. Your agent writes the queries, reads the sessions, and answers.

```text
Why does the session parser skip compressed entries?
```

```text
Which tasks did I start last week and not finish?
```

```text
Which sessions changed src/index.rs this month, and what was each one for?
```

```text
How many output tokens did each project use in the last 30 days?
```

The answer cites each session it read, in the form `session 1a2b3c4d L120-180`.
You can open those lines yourself:

```shell
gage session view 1a2b3c4d:120-180
```

The plugin also installs skills that you can invoke by name. These are the
Claude Code forms.

| Skill                                  | What it does                                                                |
| -------------------------------------- | --------------------------------------------------------------------------- |
| `/gage:blame FILE[:LINES] [question]`  | Reads the sessions that wrote a file or a range of lines and explains them  |
| `/gage:sidecar [session] [purpose]`    | Reads an earlier session and continues one task from it in this session     |
| `/gage:resolve`                        | Works through open issues with you                                          |

Your agent uses the `blame` skill on its own when you ask why code is the way it
is. To take up earlier work, name the session and the task:

```text
Look at the session titled "How-to section stubbing". Part of it deals with
recording an animated GIF of a terminal session. We are taking up that work
here.
```

See [_Recall a decision_](https://docs.gage.io/how-to/recall) and
[_Take up work from another session_](https://docs.gage.io/how-to/take-up-work).

## Manage sessions

`gage session` manages the sessions your coding agent keeps on disk and the
copies in the Gage store.

| Command               | What it does                                             |
| --------------------- | -------------------------------------------------------- |
| `gage session list`   | Lists sessions, most recent first                        |
| `gage session view`   | Opens a session in the viewer                            |
| `gage session find`   | Finds sessions by message text                           |
| `gage session add`    | Adds sessions to the store                               |
| `gage session move`   | Moves a Claude Code session to another project           |
| `gage session delete` | Deletes sessions from the coding agent or from the store |

```shell
# List the sessions of one project that were active in the past week
gage session list --project ~/Code/myapp --since 7d

# Pick a session from a list and view it
gage session view

# View a session at a range of lines, with tool calls in the outline
gage session view 1a2b3c4d:120-180 -v tools

# Find what you typed about a topic, most recent first
gage session find "retry backoff" --user --by-date

# Find tool calls and results that mention an error
gage session find '"connection refused"' --tool

# Move a session to the project it belongs to
gage session move 1a2b3c4d ~/Code/myapp

# Delete the empty sessions that your coding agent left behind
gage session delete --empty
```

`gage session find` lists the matching messages. The first column is a session
and a line that `gage session view` accepts.

```text
╭───────────────┬───────────┬─────────┬──────────────────────────────────────────╮
│ Message       │ Type      │ Date    │ Snippet                                  │
├───────────────┼───────────┼─────────┼──────────────────────────────────────────┤
│ a36dd859:601  │ user      │ 3d ago  │ Use exponential retry backoff here, and… │
│ ee68de5b:1180 │ assistant │ 12d ago │ The retry backoff is capped at 30 secon… │
╰───────────────┴───────────┴─────────┴──────────────────────────────────────────╯
```

### Sessions from each coding agent

A command reads the sessions of your default coding agent unless you name
another source with `--native`. The sources are `claude`, `codex`, and `pi`.
`gage init` sets the default.

```shell
gage session list --native codex
gage session find "store layout" --native claude --native codex
```

### Stored sessions

Coding agents delete old sessions. `gage session add` writes a copy of each
session to the Gage store, and the copy stays after the original is gone.
`--stored` selects the stored copies.

```shell
# Store every session that was active in the past 30 days
gage session add --since 30d

# Store the sessions of one project
gage session add --project ~/Code/myapp --all

# List and search the stored sessions
gage session list --stored
gage session find "store layout" --stored
```

### Backup

`gage backup` adds your sessions to the store and sends the store to a Git
remote that you choose. `gage restore` takes back what the remote holds.

```shell
gage remote add --backup origin git@github.com:you/sessions-backup.git
gage backup
```

See [Sessions](https://docs.gage.io/sessions),
[`gage session`](https://docs.gage.io/commands/session), and
[`gage backup`](https://docs.gage.io/commands/backup).

## Query sessions with SQL

`gage query` reads your sessions as SQL tables. With no argument, it starts an
interactive SQL prompt. With arguments, it runs each statement and exits.

```shell
# Start an interactive SQL prompt
gage query

# Run one statement
gage query "select id, title, project from session order by modified desc limit 10"
```

| Table           | What a row is                                           |
| --------------- | ------------------------------------------------------- |
| `session`       | A session, with its project, model, tokens, and cost    |
| `message`       | A user or assistant message, with its text              |
| `tool_use`      | A tool call, with its input, output, and error status   |
| `tool_use_file` | A file that a tool call read, wrote, or cited           |
| `entry`         | A line of the session file, in its native form          |

Two table functions search and trace.

| Function                     | What it returns                                         |
| ---------------------------- | ------------------------------------------------------- |
| `message_text(query)`        | The messages whose text matches a search                |
| `blame(file [, lines])`      | The session tool call that wrote each line of a file    |

```sql
-- Sessions and output tokens for each project
select project, count(*) as sessions, sum(output_tokens) as output_tokens
from session
group by project
order by sessions desc;

-- The files your agent wrote most often
select path, count(*) as writes
from tool_use_file
where type = 'write'
group by path
order by writes desc
limit 10;

-- The most recent tool calls that failed
select session_id, line, name
from tool_use
where is_error
order by timestamp desc
limit 10;

-- Messages that mention a topic
select session_id, line, type from message_text('store layout');
```

`gage query` reads the Gage store. `--native` reads the sessions that your
coding agent has on disk, whether or not they are stored.

```shell
gage query --native claude "select id, title from session order by modified desc limit 10"
```

`--format` writes results as `table`, `csv`, `json`, `ndjson`, or `yaml`. In the
interactive prompt, `\d` lists the tables, `\d <table>` shows the columns of a
table, and `\df` lists the table functions.

The store also holds notes, issues, and scans, and each has its own tables. See
[`gage query`](https://docs.gage.io/commands/query).

## Trace a line of code to its session

`git blame` gives the commit that last changed a line. `gage blame` gives the
session and the tool call that wrote it.

```shell
gage blame src/index.rs -l 40-72
```

```text
113509cd:432-1113  2026-11-20 11:16  40  pub fn open(path: &Path) -> Result<Index> {
113509cd:432-1113  2026-11-20 11:16  41      let file = File::open(path)?;
```

The first column is the session and the lines that run from your prompt to the
tool call. Open the session at those lines to read what was asked and what your
agent reasoned.

```shell
gage session view 113509cd:432-1113
```

See [_See context for a code change_](https://docs.gage.io/how-to/blame).

## Scan sessions for issues

Scanners read your sessions and surface issues you would otherwise never see.
These include bugs left unfixed, agent behavior that worked against you, and
settings that cost you data. Gage uses your coding agent to scan sessions and
resolve issues. Token usage is handled through that agent according to your
plan.

```shell
# Scan your recent sessions with the scanners you select
gage scan

# List the open issues
gage issue list

# Resolve the issues that the scan found
gage resolve
```

<p align="center">
  <img width="80%" alt="Scan view" src="docs/scan.png" />
  <br />
  <em>Scan sessions with the scanners you select</em>
</p>

Every issue cites its evidence. You can walk from an issue to its notes and
then to the exact session content behind it, thinking blocks included.

<p align="center">
  <img width="80%" alt="An opened issue" src="docs/issue.png" />
  <br />
  <em>Find real issues backed by evidence</em>
</p>

`gage resolve` opens an interactive session in your coding agent that works
through open issues with you. You decide what gets fixed and what gets skipped.

<p align="center">
  <img width="80%" alt="Resolve session" src="docs/resolve-session.png" />
  <br />
  <em>Work interactively to apply fixes</em>
</p>

### Scanners

Gage does not include scanners. You install the ones you want from the
[gage-scanners](https://github.com/gageml/gage-scanners) repository, and
`gage init` offers to install them all.

```shell
# List the scanners you can install
gage scanner search

# Install a scanner
gage scanner install general

# Install newer versions of the scanners you have
gage scanner upgrade
```

Gage publishes these scanners.

<table>
  <tr>
    <th>Scanner</th>
    <th>What it finds</th>
  </tr>
  <tr>
    <td><a href="/scanners/general"><code>general</code></a></td>
    <td>
      Session-level problems worth your attention: unresolved errors, agent
      behavior that worked against you, work left in a broken state
    </td>
  </tr>
  <tr>
    <td><a href="/scanners/code-review"><code>code-review</code></a></td>
    <td>
      Code quality problems in work performed during sessions, checked against
      your project's own rules
    </td>
  </tr>
  <tr>
    <td>
      <a href="/scanners/claude-best-practices"><code>claude-best-practices</code></a>
    </td>
    <td>
      Claude Code configuration in your projects that departs from the
      practices in Claude Code's documentation
    </td>
  </tr>
  <tr>
    <td><a href="/scanners/findings"><code>findings</code></a></td>
    <td>
      Underlying problems that show up across findings from other scanners,
      reported as one issue per problem
    </td>
  </tr>
  <tr>
    <td>
      <a href="/scanners/hidden-thinking"><code>hidden-thinking</code></a>
    </td>
    <td>
      Sessions where model thinking text is hidden, which limits later
      analysis of agent behavior
    </td>
  </tr>
  <tr>
    <td>
      <a href="/scanners/session-retention"><code>session-retention</code></a>
    </td>
    <td>
      An unset session retention policy, which risks silent loss of session
      history
    </td>
  </tr>
</table>

## Keep sessions local

Gage runs locally and stores its data under `~/.gage/`. Nothing leaves your
machine unless you run a command that sends it, such as `gage push` or
`gage backup`. Gage uses a Git-style workflow for backup and for sharing with
people you trust. See [PRIVACY.md](PRIVACY.md).

## Install

Gage supports Linux (x86_64) and macOS (Apple Silicon). Windows support is
planned.

### Prebuilt binary

```shell
curl -fsSL https://gage.io/install.sh | sh
```

The script installs the `gage` binary to `~/.local/bin`, or to `$XDG_BIN_HOME`
if that variable is set. It does not require elevated privileges.

### `cargo binstall`

```shell
cargo binstall --git https://github.com/gageml/gage gage-cli
```

### From source

Building from source requires the [Rust toolchain](https://rustup.rs/).

```shell
git clone https://github.com/gageml/gage.git
cd gage
cargo install --path gage-cli
```

### Coding agent plugin

Gage requires a plugin in your coding agent. `gage init` installs it in Claude
Code, Codex, and Pi, in each one that is installed:

```shell
gage init
```

## Documentation

Full documentation is available at [docs.gage.io](https://docs.gage.io/docs/).

- [Quick start](https://docs.gage.io/start)
- [Sessions](https://docs.gage.io/sessions)
- [Session commands](https://docs.gage.io/commands/session)
- [Query](https://docs.gage.io/commands/query)
- [Blame](https://docs.gage.io/commands/blame)
- [Scans](https://docs.gage.io/scans)
- [Scanners](https://docs.gage.io/scanners)
- [Issues](https://docs.gage.io/issues)
- [Notes](https://docs.gage.io/notes)
- [Resolve](https://docs.gage.io/resolve)
- [Backup](https://docs.gage.io/commands/backup)
- [Uninstall](https://docs.gage.io/uninstall)

Problems that are known and not planned to be fixed are listed in
[KNOWN_ISSUES.md](KNOWN_ISSUES.md).

## FAQ

### Where is Gage data stored?

Gage writes all of its data to files under `~/.gage/`. These include:

- Configuration (`~/.gage/config.toml`)
- Installed scanners (`~/.gage/lib/scanners/`)
- Stored sessions, notes, and issues (`~/.gage/store.git/`)
- Scan records (`~/.gage/scans/`)
- Cache and temporary files (`~/.gage/cache/`, `~/.gage/tmp/`)
- Logs (`~/.gage/log/`)

### Does Gage "phone home" for any reason?

No. Gage runs locally and writes all state under `~/.gage/`. Gage sends data to
another location only when you run a command that does so, such as `gage push`
or `gage backup`.

Gage downloads scanners from GitHub with Git, and only when you run a command
that installs, upgrades, or lists available scanners.

Gage provides tools to your coding agent over a local MCP server. The agent is
free to use these tools within the constraints of user-defined permissions
(allow and deny). Gage tools do not open network connections or otherwise write
outside of `~/.gage/`. The agent, however, may. This is the normal risk profile
of running an agent. To minimize the risk of sensitive data exfiltration, follow
the safeguards recommended by the vendor of your agent.

See [PRIVACY.md](PRIVACY.md) for the full privacy statement.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[Apache 2](LICENSE.txt)
