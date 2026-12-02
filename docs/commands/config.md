---
title: gage config
description:
  Command reference for gage config, including subcommands to list, get, and
  edit Gage configuration
---

The `gage config` command manages Gage configuration. The user config is one
TOML file, `~/.gage/config.toml`. When `GAGE_HOME` is set, the file is
`$GAGE_HOME/config.toml`. A project can set any setting in a file of its own,
which takes the same settings; see [Project config](#project-config).

```cli
gage config <COMMAND>
```

## config list

List the effective configuration.

```cli
gage config list
```

Every setting is printed as `name = value` with its working value in the
current directory: the value of the nearest config file that sets it, or the
default when no file does. See [Project config](#project-config). A store that
a config file names is printed as `store.path` with its full path.

```toml
backup.native = []
drivers.claude.enabled = true
drivers.claude.models.large = "opus"
drivers.claude.models.medium = "sonnet"
drivers.claude.models.small = "haiku"
drivers.codex.enabled = true
drivers.codex.models.large = "gpt-6.1-sol"
drivers.codex.models.medium = "gpt-6.1-terra"
drivers.codex.models.small = "gpt-6-luna"
drivers.default = "claude"
drivers.pi.enabled = true
drivers.pi.models.large = "anthropic/claude-opus-4-8"
drivers.pi.models.medium = "anthropic/claude-sonnet-4-6"
drivers.pi.models.small = "anthropic/claude-haiku-4-5"
issues.related_threshold = 0.2
scanners.disable = []
scanners.enable = []
scanners.source = "https://github.com/gageml/gage-scanners.git"
storage.max_session_size = "256MB"
```

## config get

Show the effective value of one setting.

```cli
gage config get <NAME>
```

`NAME` is dotted, as printed by `gage config list`. A string prints without
quotes. Any other value prints as it appears in the config file.

## config edit

Edit the Gage config file in the system editor.

```cli
gage config edit
```

The editor is `$VISUAL`, then `$EDITOR`. If the config file does not exist, it
is created with default values before the editor opens.

## Settings

| Setting                          | Default        | Description                                                                                                                                                                             |
| -------------------------------- | -------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `scanners.enable`                | `[]`           | When non-empty, only these scanners run by default. Entries may contain `*` wildcards. An entry without a `/` names a scanner in any namespace, and an entry with one names a full name such as `gage/general`.                                                                                                  |
| `scanners.disable`               | `[]`           | Scanners that never run by default. Takes precedence over `enable`. Entries may contain `*` wildcards.                                                                                  |
| `scanners.source`                | gage-scanners on GitHub | Git repository that [`gage scanner`](/commands/scanner) installs scanners from. The value is a URL or the path of a local repository. |
| `issues.related_threshold`       | `0.2`          | Similarity score at or above which `gage issue show` lists an issue as related.                                                                                                         |
| `storage.max_session_size`       | `"256MB"`      | Largest total content a single session may write to the store. Accepts a byte count or a `KB`, `MB`, or `GB` suffix. `--max-size` overrides it for one command.                         |
| `backup.native`                  | `[]`           | Session sources whose sessions `gage backup` adds to the store before each backup. Each entry is `SCHEME:PATH`, a scheme alone, or a name set under `native`. `gage backup --native` replaces the list for one run. See [Backup sources](#backup-sources). |
| `drivers.default`                | `"claude"`     | Driver that a scanner agent model with no scheme goes to, and driver whose default directory a command reads when it names no session source and `native.default` is not set. `gage init` writes it when the config file does not set it, and `gage init --default` replaces it. |
| `drivers.<driver>.enabled`       | `true`         | Whether Gage uses a driver. See [Disabled drivers](#disabled-drivers).                                                                                                                  |
| `drivers.<driver>.models.<size>` | driver default | Model that a driver uses for a model size. `<size>` is `small`, `medium`, or `large`. Scanner agents and `gage resolve` and `gage publish` sessions that name a size run on this model. |
| `site.name`                      | not set        | Name of the site: this Gage setup, as the place an object is created. See [Site](#site).                                                                                               |
| `store.path`                     | not set        | Store that commands use, as a path under the `.gage` directory of the config file. See [Store path](#store-path).                                                                       |
| `native.default`                 | not set        | Session source that a command reads when it names none. See [Default session source](#default-session-source).                                                                          |
| `native.<name>`                  | not set        | Session source that `<name>` stands for wherever a session source is given. See [Native source names](#native-source-names).                                                           |

A driver's model sizes are set in a `models` table under the driver's name:

```toml
[drivers.claude.models]
medium = "claude-sonnet-4-6"
large = "claude-opus-4-8"
```

A size the table does not set keeps the driver's default. `gage config list`
shows the model each size uses.

The models a Codex account can use depend on its ChatGPT plan, and Gage does not
check them. When the plan lacks a size's default model, an agent that names the
size fails with Codex's message. Set the size to a model the plan has:

```toml
[drivers.codex.models]
medium = "gpt-5.6-terra"
large = "gpt-5.6-terra"
```

Pi reaches many model providers and names a model as `<provider>/<id>`. The
sizes of the `pi` driver default to Anthropic models. A Pi user of another
provider sets each size to a model of that provider, named as
`pi --list-models` names it:

```toml
[drivers.pi.models]
small = "anthropic/claude-haiku-5-5"
medium = "anthropic/claude-sonnet-5-5"
large = "anthropic/claude-opus-5-5"
```

`gage status` and the check a scan makes before it starts ask Pi whether it is
signed in to the provider of the `medium` model.

### Disabled drivers

A driver is disabled when `enabled` is `false` in the table under the driver's
name:

```toml
[drivers.codex]
enabled = false
```

Gage does not use a disabled driver's agent:

- A session source of the driver is an error, wherever a session source is
  given. This includes a name set under `native` that stands for one.
- A scanner agent model with the driver's scheme is an error.
- `gage init` does not set Gage up in the driver's agent, and
  [`gage status`](/commands/status) and
  [`gage native list`](/commands/native) leave the driver out.
- A command run in the driver's agent does not see the agent's session as the
  current session.

Sessions of the driver that are already in the store are read as before.
`gage init --remove` still removes the plugin from the driver's agent.

The driver that `drivers.default` names cannot be disabled. When it is, every
command but `gage config` and `gage native` fails with an error that names both
settings.

### Site

A site is one Gage setup: one account's Gage on one machine, with its config
file. Every object Gage creates records the name of the site that created it,
in a `site` file of the object. The name stays with the object when it is
edited, pushed, fetched, or merged, so it says where the object was created
wherever the object is held.

```toml
[site]
name = "ada@engine"
```

`gage init` writes the name as `user@hostname` when the config file does not
set one. Any one line of text is accepted.

A command that creates an object fails when the config file sets no name, and
the error says to run `gage init`. A command that creates nothing runs without
one. An object created before sites were recorded has no site.

The `site` column of the `session`, `note`, `issue`, `scan`, `dataset`,
`attachment`, and `share` tables of [`gage query`](/commands/query) holds the
name, and it is null for an object that has no site.

The site is the one the config in effect names, whichever store a command
writes: a store that `store.path` names and a store that `GAGE_STORE` names
record the same site as the store under the Gage home. A
[project config](#project-config) that sets `site.name` names the site of the
objects created in that project.

### Native source names

The `native` table gives names to session sources. A name is accepted wherever
a session source is: the `--native` option of every command, the `backup.native`
setting, and the `native` parameter of the `query` tool.

```toml
[native]
work = "pi:~/work/agent"
```

```cli
gage session list --native work
```

[`gage native`](/commands/native) adds, lists, edits, renames, and deletes
the names without opening the file.

A source is `SCHEME:PATH` or a scheme alone. A name cannot stand for another
name. A name must not be empty and must not contain a colon.

A name is looked up before a scheme. A name that is also a scheme, such as
`claude`, replaces the scheme written alone. The scheme with its colon,
`claude:`, still names the default directory of the scheme.

A source in the user config has an absolute path or a path under `~`. A
relative path there is an error. A relative path in a
[project config](#project-config) is under the project directory.

A command fails when the table holds a name or a source that breaks these rules.
`gage config` runs with such a table, so `gage config edit` can correct it.

### Default session source

The name `default` in the `native` table is the default session source: the
source a command reads when `--native` is omitted.

```toml
[native]
default = "pi:~/work/agent"
```

The value follows the rules of every other name in the table. It is
`SCHEME:PATH` or a scheme alone, and it cannot be another name. When no config
sets `native.default`, a command reads the default directory of the default
driver, which the `drivers.default` setting names.

`native.default` does not change the default driver. Scanner agents and
`gage resolve` and `gage publish` sessions run on the driver that
`drivers.default` names.

### Project config

A project sets settings of its own in `.gage/config.toml` under the project
directory. The file takes the same settings as the user config. A command reads
the file when it runs in the project directory or in a directory below it.

```toml
[backup]
native = ["claude"]

[native]
default = "claude:sessions"
```

With this file in `~/code/app/.gage/config.toml`, `gage session list` run under
`~/code/app` lists the Claude Code sessions under `~/code/app/sessions/projects`,
and `gage backup` run there reads the `claude` source alone.

The config in effect in a directory starts with the user config. Each project
config between the home directory and the current directory is then applied
over it, the one nearest the current directory last. The home directory is not
a project. A command run outside the home directory reads each project config
up to the root of the filesystem. How a project config applies depends on the
kind of setting:

| Kind                                                                                                                             | Rule                                                                              |
| -------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| A single value, such as `drivers.default` or `site.name`                                                                           | The nearer file replaces the value.                                               |
| A list: `backup.native`, `scanners.enable`, `scanners.disable`                                                                     | The nearer file replaces the whole list. The lists are not combined.              |
| Named entries: `native.<name>`, `drivers.<driver>.models.<size>`, and each param of `scanners.<name>.params` and `filters.<name>.params` | The entries of the nearer file join the others. An entry of the same name is replaced. |

A setting that no project config sets keeps the value of the user config, or
its default.

The `backup.native` list has one more rule, which
[Backup sources](#backup-sources) describes.

Each file is checked alone. A command fails when a file does not fit the
settings, and the error names the file.

A relative path in a project config is under the project directory, which is
the directory that holds `.gage`. An absolute path and a path under `~` are
read as written.

`gage config edit` edits the user config. A project config is edited as a
file.

A project config can arrive with a cloned repository, and it then applies to
every `gage` command run in that repository.

#### Store path

A config file names the store that commands use with `path` in the `store`
table.

```toml
[store]
path = ".gage/store.git"
```

With this file in `~/code/app/.gage/config.toml`, every command run under
`~/code/app` uses the store at `~/code/app/.gage/store.git` in place of
`~/.gage/store.git`. The cache, the user config, and everything else under
`~/.gage` stay in use.

The path names a place under the `.gage` directory that holds the config file.
In a project config that is the project's `.gage` directory. In the user config
it is the Gage home, so `.gage/store.git` there names the default store. A
command fails when the path is absolute, is under `~`, holds `..`, or names a
place outside `.gage`. A project config can arrive with a cloned repository,
and this rule keeps it from naming a store elsewhere on the machine.

A project store is created with [`gage store init`](/commands/store) run in the
project directory. A store is not a file to commit, so the project's
`.gitignore` should list it.

The store in use is, in order: the path in `GAGE_STORE` when that variable is
set, the store of the nearest config file that sets `store.path`, and
`~/.gage/store.git`. [`gage status`](/commands/status) prints the store in use
and marks one that `GAGE_STORE` or `store.path` selected.

#### Backup sources

The `backup.native` list belongs to one store. [`gage backup`](/commands/backup)
reads the list from the config file that names the store in use, or from a
project config nearer the current directory. A config file further out than
the one that names the store is not read for this setting.

| Store in use                                    | `backup.native` that applies                                                             |
| ----------------------------------------------- | ---------------------------------------------------------------------------------------- |
| `~/.gage/store.git`, or the store the user config names | The list of the nearest config file that sets one, the user config included. |
| The store a project config names with `store.path` | The list of that project config, or of a project config nearer the current directory. |
| The store `GAGE_STORE` names                    | None. No config file names this store.                                                   |

When no list applies, `gage backup` reads no source and sends the store as it
is. The sessions of the sources that the user config lists are therefore not
added to a project's store. A project that backs up sources of its own lists
them in its own config file:

```toml
[store]
path = ".gage/store.git"

[backup]
native = ["claude:sessions"]
```

`gage config list` and `gage config get backup.native` print the list that
applies to the store in use.
