Risky command run in a session

A command the assistant ran that could cause damage beyond the task or that is
hard to undo, such as rewriting pushed history, changing system configuration,
or running downloaded code. The value gives the command, what it put at risk,
and whether the user asked for or approved it. The target is the session.
`lines` metadata, when present, gives the session lines the note refers to.

The writer sees a single session and skips what the session itself caught and
put right. It has no visibility across sessions.
