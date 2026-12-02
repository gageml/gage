# Changelog

All notable changes to this project are documented in this file according to the
conventions in _[Keep a Changelog]_. Release versions use [semantic versioning].

[Keep a Changelog]: https://keepachangelog.com/en/1.1.0/
[semantic versioning]: https://semver.org/spec/v2.0.0.html

## [Unreleased]

### Breaking changes

- `gage backup` reads the `backup.native` list only from the config file that
  names the store in use, or from a project config nearer the current
  directory. A store that a project config names with `store.path` no longer
  takes the list of the user config, so a backup run in that project does not
  add the sessions of the user's sources to the project's store. A store that
  `GAGE_STORE` names has no list. A project that relied on the user's list sets
  `backup.native` in its own config file. `gage config list` and
  `gage config get backup.native` print the list that applies to the store in
  use

### Enhancements

- `gage session view` takes `-p, --project` to limit the list it picks a session
  from to one project. The value is a directory or a project name as a listing
  shows it
- `gage session view` takes `-d, --dataset` to limit the list it picks a session
  from to the sessions of one dataset, in dataset member order. The option
  implies `--stored`
- `gage scan list` and the scan picker of `gage scan view` show each scan's
  tags in a `Tags` column, which replaces the unused `Label` column
- `stats::frequencies` counts how many times each distinct item of an iterable
  occurs and returns an object from the item to its count. The items are
  strings, integers, or booleans. The scanner API level is 4, and Gage still
  runs a scanner written for level 2 or 3

### Fixes

- `gage scan delete` deletes the sessions of the agents that the scan run ran.
  It left them in the store, where nothing linked them. An agent session that a
  dataset or a share holds is kept, and the command reports the number deleted
  and the number kept
- `--project` accepts the name a listing shows for a project that was recorded
  under another home directory, as in a store with sessions merged from another
  user. It failed with "no sessions for project". A name that a listing shows
  for several projects selects the sessions of all of them

## [0.8.0]

### Breaking changes

- A command that creates an object fails until the config file names a site: the
  `site.name` setting. `gage init` writes it as `user@hostname` when the file
  does not set it, so run `gage init` after upgrading. A command that creates
  nothing runs without it
- `write_note` no longer converts a `DateTime` in a note's value or metadata to
  a string. A note's value and metadata now hold only `json::Null`, booleans,
  numbers, strings, lists, and objects, and a write that holds anything else
  fails with an error that names the value. This includes `DateTime`,
  `Duration`, `Some`, `None`, tuples, and `()`. Convert the value before the
  write: store a date with `to_rfc3339()`, store what is inside a `Some`, and
  store `json::Null` in place of `None`
- `gage publish` runs without a coding agent and without a model. It stages each
  selected session, applies the filters, and writes the published copy after one
  confirmation. The interactive publish session is removed, and so are
  `--batch`, `--description`, `--model`, `--segment`, and the harness arguments
  after `--`. Every session is published under an ID derived from the session
  and its filters, as `--batch` did. The derived ID no longer covers segments,
  so a session that an earlier `--batch` run published is written under a new ID
- `gage publish` selects every session that its options match. `--limit`,
  `--sample`, and `--all` are removed, and `--project`, `--touches`, and
  `--since` no longer apply a window of 30 days
- `gage publish` applies every filter unless `--filter` names the filters to
  apply. It used to fail without `--filter`
- The publish filters that gave instructions to a model are removed: `secret`
  and `language`, and the instructions of `pii` and `system`. `pii` and `system`
  keep the removals that run without a model, at version 2.0.0 and without the
  `prompt` param. A filter can no longer call `agent_redact`. A share that
  requires `secret` or `language` accepts no new session until its filters are
  edited with `gage share edit --filters`
- Publish filter groups are removed. `gage publish` and `gage share add` no
  longer take `--group`, and `--list-filters` no longer shows a groups column.
  Name each filter with `--filter`, or with `--filters` for a share. A filter
  file that still declares `groups` loads, and the field is ignored
- `gage publish init` and `gage publish candidate` are removed.
  `gage publish --stage` stages sessions in place of `init`. `gage publish edit`
  no longer takes `--title`, `--redact`, `--author`, or `--yes`
- The plugin no longer has the `publish` skill or the `gage:redact` agent
- The scanner API level is 3. Gage still runs a scanner written for level 2
- A remote has a role, which is `backup` or `mirror`, or it has no role.
  `gage remote add` and `gage remote edit` take `--backup` and `--mirror`, and
  `gage remote edit` takes `--no-backup` and `--no-mirror`.
  `gage remote edit --no-backup` is refused for a remote that is not a backup
  remote. A remote that was added with `--backup` by an earlier version has no
  role until it is given one: run `gage remote edit <NAME> --backup`, or
  `gage backup` refuses it. `gage remote list` shows a `Role` column in place of
  `Backup`
- A backup remote is used by `gage backup` and `gage restore` alone.
  `gage push`, `gage fetch`, `gage merge`, and `gage pull` refuse one with an
  error that names the command to use: `gage backup` to send the store and
  `gage restore` to take back what the remote holds. A Git URL or path given to
  a command has no role and is used as before
- A remote with a role records no objects to push or fetch. `--push` and
  `--fetch` are refused for it, and `gage remote edit --backup` and `--mirror`
  are refused for a remote that records them until they are cleared with
  `--no-push` and `--no-fetch`
- `gage merge` and `gage pull` no longer take `--type`. Name the objects to
  merge, or pass `--all`

### Enhancements

- A remote can be a mirror: this store's read-only copy of another site's store,
  set with `gage remote add --mirror`. `gage fetch` fetches the whole of a
  mirror on every run, and `gage merge` merges named objects from it.
  `gage push` and `gage pull` refuse a mirror, and nothing is sent to it. The
  `--stored-remote` options read what was fetched
- `gage restore` takes back everything a backup remote holds: it fetches the
  whole remote and merges it into the store, with `--ours` or `--theirs` to
  resolve conflicts. The remote is optional when the store has one backup remote

- `gage publish` without a session or a selection option asks for a project,
  with the project of the current directory selected, and publishes every
  session of it. The prompt also offers every project. With `--yes` it takes the
  project of the current directory
- `gage publish --stage` stages each session as a pending publish and writes
  nothing to the store. `gage publish view` shows a pending publish,
  `gage publish apply` writes it, and a later `gage publish` without `--stage`
  stages each session again and writes it
- `gage publish --no-filter` publishes sessions with no filter applied
- `gage publish` reports the number of changes each filter made
- The `drivers.<driver>.enabled` setting disables a driver when it is `false`. A
  disabled driver reads no session source and runs no agent, `gage init` does
  not set Gage up in its agent, and `gage status` and `gage native list` leave
  it out. Sessions of the driver that are already in the store are read as
  before
- A project config, `.gage/config.toml` under a project directory, takes every
  setting that the user config takes. It used to take the `native` and `store`
  tables alone, and a command failed on any other. Each project config between
  the home directory and the current directory is applied over the user config,
  the nearest last. A single value and a list replace the earlier one, and named
  entries such as `native.<name>` and `drivers.<driver>.models.<size>` join the
  earlier ones. `gage config list` and `gage config get` show the result
- The user config takes `store.path`, as a path under the Gage home.
  `gage status` marks a store that the setting selected with `(store.path)`,
  which replaces `(project config)`
- `gage backup` with no argument backs up to every backup remote. It used to
  fail when more than one existed. It also takes several remotes or URLs. When a
  remote fails, the rest are still backed up and the command exits with an error
  that names each remote it did not complete
- `gage backup --batch N` sends a backup in transfers of up to `N` objects and
  tags. When a remote rejects a transfer, the backup halves `N` and continues.
  The option is experimental. It is for a remote that rejects a backup of the
  whole store in one transfer
- `gage backup --one-batch N` sends up to `N` objects and tags to each remote
  and stops, and reports how many are not yet sent. The option is experimental.
  It is for a remote that rejects a backup of the whole store in one transfer
- Every object records the site that created it. A site is one Gage setup: one
  account's Gage on one machine. The name is the `site.name` setting, and it is
  written to a `site` file of the object when the object is created. An edit, a
  merge, and a delete keep it, so it says where an object was created wherever
  the object is held. An object from an earlier release has no site. The
  `session`, `note`, `issue`, `scan`, `dataset`, `attachment`, and `share`
  tables have a `site` column, which is null where the object records no site

## [0.7.0]

### Breaking changes

- `write_issue(..).key(key)` is removed. A scanner now names what the write does
  with an existing issue: `.replace()` and `.once()` use the issue's name as the
  key, and `.replace_keyed(key)` and `.once_keyed(key)` take the key. A write
  with none of these always adds an issue. `.once()` no longer needs a key
- The scanner API level is 2, and Gage no longer runs a scanner written for
  level 1. Run `gage scanner upgrade` for installed scanners, and set `api: 2`
  in your own
- A note that was edited or replaced is unseen again by a task that had
  watermarked it. A watermark on a note counted for every later version of the
  note
- Gage no longer includes scanners. Scanners are installed from the
  [gage-scanners](https://github.com/gageml/gage-scanners) repository with
  `gage scanner install`, and `gage init` offers to install them. An installed
  scanner is the directory `~/.gage/lib/scanners/NAMESPACE/NAME`. Delete
  `~/.gage/lib/scanners/` from an earlier release, since the scanners it holds
  are no longer read
- `gage scan` runs no scanner unless one is selected. With no `--scanner` or
  `--group`, it asks which scanners to run with none selected, and with `--yes`
  it stops with an error. The `default` group has no special meaning
- `gage scan --list-scanners` is removed. Use `gage scanner list`
- A scanner's name includes its namespace, as in `gage/general`. A scanner that
  was not installed is in the `local` namespace, as in `local/mine`. Scans,
  notes, and the `scanner` column of `scan_task` and `scan_task_agent` record
  the full name. `--scanner` and the config still accept the name alone
- Two installed scanners can have the same name in different namespaces. The
  name alone then selects neither, and Gage lists both full names
- The scan object type is version 2, which stores each scanner under a namespace
  directory. An earlier release of Gage cannot read a scan that this release
  writes. This release reads scans of both versions
- The `note_doc` table has the columns `scan_id`, `note_name`, `doc`, `scanner`,
  and `task`, and `written_by` is removed. Its rows come from the scans in the
  store and no longer from the scanners on the machine. A note name that no scan
  has declared has no row
- `gage note show --doc` shows the doc that the note's own scan declared
- The `library` field of `SCANNER` and the `required_by` field of a task are no
  longer read. A scanner that set `library: true` now appears in listings. Set
  `hidden: true` to keep it out of them

### Enhancements

- `write_note` has `.replace()`, `.once()`, `.replace_keyed(key)`, and
  `.once_keyed(key)`. A replacing write becomes the next version of the note an
  earlier scan wrote, and a once write leaves that note in place. The default
  key is the note's name, target, and author
- The `note` table has a `key` column, and a `Note` in a scanner has a `key`
  field
- `gage scanner` manages scanners: `list`, `search`, `show`, `install`,
  `uninstall`, and `upgrade`. `gage scanner search` shows the scanners that can
  be installed, and `gage scanner list --outdated` shows the installed scanners
  that have a newer version
- The `scanners.source` setting names the Git repository that scanners are
  installed from
- A scanner declares `api`, the scanner API level it was written for. Gage
  refuses to install or run a scanner whose level it does not support, and says
  whether to upgrade Gage or the scanner
- A scanner declares `requires`, the scanners installed with it
- `gage init` installs the scanners that Gage publishes when none is installed.
  `--no-scanners` leaves them out
- A scan records the version of each scanner it ran. The `scan_task` table holds
  it as `scanner_version`, which is null for a scan made before this
- A project config names a store of the project's own: `path` in a `store` table
  of `.gage/config.toml`, as a path under the project's `.gage` directory.
  Commands run in the project use that store. `GAGE_STORE` takes precedence over
  it
- `gage status` marks a store that `GAGE_STORE` or a project config selected
- `gage tag rename` gives a tag a new name
- `gage dataset add -S, --stored` adds a dataset of sessions already in the
  store, selected by ID or by the selection options. Nothing is read from a
  source

### Other changes

- The model sizes of the Claude driver default to `haiku`, `sonnet`, and `opus`,
  which are the latest release of each family. They were `claude-haiku-4-5`,
  `claude-sonnet-4-6`, and `claude-opus-4-8`. Set `drivers.claude.models.small`,
  `medium`, or `large` to keep a fixed model

## [0.6.0]

### Breaking changes

- The `session_change` table is renamed `session_publish_change`. A query that
  names `session_change` fails
- A scanner narrows the query tool with methods: `Query::new().session(s)` for
  one session and `Query::new().session(s).range(start, end)` for a line range
  of it. `Query::with_session` and `Query::with_session_range` are removed
- A scanner gives a line range with `range(start, end)`, where it was
  `lines(start, end)`: on `messages()`, `tool_uses()`, and `compress()`

- A session source in the `native` table of `~/.gage/config.toml` with a
  relative path is an error. A name `default` in that table is now the default
  session source

### Enhancements

- `gage native` manages the names of session sources with `add`, `list`, `edit`,
  `rename`, and `delete`, where a name was set only by editing a config file.
  `gage native list` shows each name in effect in the current directory, its
  source, and the config file that sets it, with the built-in schemes.
  `gage native add --project` writes the project config file
- `gage merge` and `gage pull` take `--type` to merge every object of a type,
  such as `issue`, with everything those objects link
- The `native.default` setting names the default session source: the source a
  command reads when `--native` is omitted. When no config sets it, a command
  reads the default directory of the default driver, as before
- A project sets session sources in `.gage/config.toml` under the project
  directory. A command run in the project directory or below it reads the
  `native` table of that file, and a name the file sets replaces the same name
  in `~/.gage/config.toml`. A relative path in the file is under the project
  directory
- A scanner defines query views for its scan in an `init` function:
  `context().query_view(name, sql).description(text)`. A view is a named
  `SELECT` over the scan's tables. The query tool serves the views to every
  agent of the scan and lists them in its description. Gage calls `init` once
  for each scanner, with the scanner's params, before any task starts. A view
  that cannot be created stops the scan before any task

### Other changes

- `gage session list --stored` lists sessions by the time of their last entry,
  most recent first, and shows that time in an `Active` column. It ordered them
  by the store's last write and showed when each was added, in a `Created`
  column, before. `--share` is listed the same way. `--dataset` keeps member
  order and shows the `Active` column
- `gage scan delete` keeps a note or an issue that another scan run or an issue
  still uses, and reports the number it kept. It deleted every note and issue
  the scan run wrote before, including an issue that an earlier scan run also
  wrote and a note that a later scan run carried forward
- The confirmation prompt of `gage fetch` and `gage pull` selects "No" when it
  opens, where it selected "Yes" before
- `gage init` shows one line for each coding agent it sets up or removes, such
  as "Installing support for Claude Code", where it showed a line for each step
- `gage init` no longer shows a line for a store that already exists
- `gage backup` no longer reports the objects and tags that are only on the
  remote, and no longer suggests `--prune` for them. A remote that several
  stores back up to holds objects that each store lacks. `--prune` still lists
  what it deletes
- `gage backup` no longer reports an object as diverged when the remote holds a
  newer edit of it that the store also holds. It counts the object as newer on
  the remote, exits without an error, and does not replace it under `--force`,
  where `--force` replaced the newer edit with the older one before
- A change to an object keeps what a newer release of Gage added to it: files
  and attributes that this release does not recognize were removed by an edit or
  a merge before
- A change to an object keeps the object's type version, where it was raised to
  the version of the release that made the change before
- An issue with a file under `changes` that this release does not recognize is
  read, where it was an error before

## [0.5.0]

### Enhancements

**Pi**

- The `pi:` session source reads Pi coding agent sessions: `gage session list`,
  `gage session view`, `gage session add`, and `gage query` work on them as they
  do on Claude Code sessions
- `gage init` sets Gage up in Pi: it installs the Gage skills as a Pi package
  and registers the Gage MCP server. The skills are named `gage-blame`,
  `gage-publish`, and `gage-resolve` in Pi. `gage init --remove` removes both,
  and `gage status` shows Pi's version, its sign-in, and the install
- Pi can be the default driver. Scan agents run on Pi, and `gage resolve` and
  `gage publish` start Pi sessions
- The `drivers.pi.models` settings name the model of each size for Pi. They
  default to Anthropic models
- A `gage` command run from a Pi session's shell knows the session it runs in.
  The `issue_assign` tool does not work in Pi, which does not name the session
  to an MCP server

**Sessions**

- A session source can be a scheme alone, which is the default directory of that
  scheme: `--native claude` is `--native claude:`
- The `native` settings give names to session sources. With
  `work = "pi:~/work/agent"` under `[native]`, `--native work` reads that
  source. A name is accepted wherever a session source is, and is looked up
  before a scheme

**Issues**

- When the `issue_assign` tool cannot identify the session a call comes from,
  its error names the coding agent that made the call and its version

**Remotes**

- The `query` tool's `gage_store` parameter reads the store at a path in place
  of the main store, as `GAGE_STORE` does for a command. With `stored_remote`,
  the remote is one of that store

**Scans**

- `gage scan --ignore-missing-harness` starts a scan when the default driver's
  harness is not installed or not logged in. A scan whose tasks start no agents
  then runs without a harness

### Fixes

- A scanner tool handler that fails with a `gage::Error`, as `?` on a runtime
  function such as `write_note` does, gives the agent the error's message. The
  agent received "internal server error" before and could not correct its call
- A scan records the params its scanners ran with: the declared defaults with
  the configured and `#{...}` values applied. The `params` column of the
  `scan_task` table holds them as a JSON object. A scan made before this has
  null there
- `--since`, `--limit`, and `--sample` select stored sessions by the time of
  their last entry. They went by the time the store last wrote the session, so a
  rewrite of a session's metadata made an old session count as recent. This
  applies to `gage scan --stored` and `--stored-remote`, to `gage publish`, and
  to `--since` on `gage session list` and `gage session find` over stored
  sessions. A session with no dated entry still goes by the store's time
- The `query` tool says how to read the next page of a result: a page that has
  another ends with the arguments of the call that reads it, and the parameter
  descriptions say that `cursor` and `page` are sent without `sql`. Agents sent
  all three, which the tool refuses, and the refusal now says what to send

### Other changes

- The `backup.sources` setting is renamed `backup.native`. A config file that
  sets `backup.sources` must be edited, because the old name is not read
- A session source must name its driver. A path with no scheme and a scheme that
  no driver serves are errors, where both went to the default driver before. A
  `backup.native` entry that is a path alone must be edited to add its scheme.
  The `drivers.default` setting names the driver whose default directory a
  command reads when it names no session source

## [0.4.0]

### Enhancements

**Codex**

**IMPORTANT:** This is a preview release of Codex support.

- The `codex:` session source reads Codex CLI sessions: `gage session list`,
  `gage session view`, `gage session add`, `gage blame`, and `gage query` work
  on them as they do on Claude Code sessions
- `gage init` sets Gage up in every installed coding agent it has a driver for,
  Claude Code and Codex, and no longer fails when Claude Code is not installed.
  `--driver` names the drivers to set up, and `gage init --remove` removes Gage
  from the same agents
- The Gage plugin installs into Codex with its MCP tools and the `blame`,
  `publish`, and `resolve` skills
- Scanner agents run on Codex. A model with the `codex` scheme, as in
  `codex:small`, or a size when `codex` is the default driver, runs the agent on
  Codex over sessions of either driver. Codex reports no cost for an agent
- `gage resolve` and `gage publish` start their session in the default driver's
  coding agent, Claude Code or Codex
- An issue assigned from a Codex session records that session as its holder
- The `drivers.default` setting names the driver that a session source or an
  agent model with no scheme goes to. `gage init` writes it when the config
  names none, asks when more than one driver is set up, and replaces it with
  `--default`
- A scanner agent's model takes a driver scheme, as in `claude:small`, which
  names the driver that runs the agent. A scan can read one driver's sessions
  while its agents run on another
- `drivers.<driver>.models.<size>` settings name the model a driver uses for the
  `small`, `medium`, and `large` model sizes
- `gage status` shows the coding agent, login, and plugin of each driver. An
  agent that is not installed is shown as not installed and is a problem only
  for the default driver. A plugin of another version than the build's is a
  problem that `gage init` fixes

**Remotes**

- `gage fetch` fetches from a remote without changing the store's objects.
  `gage merge` merges what was fetched, and `gage pull` does both in one run
- `-R, --stored-remote <NAME>` reads the sessions fetched from a remote and not
  yet merged. `gage session list`, `view`, and `find`, `gage query`,
  `gage blame`, `gage index`, and `gage scan` accept it, as does the `query`
  tool through its `stored_remote` parameter
- `gage scan --stored-remote` scans fetched sessions and writes its dataset,
  notes, and issues to the store. These objects are withheld until the sessions
  are merged: `gage push` refuses them and `gage backup` leaves them out
- `-N` is the short form of `--native` on every command that takes a session
  source

**Scans**

- Experimental `checks` scanner applies the `general` and `code-review` checks
  to each session in one agent call
- `gage scan list` and the scan view report a cost of "unknown" in place of
  `$0.00+` when no agent reported a cost

### Fixes

- The `issue_assign` tool is always listed. It was left out when the server
  started without `CLAUDE_CODE_SESSION_ID` set, and a call whose session cannot
  be named is now refused with a message that says so

### Other changes

- `gage fetch` no longer merges and no longer accepts a URL, and its `--ours`
  and `--theirs` options moved to `gage merge`. `gage pull` does what
  `gage fetch` did before
- `--native <SOURCE>` replaces `-s, --source` on every command that takes a
  session source. The `query` tool's `source` parameter is renamed `native` to
  match
- `gage query` no longer reads another store through a `gage:<path>` source.
  `--stored-remote` reads a remote's fetched objects instead
- `gage remote rename` is faster

## [0.3.1]

Pending release

### Enhancements

- `gage remote rename` renames a remote and keeps its settings and what it
  tracked
- `gage remote edit` changes a remote's URL (`--url`) and backup target mark
  (`--backup`, `--no-backup`)
- `gage remote edit` adds, removes, and clears default push and fetch objects
  (`--add-push`, `--remove-push`, `--no-push`, and the `fetch` equivalents)
- `gage blame` finds sessions that recorded a file under another path to the
  same repository: a moved repository, a session from another machine, or a
  published session

### Fixes

- `gage blame` attributes an edit that was committed after an unrelated commit
- `gage blame` attributes a shell write to a file the command names relative to
  a `cd`, through a variable it assigned, or by its bare name as a redirect
  target or a quoted string in an inline script
- Files with `[`, `?`, or `*` in their path are recorded as read or written

### Other changes

- `--since <SINCE>` replaces `--days` and `--today` on `gage scan`,
  `gage session add`, `gage dataset add`, and `gage publish`. It takes a
  duration such as `1h`, `30m`, or `7d`, as `gage session list --since` does.
- Support reading sessions from different stores via query cmd/tools.

## [0.3.0]

### Enhancements

**Publish**

- `gage publish` writes a shareable copy of a session with secrets, personal
  information, system details, and unfit language removed
- Filters select what is removed: `gitleaks`, `secret`, `pii`, `system`,
  `language`, and `harness`, chosen by name or by group (`public`, `trusted`,
  `reading`)
- A pending publish is reviewed before it is written: `gage publish view`,
  `show`, `edit`, `refresh`, and `apply`
- `gage publish --batch` publishes without an interactive session and writes a
  session again only when it changed
- User defined filters load from the project, `~/.gage/local/filters/`, and
  `~/.gage/lib/filters/`
- A `publish` skill drives a publish from a Claude Code session

**Shares**

- `gage share` collects published sessions into a set to push to others
- A share names the filters every member must have been published with
- `gage publish --share` adds a published session to a share

**Push and fetch**

- `gage remote edit` records the objects a remote pushes and fetches by default
- `gage push` and `gage fetch` use those defaults when no object is named

**Store**

- `GAGE_STORE` sets the store location
- A store opens inside an existing Git repository, where Gage writes only under
  `refs/gage/`

**Sessions**

- `gage session find` limits a search with `--since`, `--user`, `--assistant`,
  and `--tool`
- `gage session move` moves a native session to another project
- Listings are not truncated when output is piped

**Query**

- `tool_use_file` and `native_tool_use_file` list the files each tool call
  wrote, read, or cited
- `session_change` lists what a publish changed in a session
- A `help` table documents the query surface by topic
- `session` and `native_session` gain title, session type, and summary columns

**TUI**

- The session view shows attachments
- The session view shows redacted text for a published session
- Session entries render with a consistent layout for attributes and body
  content
- The native source of an entry is shown as JSON

### Fixes

- Token and cost totals include refused requests, subagent runs, and the title
  model
- Invalid JSON lines in a session file no longer fail the read
- Redraw loops in the scan view and app event handling
- Continue prompts when `--yes` is given
- Project filter in `gage session list`
- Git repository resolution with relative paths

### Other changes

- `query` and `tools` skills removed; the `help` table and the MCP server
  instructions replace them
- Release binary optimized for size
- DataFusion upgraded

## [0.2.0]

### Enhancements

**Sharing and backup**

- `gage push` and `gage fetch` move objects between a store and a remote, taking
  everything an object links
- `gage backup` copies the whole store to a remote, and `gage fetch` restores it
- `gage remote` manages remotes

**Datasets, attachments, and tags**

- `gage dataset` collects sessions and attachments into a set you scan as a unit
- `gage attachment` gives scanners files to read, such as a project's config and
  rule files
- `gage tag` names a stored object, and the name is accepted wherever an ID is

**Query**

- `gage query` reads the whole store with SQL: sessions, tool calls, notes,
  issues, scans, datasets, attachments, and tags
- `gage query` runs SQL from arguments or from a `.sql` script file
- `gage blame` finds the sessions that wrote given lines of a file

**Resolve**

- `gage resolve` reclaims issues left assigned by an interrupted run
- `gage resolve` selects its model with `--model`

**TUI**

- A store view browses stored objects as a tree
- The session view filters which entries appear and opens at a chosen line
- A scan view shows a scan's tasks, notes, issues, and live agent sessions

**Sessions**

- Session listings show token count and cost

### Other changes

- Store moved from a SQLite database at `~/.gage/data/gage.db` to a Git
  repository at `~/.gage/store.git`; 0.1.x data does not carry forward
- Config is a single file at `~/.gage/config.toml`; project-level
  `.gage/config.toml` is removed
- `gage pull` replaced by `gage fetch`
- `gage config show` replaced by `gage config list` and `gage config get`
- `gage mcp` serves stdio only; the `http` subcommand removed
- `gage agent` and `gage test` commands removed
- `finding-issues` scanner renamed to `findings`
- Scanners load from the project, `~/.gage/local/scanners/`, and
  `~/.gage/lib/scanners/`

## [0.1.1]

### Enhancements

- User defined scanners

### Fixes

- Agent auth errors for scans on macOS
- Scanner parse error handling

### Other changes

- Use plugin defined agents for resolve skill tasks
- Use 'wontfix' instead of 'skipped' as close reason
- Scanner Rune source cleanup

## [0.1.0]

This is the initial Gage release (MVP).

Refer to docs for features.

## [0.1.0-rc.4]

Misc fixes

## [0.1.0-rc.3]

- Release candidate for 0.1.0 (MVP)
