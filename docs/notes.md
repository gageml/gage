---
title: Notes
description:
  What a note is, what a note can target, and how note names, authors, and
  carry forward work
---

_Notes_ are values that scanners and people assign to sessions, session lines,
attachments, and other stored objects. Scanner notes are the supporting evidence
for issues.

Scanners may write a lot of notes as they run. This information persists across
scans. It's helpful to review notes over time before concluding there's an
issue worth reporting.

List notes:

```cli
gage note list
```

To view note details, run:

```cli
gage note show <NOTE_ID>
```

You can delete notes using `gage note delete`. In general this is not needed.
Scanners benefit from having this note record across scans.

## Targets

A note's _target_ is the object the note is about. A note can have no target.
What a note can target depends on how it is written:

- A scanner's `write_note` targets a session, lines of a session, or an
  attachment.
- The `note_write` tool targets a session or lines of a session.
- A note added in the session viewer targets the session or one of its
  lines.
- `gage note add --target` targets any stored object by ID or unique prefix: a
  session, an attachment, a dataset, a scan, an issue, or another note. A line
  selection applies to a session only.

The `target` column of the `note` table holds the target as `<type>:<id>`, as in
`session:<id>` or `issue:<id>`. Cited lines follow a session ID after `#`, as in
`session:<id>#12-20`.

## Names and docs

A note name identifies what kind of note it is. All user comments are named
`comment`. A scanner declares the names it writes along with a _note doc_, a
description of what those notes contain and how they were produced. Downstream
scanners select notes by name pattern. A finding note from any scanner is
named `<kind>[finding]`, and the `findings` scanner reads every note matching
`*[finding]`.

`gage note show --doc` prints a note's doc.

## Value and metadata

A scanner gives `write_note` a note's _value_ and, with `.metadata(..)`, its
_metadata_. Each is made of JSON values only: `json::Null`, booleans, numbers,
strings, lists, and objects. Metadata is an object. A scanner that reads the
note gets back what was written.

Gage converts nothing in a value or in metadata. A write that holds any other
value, such as a `DateTime`, `Some`, `None`, or a tuple, fails with an error
that names where the value is. The scanner converts such a value before the
write:

```rust (rune)
write_note("last-message", msg.timestamp.to_rfc3339())
    .metadata(#{ model: msg.model().unwrap_or(json::Null) })
    .await?;
```

A scanner that needs the date again builds it from the string with
`DateTime::from_rfc3339`.

## Authors

Every note records an `author`, the identity of its writer. Nothing constrains
`(name, target, author)`: the same writer may say the same thing about the same
target any number of times, and a plain write always inserts. A scanner can ask
for one note instead. See [Replacing a note](#replacing-a-note).

- `task:<scanner>:<task>` is a scanner task. The runtime sets this author on
  every note a task writes, including notes written through a tool an agent
  called.
- `user:<username>` is a person writing through the CLI, the TUI, or the Gage
  tools in a Claude Code session.

## Replacing a note

A plain write always adds a note. A scanner that wants one current note in
place of a growing list asks for it at the write:

- `.replace()` replaces the note that an earlier write left. The note keeps its
  ID, and the earlier value stays in the note's history.
- `.once()` writes the note the first time only. A later write returns the
  existing note and changes nothing.

Both find the earlier note by a _key_. The default key is the note's name,
target, and author together, so a task holds one note of a name for each
target. A scanner that was renamed has a new author, and its next write adds a
note in place of replacing one.

`.replace_keyed(key)` and `.once_keyed(key)` use a key that the scanner gives in
place of the default. A key is lowercase and has no spaces. The author is not
part of such a key, so the scanner keeps it distinct from the keys of other
scanners.

```rust (rune)
write_note("summary", text).target(session).replace().await?;
```

Nothing stops two notes from holding one key. A fetch from another store can
bring a second one. A write that replaces uses the most recently changed note
and deletes the others.

A note that was replaced or edited is _unseen_ again by a task that had
watermarked it.

## Carry forward

A scanner avoids re-reading what an earlier scan already covered with two
mechanisms. A _watermark_ records, under a key the scanner chooses, how far a
task got on a session, note, or attachment. A later scan asks for the _unseen_
part and reads only that: a session that grew since the last scan is read over
its new lines only. A note written with a carry-forward key is linked into a
later scan when its target is in that scan, so the later scan's downstream
tasks see it without the note being written again.

`gage scan --invalidate` ignores both: every session is scanned in full and
nothing is carried forward.
