# Sessions that are kept

What a client can do with a session beside its turns: name it, read its history, copy it, shorten it, follow its
background jobs, search all of them and delete one. Every form does the same thing in the Rust core; the SDK names are
Python's, the other five spell them in their own style (`job_output`, `jobOutput`, `JobOutput`, ...).
All operations and events of a session are in the [UI contract](ui-contract.md).

| | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Name it | `session.set_title(title)` | `PUT /api/sessions/{id}/title` | `session/set_title` |
| A page of its history | `session.history(before=, limit=)` | `GET /api/sessions/{id}/history` | `_ish/session/history` |
| Copy it | `session.fork(checkpoint_id=)` | `POST /api/sessions/{id}/fork` | `_ish/session/fork` |
| Shorten the conversation | `session.compact(instructions=)` | `POST /api/sessions/{id}/compact` | `_ish/session/compact` |
| Its background jobs | `session.jobs()` | `GET /api/sessions/{id}/jobs` | `_ish/session/jobs/list` |
| A job's output | `session.job_output(job_id, position=, max_bytes=)` | `GET /api/sessions/{id}/jobs/{job_id}/output` | `_ish/session/jobs/output` |
| End a job | `session.end_job(job_id)` | `DELETE /api/sessions/{id}/jobs/{job_id}` | `_ish/session/jobs/end` |
| Search | `agent.search_sessions(query, cwd=, since_ms=, until_ms=, limit=, cursor=)` | `POST /api/sessions/search` | `_ish/session/search` |
| Go on without a replay | `agent.load_session(id)` | `POST /api/sessions/{id}/load` | `session/resume` |
| Delete it | `agent.delete_session(id)` | `DELETE /api/sessions/{id}?stored=true` | `session/delete` |

The members of an ACP extension request are `sessionId` and those of the HTTP body, path and query. A session of
another agent in the same store is not found by any of them (`session_not_found`). In the examples `$URL` is the
server's address, and a server with a token also wants `-H "Authorization: Bearer $TOKEN"`.

A session is loaded by an agent whose tools work where the session's did: on this machine, in a container, or in a sandbox
the application supplies. Another agent is refused with `conflict` (`details.reason` is `sandbox`), whatever `sandbox` the
load names, and nothing stored changes: load it with an agent of the first kind, or start a new session. It makes no
difference whether the sandbox is one for each session or one for all. A container with the network and one without are the
same kind: the session then has the network when its present agent gives it, and not otherwise. ish tells the kinds apart, not two sandboxes of one
kind: whether a sandbox of the application is still the same one is the application's to know, and a container that is not
there any more says so with `sandbox_gone` at the first call.

## Title

The first prompt that says something gives the session its title, on one line and without secrets; a command such as
`/compact` gives none. `set_title` replaces it, and no later prompt changes a title you gave. It has 1 to 200
characters. Each change is a `session_info_changed` event with its `title_source` (`auto` or `user`), and ACP's
`session_info_update`. A session that is not open can be named too.

```python
session.set_title("Fix the login page")
```

```bash
curl -X PUT $URL/api/sessions/$ID/title -H 'Content-Type: application/json' -d '{"title": "Fix the login page"}'
```

```json
{"jsonrpc": "2.0", "id": 1, "method": "session/set_title", "params": {"sessionId": "ID", "title": "Fix the login page"}}
```

## History, a page at a time

`history` answers the newest events, oldest first, 200 unless `limit` asks for up to 1,000. For the page before it, ask
again with `before` set to `first_sequence`, as long as `has_more` is true. A page of large events can be shorter than
the limit. With ACP a client that reconnects sends `session/resume`, which replays nothing, and reads as much history as
it wants to show; `session/load` replays all of it.

```python
page = session.history(limit=50)
older = session.history(limit=50, before=page.first_sequence)
```

```bash
curl "$URL/api/sessions/$ID/history?limit=50&before=1200"
```

```json
{"jsonrpc": "2.0", "id": 2, "method": "_ish/session/history", "params": {"sessionId": "ID", "limit": 50, "before": 1200}}
```

## Copies

`fork` makes a new session with the same conversation, mode, options, permission rules and folders. With a
`checkpoint_id` the copy ends before the prompt of that checkpoint. The files of the project stay as they are. Waiting
messages, the cost so far and running jobs stay with the source; a job that ended can still be read in the copy. A turn
that runs, or a compaction, is not copied and goes on.

The copy holds what the source had when the call began. A long log is copied in short pieces, so other
sessions go on working meanwhile; the new session appears only when all of it is there.

In an SDK the copy is open when `fork` returns. Over HTTP and ACP it is only stored, and the answer has its
`session_id`: load it before the first prompt, with `POST /api/sessions/{id}/load`, `session/load` or `session/resume`.

```python
copy = session.fork()
```

```bash
curl -X POST $URL/api/sessions/$ID/fork -H 'Content-Type: application/json' -d '{}'
```

```json
{"jsonrpc": "2.0", "id": 3, "method": "_ish/session/fork", "params": {"sessionId": "ID"}}
```

## Compact now

`compact` has the model sum up the older part of the conversation, as ish does by itself near the context limit.
`instructions` (at most 4,000 characters) say what to keep. It is refused with `turn_running` while a turn runs, and with
`unavailable` (reason `nothing_to_compact`) when the conversation is short enough as it is. The answer has the messages
and the context before and after; what it cost counts in the session's usage. `cancel` ends it, and the conversation
then stays as it was.

```python
session.compact(instructions="Keep the names of the changed files")
```

```bash
curl -X POST $URL/api/sessions/$ID/compact -H 'Content-Type: application/json' \
  -d '{"instructions": "Keep the names of the changed files"}'
```

```json
{"jsonrpc": "2.0", "id": 4, "method": "_ish/session/compact",
 "params": {"sessionId": "ID", "instructions": "Keep the names of the changed files"}}
```

## Background jobs

`job_output` reads from a `position` in bytes; a negative one counts from the end. Go on with `next_position` until
`end` is true: the job has ended and everything was read. `first_available` is above 0 when the beginning of a long
output was dropped. An answer has at most `max_bytes` (64 KiB unless given, 1 KiB to 1 MiB). Secrets are masked, and a
line that is still being written is held back until it is complete. The job's log file itself holds what the job printed
until it ends; then it is masked too. A stored output file is masked with what was known when it was written and again
when its session is next opened; a secret configured later is not removed from the raw files of sessions that are never
opened (delete them, or open them).

```python
part = session.job_output("j1", position=0)
while not part.end:
    time.sleep(1)
    part = session.job_output("j1", position=part.next_position)
```

```bash
curl "$URL/api/sessions/$ID/jobs/j1/output?position=0"
```

```json
{"jsonrpc": "2.0", "id": 5, "method": "_ish/session/jobs/output",
 "params": {"sessionId": "ID", "job_id": "j1", "position": 0}}
```

## Search

The titles, prompts and replies of the agent's stored sessions are searched, in any letter case; all words of the query
must be in the same text. Tool calls, reasoning and what a restore took back are not searched. `cwd` limits it to a
folder and those below it, `since_ms` and `until_ms` to when the text was written. A result names the session and its
best matches, each with the `sequence` of its event and a `snippet`, whose `matches` are `[start, end]` offsets in
characters (Unicode scalar values). Go on with `next_cursor`. `indexing` says that older sessions are still being
added, `truncated` that the search stopped at its time limit.

The best match comes first, then the newest, and the pages go through them in that order: titles, then prompts, then
replies. A session found by its title can therefore come again on a later page, with a prompt or a reply; a client that
lists sessions joins the pages by `session_id`.

```python
found = agent.search_sessions("login page", cwd="/work/shop")
```

```bash
curl -X POST $URL/api/sessions/search -H 'Content-Type: application/json' \
  -d '{"query": "login page", "cwd": "/work/shop"}'
```

```json
{"jsonrpc": "2.0", "id": 6, "method": "_ish/session/search", "params": {"query": "login page", "cwd": "/work/shop"}}
```

## Delete

A delete closes the session, ends its jobs and removes its history, its outputs and its place in the search. Over HTTP
it is refused (`forbidden`) unless the server allows it: `allow_session_delete` of `Agent.serve_http`, or
`ISH_ALLOW_SESSION_DELETE=1` for `ish-server`. Without `?stored=true` the request only closes the session.
`jobs_not_ended` names the jobs that could not be ended, and `warnings` what could not be removed.

A close takes 18 seconds at most, however many sessions close together. A turn that does not end on its cancel has 12
of them; then background jobs and MCP servers are ended at the same time, and the last writes keep a share of their
own. What the close did not wait for is a `warning` event (`cleanup_incomplete`) and, over HTTP, in `warnings` of the
answer. A restore of files is never cut short: the answer then says that the close goes on.

```python
agent.delete_session(session_id)
```

```bash
curl -X DELETE "$URL/api/sessions/$ID?stored=true"
```

```json
{"jsonrpc": "2.0", "id": 7, "method": "session/delete", "params": {"sessionId": "ID"}}
```
