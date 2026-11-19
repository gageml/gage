Failed command worth acting on

A tool call or command that failed in a session and points to something the user
can fix, such as a missing tool, a wrong documented command, or a failure the
assistant carried on past. The value gives the command, the error, and what the
failure points to. Failures with one cause are one note. The target is the
session. `lines` metadata, when present, gives the session lines the note refers
to.

The writer sees a single session and skips what the session itself caught and
put right. It has no visibility across sessions.
