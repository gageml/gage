---
title: gage init
description:
  Command reference for gage init, which sets up Gage in the installed coding
  agents
---

The `gage init` command sets up Gage. It creates the store when there is none
and installs the Gage plugin, an MCP server and skills, in each coding agent
it can be set up in: Claude Code (`claude`), Codex (`codex`), and Pi (`pi`).
Run it again after upgrading Gage so each agent gets the plugin of the new
version. When no scanner is installed, it also offers to install the scanners
that Gage publishes.

```cli
gage init [OPTIONS]
```

| Option              | Description                    |
| ------------------- | ------------------------------ |
| `-d, --driver NAME` | Driver to set up (repeatable)  |
| `--default NAME`    | Default driver                 |
| `-r, --remove`      | Remove Gage from coding agents |
| `--no-scanners`     | Leave scanners uninstalled     |
| `-y, --yes`         | Skip prompts                   |

Without `--driver`, Gage is set up in every installed agent it has a driver for.
With `--driver`, only the drivers named are set up. No installed agent is an
error.

A driver that the config disables is not set up, and naming one with `--driver`
or `--default` is an error. See
[Disabled drivers](/commands/config#disabled-drivers).

For Codex the plugin's MCP server is registered with its tools approved. Codex
otherwise refuses a tool that changes anything when it runs without a person to
ask.

For Pi the plugin is installed in two parts. The skills are a Pi package that
`gage init` writes under `~/.gage` and installs with `pi install`. Pi loads the
package from that directory. The MCP server is registered with `pi mcp add`,
with its tools declared to the model as Pi's own tools are. Pi keeps every skill
under one set of names, so the Gage skills are named `gage-blame`,
`gage-publish`, and `gage-resolve` in Pi, and a skill is invoked as
`/skill:gage-blame`. See [Gage in Pi](/sessions#gage-in-pi).

## Default driver

The default driver is the driver whose sessions a command reads when it names
no session source and no config sets a default session source, and where a
model with no driver named goes. It is the `drivers.default` setting; see
[`gage config`](/commands/config#settings).

`gage init` leaves a default the config file already names as it is, so running
it again asks nothing. When the file names none:

- One driver is set up: it becomes the default.
- Two or more are set up: `gage init` asks which is the default.
- Two or more are set up and `--yes` is given: `--default` is required.

`--default` names the default driver, and replaces one the config file already
names. The driver's agent must be installed. It need not be one of the drivers
this run sets up.

## Site

`gage init` names the site when the config file names none. The name is
`user@hostname`, and it is written as the `site.name` setting. A name the file
already sets is left as it is. Every object Gage creates records the name; see
[Site](/commands/config#site).

## Scanners

When no scanner is installed, `gage init` installs every scanner in the `gage`
namespace of the scanner source, with the scanners they require. The plan shown
before the confirmation lists them. `--no-scanners` installs nothing.

When one or more scanners are installed, `gage init` leaves them as they are.
To upgrade them, run [`gage scanner upgrade`](/commands/scanner#scanner-upgrade).

Installing reads the scanner source with Git. If that fails, the rest of the
setup still completes and `gage init` reports why the scanners were not
installed. See [`gage scanner`](/commands/scanner).

## Remove

`gage init --remove` removes the plugin from every installed agent, or from the
agents `--driver` names. The store and the config stay. The plugin is removed
from the agent of a disabled driver as from any other.

To remove the rest of a Gage installation, see
[_Uninstall Gage_](/uninstall).
