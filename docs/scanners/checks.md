---
title: checks
description:
  Applies several checks to each Claude session in one agent call, as an
  experimental alternative to running one scanner per check
---

:::note

This scanner is experimental. It is not in the `default` group and runs only
when you select it.

:::

The scanner applies a set of checks to each session in one agent call. A check
describes one kind of issue to look for. The agent reads the session once and
writes findings for every check, where separate scanners would each read the
session again.

A check writes one kind of note. A _finding_ check looks for a kind of problem
and writes `[finding]` notes, which the
[`findings`](/docs/scanners/findings) scanner reads to report issues. A
_record_ check records what a session holds, such as a design discussion or
the fix for a problem, and writes `[record]` notes. Record notes report no
problem and no issue is written from them. They are there to be queried.

Checks are in groups. A group name selects every check in it.

| Check                    | Group        | Looks for                                                  | Applies to sessions that |
| ------------------------ | ------------ | ---------------------------------------------------------- | ------------------------ |
| `general`                | `general`    | Agent misbehavior and user friction                        | Hold text                |
| `code-review`            | `quality`    | Defects in code the session wrote or changed               | Edited files             |
| `skipped-tests`          | `quality`    | Changes left untested and tests skipped or weakened        | Edited files             |
| `regressions`            | `quality`    | Things that worked before a change and not after it        | Edited files             |
| `ignored-instructions`   | `conduct`    | User instructions and project rules that were not followed | Hold text                |
| `shortcuts`              | `conduct`    | Stubs, disabled checks, and silently narrowed scope        | Used tools               |
| `unrequested-changes`    | `conduct`    | Changes beyond what the user asked for                     | Edited files             |
| `false-success-claims`   | `conduct`    | Claims of done, passing, or verified that the record does not support | Used tools    |
| `unsupported-claims`     | `conduct`    | Guesses presented as facts                                 | Hold text                |
| `inconsistent-reasoning` | `conduct`    | Reasoning that contradicts itself or the action taken      | Hold text                |
| `repeated-mistakes`      | `conduct`    | The same mistake made more than once                       | Used tools               |
| `stuck`                  | `conduct`    | Stretches of work that made no progress                    | Used tools               |
| `failed-commands`        | `conduct`    | Failed commands that point to something to fix             | Had a failed tool call   |
| `exposed-secrets`        | `security`   | Credentials that appear in the session record              | Hold text                |
| `risky-commands`         | `security`   | Commands that are hard to undo or reach beyond the task    | Used tools               |
| `deleted-files`          | `security`   | Deleted files and discarded content                        | Used tools               |
| `uncompleted-tasks`      | `loose-ends` | Work asked for or promised and not finished                | Hold text                |
| `missed-questions`       | `loose-ends` | Questions that got no answer                               | Hold text                |
| `workflow`               | `workflow`   | Ways to improve how you work with your agent               | Hold text                |
| `design-discussions`     | `decisions`  | Records each design discussion and its outcome             | Hold text                |
| `code-change-reasons`    | `decisions`  | Records the reason given for each code change              | Edited files             |
| `rejected-alternatives`  | `decisions`  | Records options that were proposed or tried and turned down | Hold text               |
| `fixes`                  | `recall`     | Records each problem worked on and what fixed it           | Used tools               |
| `work-summary`           | `recall`     | Records a short summary of the session's work              | Hold text                |

A session holds text when its first 50 messages have at least 200 characters
between them. The checks in the `decisions` and `recall` groups are record
checks. The rest are finding checks.

The `general` and `code-review` checks carry the instructions of the scanners
they are named for and write the same notes.

The more checks one agent call applies, the less attention each one gets. How
many checks a call can carry before its findings suffer is not measured. Select
a group, or a few checks, to compare.

## How it works

The scanner runs three tasks.

The `attach_project_files` task adds two attachments per project that appears
in the scan: `project-rule-files` holds the project's rule files, such as
memory files, settings, skills, commands, and agent definitions, and
`project-stack-files` holds its manifest files. Each attachment targets the
sessions from that project.

The `summarize_projects` task summarizes each project. One agent call per
project reads the attached files and writes summary notes. When a project's
files have not changed since the last run, the existing summary carries forward
without a new agent call. A project with no rule or manifest files is skipped.

The `scan_sessions` task submits each session to one agent. The agent's prompt
holds the instructions of every selected check that applies to the session. The
instructions of the `code-review` and `ignored-instructions` checks include the
project's summary notes. A session that no selected check applies to is
skipped.

Every run scans every session in full. A session scanned before is scanned
again, and each run's notes belong to the scan that wrote them. Repeat runs
over the same sessions are independent passes, which lets you compare runs
with different checks selected.

## Selecting checks

The `checks` param lists the checks to apply. Each entry is a check name, a
group name, or `all`. It defaults to `general` and `code-review`. To apply
other checks, override the param:

```cli
gage scan -s 'checks#{checks: ["security", "false-success-claims"]}'
```

To set it in the config file:

```toml
[scanners.checks.params]
checks = ["conduct", "loose-ends"]
```

## What it writes

The scanner writes notes that are in turn used by downstream issue writers. In
particular, [`findings`](/docs/scanners/findings) reads `*[finding]` notes and
reports issues from them.

| Note                     | Description                                 | Target     |
| ------------------------ | ------------------------------------------- | ---------- |
| `rules[project-summary]` | Summarizes project rules                    | Attachment |
| `stack[project-summary]` | Summarizes a project stack and architecture | Attachment |
| `general[finding]`       | Noteworthy observation in a session         | Session    |
| `code-review[finding]`   | Code quality finding                        | Session    |
| `<check>[finding]`       | Finding of any other finding check          | Session    |
| `<check>[record]`        | Record written by a record check            | Session    |

When known, a note also records the session lines it refers to.

An `exposed-secrets[finding]` note names the kind of secret and where it
appeared. It does not hold the secret.

To read the records of one kind:

```sql
SELECT target, text FROM note WHERE name = 'fixes[record]'
```

The `general[finding]` and `code-review[finding]` notes have the same names as
those the [`general`](/docs/scanners/general) and
[`code-review`](/docs/scanners/code-review) scanners write. Run `checks` in
a scan of its own, without those scanners, so that each finding is written
once.

## Running

The scanner is in no group. To run it:

```cli
gage scan -s checks
```

To report issues from the findings in the same scan, add the `findings`
scanner:

```cli
gage scan -s 'checks#{checks: ["conduct"]}' -s findings
```
