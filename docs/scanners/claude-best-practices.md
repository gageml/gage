---
title: claude-best-practices
description:
  Checks each project's Claude Code configuration against the practices that
  Claude Code's documentation states
---

The scanner checks the Claude Code configuration of each project that appears
in a scan against practices stated in
[Claude Code's documentation](https://code.claude.com/docs/en/best-practices).
The configuration is the project's instruction files, such as `CLAUDE.md`,
rules, and skills, and its settings files. A finding describes one place where
the files depart from a practice and says what to change.

The scanner reads project files. It does not read the sessions themselves. The
sessions in a scan say which projects to check.

## Practices

A practice is checked in one of two ways. The scanner's own code checks the
practices that can be decided exactly. An agent that reads the project's files
judges the rest.

| Practice                   | Checked by | Finding                                                                                                                              |
| -------------------------- | ---------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `claude-md-size`           | Code       | A `CLAUDE.md` or `CLAUDE.local.md` file is over 200 lines                                                                            |
| `local-memory-ignored`     | Code       | The project has a `CLAUDE.local.md` and its `.gitignore` has no entry for the file                                                   |
| `claudeignore`             | Code       | The project has a `.claudeignore` file, which Claude Code does not read                                                              |
| `settings-json`            | Code       | A project settings file is not valid JSON                                                                                            |
| `auto-mode-scope`          | Code       | A project settings file has an `autoMode` block, which Claude Code reads from user and managed settings only                         |
| `broad-allow-rules`        | Code       | A `permissions.allow` rule allows any command, such as `Bash(npx *)`, or has no space before its trailing `*`, such as `Bash(git*)`  |
| `secret-deny-rules`        | Code       | The project's `.gitignore` lists `.env` files and no `permissions.deny` rule in the project's or the user's settings covers them     |
| `discoverable-content`     | Agent      | An instruction file restates what Claude can find by reading the repository                                                          |
| `emphasis`                 | Agent      | An instruction file leans on emphasis such as `IMPORTANT` or capitalized `NEVER`                                                     |
| `verification-commands`    | Agent      | The instruction files leave out the test, typecheck, and lint commands that the project's manifests define                           |
| `scoped-content`           | Agent      | `CLAUDE.md` holds a multi-step procedure, which belongs in a skill, or content for one part of the codebase, which belongs in a rule |
| `enforced-rules`           | Agent      | An instruction guards something costly or irreversible and no hook or deny rule enforces it                                          |
| `side-effect-skills`       | Agent      | A skill with side effects does not set `disable-model-invocation: true`                                                              |
| `conflicting-instructions` | Agent      | Instructions contradict each other, or name a file, command, or setting that does not exist                                          |

The code checks read only the files the scanner attaches. `local-memory-ignored`
does not see a global Git excludes file, and `secret-deny-rules` does not see
managed settings. The scanner does not attach `.env` files, so
`secret-deny-rules` takes the `.gitignore` entry as the sign that the project
has them.

## How it works

The scanner runs three tasks.

The `attach_project_files` task adds two attachments per project that appears
in the scan. `project-claude-files` holds the project's `CLAUDE.md`,
`.claude/CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, settings files, rules,
skills, commands, agent definitions, `.gitignore`, and `.claudeignore`.
`project-stack-files` holds its manifest files. The task also adds a
`claude-config` attachment that holds the user's settings files from
`~/.claude`.

The `check_projects` task applies the code checks to each project and writes one
finding note per departure.

The `review_projects` task submits each project's files to one agent. The agent
reads the instruction files, the shared settings file, and the manifests, and
writes finding notes for the agent-judged practices. The agent does not see
`.claude/settings.local.json`. A file over 30,000 characters is cut at that
length. A project with no instruction files is skipped.

When a project's files have not changed since the last run, both tasks carry
the existing findings forward and no agent is called.

## Selecting practices

The `practices` param lists the practices to check. It defaults to every
practice. To check some of them, override the param:

```cli
gage scan -s 'claude-best-practices#{practices: ["claude-md-size", "emphasis"]}'
```

To set it in the config file:

```toml
[scanners.claude-best-practices.params]
practices = ["claude-md-size", "emphasis"]
```

A selection with no agent-judged practice calls no agent.

## What it writes

The scanner writes notes that are in turn used by downstream issue writers. In
particular, [`findings`](/scanners/findings) reads
`claude-best-practices[finding]` notes and reports issues from them.

| Note                             | Description                                                | Target     |
| -------------------------------- | ---------------------------------------------------------- | ---------- |
| `claude-best-practices[finding]` | Claude Code config that departs from a documented practice | Attachment |

A note opens with the project directory. Its metadata names the practice, the
project directory, and the files the finding refers to.

## Running

Install the scanner and run it:

```cli
gage scanner install claude-best-practices
gage scan -s claude-best-practices
```
