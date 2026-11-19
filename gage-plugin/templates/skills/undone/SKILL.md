---
description: |
  Find what recent sessions left undone. Use whenever the user asks for loose
  ends, loose threads, unfinished or abandoned work, open questions, pending
  decisions, what they were in the middle of, or what to pick back up, over
  the last few days of sessions. Reads how each recent session ended, checks
  each candidate against the current state of the work, and reports what is
  still open with the session to resume.
argument-hint: "[DAYS] [focus]"
---

A session that ends is not always finished. It may have stopped on a question
nobody answered, on work that was never committed, on a follow-up that was
promised and not done, or on an idea the user meant to come back to. The
session record holds all of these. Your task is to read how the recent sessions
ended, find what was left undone, confirm that each item is still undone, and
report it.

`{{ invoke }}gage:undone [DAYS] [focus]` covers the sessions active in the last
`DAYS` days, 3 when none is given. A focus, when given, narrows the report to
that project or topic.

## Sources

Every query goes through the `{{ tool }}query` tool. Read each of these sources
and treat their sessions as one set:

- The native {{ agent }} sessions on this machine: the `native` parameter set to
  `{{ source }}`.
- Each further session source the project instructions or the user names, such
  as a remote of the store (`stored_remote`), read with the same queries.

A session can appear in more than one source. Its stored `origin` ends in its
native id; count it once and read the copy with the later last message.

## Procedure

1. List the sessions in the window, from each source:

   ```sql
   WITH t AS (
     SELECT session_id, max(timestamp) AS last_ts, count(*) AS texts
     FROM message
     WHERE subtype = 'text' AND type IN ('user', 'assistant')
     GROUP BY session_id
   )
   SELECT s.id, s.id_prefix, s.title, s.project, t.last_ts, t.texts
   FROM t JOIN session s ON s.id = t.session_id
   WHERE t.last_ts >= now() - interval '<DAYS> days'
   ORDER BY t.last_ts DESC;
   ```

   Take the time of the last message as when a session ended. `modified` on a
   native session is the file's modification time and moves when files are
   copied. Set aside this session, and sessions that are not the user's
   conversations: sub-agent and scanner runs, and sessions of one or two
   messages with nothing asked of them.

2. Read how each session ended. This returns the last three conversation
   messages of every session in the window, long ones cut to their head and
   tail:

   ```sql
   WITH t AS (
     SELECT session_id, line, type, text,
            row_number() OVER (PARTITION BY session_id ORDER BY line DESC) AS rn,
            max(timestamp) OVER (PARTITION BY session_id) AS last_ts
     FROM message
     WHERE subtype = 'text' AND type IN ('user', 'assistant')
   )
   SELECT s.id_prefix, substr(s.title, 1, 50) AS title, t.last_ts, t.line, t.type,
          CASE WHEN length(t.text) > 900
               THEN substr(t.text, 1, 300) || ' […] ' || substr(t.text, length(t.text) - 600)
               ELSE t.text END AS text
   FROM t JOIN session s ON s.id = t.session_id
   WHERE t.rn <= 3 AND t.last_ts >= now() - interval '<DAYS> days'
   ORDER BY t.last_ts DESC, t.line;
   ```

   Read every page of the result. The end of the last assistant message is
   where most loose ends show: a question, a "shall I", a list of what was not
   done.

3. Pick the candidates. A session is a candidate when its ending shows any of
   these:

   - **An unanswered question.** The assistant asked for a decision or an
     approval and no reply followed.
   - **Unlanded work.** Changes left uncommitted, a branch not pushed or not
     merged, a file written outside any repository, a draft not sent.
   - **An interrupted task.** The last message is an interruption, an error,
     or a progress note with no result after it.
   - **A stated remainder.** The assistant listed what it did not do, did not
     verify, or left for later.
   - **A deferred intent.** The user said they would come back to something,
     or asked for something that the session never took up.
   - **Something left running.** A server, a background job, a worktree, or a
     scheduled task the session started and did not stop.

   A session that answered a question and ended is finished, and so is one
   whose last word from the user closed the matter. Open questions the
   assistant added to pad an answer are not loose ends unless the user's goal
   depends on them.

   Where three messages do not settle whether a session is a candidate, or
   what exactly is open, read further back in that session:

   ```sql
   SELECT line, type, substr(text, 1, 1500) AS text
   FROM message
   WHERE session_id = '<id>' AND subtype = 'text' AND type IN ('user', 'assistant')
   ORDER BY line DESC LIMIT 12;
   ```

   A long session can hold loose ends from before its ending. For a session
   with many messages, also scan the user's own prompts for intents that were
   dropped:

   ```sql
   SELECT line, substr(text, 1, 300) AS text
   FROM message
   WHERE session_id = '<id>' AND type = 'user' AND subtype = 'text'
   ORDER BY line;
   ```

4. Check that each candidate is still open. The record says how a session
   ended, not how things stand now. Before reporting an item, look for what
   would have closed it:

   - **A later session.** Search the sources for the topic and see whether a
     session after this one took it up:

     ```sql
     SELECT session_id, line, type, snippet
     FROM message_text('<terms>')
     WHERE subtype = 'text' LIMIT 20;
     ```

     A later session that resumed the work and finished it closes the item. One
     that resumed and stopped moves the loose end to that session.
   - **The work itself.** For code and files, check the state directly: whether
     the branch exists, is pushed, or is merged; whether the file is there and
     committed; whether the process is still running.
   - **A tracked issue.** An open Gage issue that covers the item means the
     work is deferred on purpose. Query the main store, with no source
     parameter:

     ```sql
     SELECT id_prefix, title, status, modified FROM issue
     WHERE status = 'open' ORDER BY modified DESC;
     ```

   Drop an item that is closed. Keep an item you could not check, and say that
   it is unchecked. These checks only read; change nothing while running this
   skill.

5. Report. Start with one line giving the window, the sources read, and how
   many sessions were covered. Then list the loose ends, the ones that block
   other work or risk being lost first: uncommitted work and files outside any
   repository come before open questions, and open questions before ideas.
   For each item give:

   - what is undone, in a sentence that reads without the session open
   - the session: its title, `id_prefix`, source, and the date it ended
   - what the next step is, and the decision it waits on if there is one
   - what you checked, and the Gage issue that tracks it if one does

   Put items already tracked by an open issue in their own short list at the
   end. Do not list the sessions that ended cleanly. Where one piece of work
   runs across several sessions, report it once, under the latest.

   Close by asking which items the user wants to pick up now, defer, or drop.
   Create an issue for an item only when the user asks to defer it, and do
   not act on any item until the user chooses it.
