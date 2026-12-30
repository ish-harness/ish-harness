# ish-server

`ish-server` is the optional local Control Plane HTTP/SSE daemon for the ISH Harness. It can serve the Control Plane API without a UI and stores runtime traces and workflow state in SQLite.

## Install

Build it from the repository root:

```bash
cargo build --release -p ish-server
```

## Run the daemon

Start the daemon with the default host and port, or configure them explicitly:

```bash
./target/release/ish-server serve --host 127.0.0.1 --port 8787 --db ./ish.db
```

The server requires `ISH_ADMIN_API_KEY` (at least 32 non-whitespace characters).

`POST /api/chat/stream` was removed in 0.2.1; use the session API under `/api/sessions`. ish-studio's chat does not work with `ish-server` 0.2.1 until Studio is updated; use Studio with 0.2.0.

The daemon serves plain HTTP. To expose it beyond the local machine, put it behind a TLS-terminating reverse proxy.

## Settings

The daemon reads these environment variables once at start:

| Variable | Default | Effect |
| --- | --- | --- |
| `ISH_ADMIN_API_KEY` | required | The admin key (at least 32 non-whitespace characters; surrounding whitespace, such as a file's trailing newline, is ignored). |
| `ISH_CORS_ORIGIN` | none | The one browser origin that gets CORS headers. |
| `ISH_ENABLE_RATE_LIMIT` | off | `1` or `true` turns on per-tenant rate limits. |
| `ISH_DEFAULT_RATE_LIMIT`, `ISH_DECISIONS_RATE_LIMIT` | 10000, 60 | Requests per tenant per minute. |
| `ISH_MAX_SESSIONS` | 64 | Sessions that may be live at once; one more is answered 503. |
| `ISH_SESSION_IDLE_SECONDS` | 1800 | Seconds before an idle session is closed (0: never). It stays stored and can be loaded again. |
| `ISH_BLOB_DIR` | none | A further folder in which `GET /api/blobs` looks for stored blobs. |
| `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY` (or `GOOGLE_API_KEY`), `TYPESAFE_API_KEY` (or `JEV_API_KEY`) | none | The server-side provider keys sessions use. |
| `ISH_ALLOW_STDIO_MCP` | off | `1` or `true` lets `POST /api/sessions` and `POST /api/sessions/{id}/load` start MCP servers with the `stdio` transport. Such a server is a command run on this host, so it is refused by default (400, `invalid_request`). It also lets `PUT /api/sessions/{id}/trust` change which folders are trusted, since the settings of a trusted folder can name programs; refused otherwise (403, `forbidden`). |
| `ISH_ALLOW_UNCONFINED` | off | `1` or `true` lets a session request turn the sandbox off or let one command run outside it. Refused otherwise (403, `forbidden`). The sandbox limits what commands can do by accident or by simple means. It was not tested against deliberate attempts to break out, so do not rely on it alone for untrusted code. |
| `ISH_ALLOW_SESSION_DELETE` | off | `1` or `true` lets `DELETE /api/sessions/{id}?stored=true` delete a stored session with its history and outputs. Refused otherwise (403, `forbidden`); closing a session is always allowed. |
| `ISH_ALLOW_PRIVATE_MCP_URLS` | off | `1` or `true` lets a session's MCP server over HTTP be at a non-public address (loopback, private, link-local, shared or reserved ranges, as the webhook sender refuses them). Off by default: a server whose URL is, or resolves to, such an address is refused (400, `invalid_request`), and a connection is made only to addresses that passed this check, each time it is made. |
| `ISH_ALLOWED_BASE_URLS` | none | Comma-separated model endpoints a request may name as `agent.base_url` (sessions) or `base_url` (`/api/chat`, `/api/decide`) while it uses a server-side provider key. Any other `base_url` with a server-side key is refused (`invalid_request`), so the key goes only to the provider's own endpoint or to one listed here. On `/api/decide` a key other than the system administrator's may name only these endpoints, whoever's provider key it sends. A trailing `/` is ignored. A blank `base_url` is the same as none. |

## Roles and limits

The admin key (tenant `default`) is the system administrator. The audit log names a key by the first 12 characters of its SHA-256 hash, as `GET /api/auth/keys` does, never by characters of the key (0.2.0 logged those). Issued keys are `developer` or `auditor`, each bound to a tenant. `POST /api/auth/keys` requires `tenant` and refuses `default`, the administrator's own (400). A key issued in `default` by 0.2.0 no longer authenticates: issue a new one for a named tenant. The server warns at start-up with the number of such keys, and `GET /api/auth/keys` lists them with `"active": false`.


| Route | System administrator | Developer | Auditor |
| --- | --- | --- | --- |
| `POST /api/decide` | yes | yes | no (403) |
| `POST /api/otel/v1/traces`, `POST /api/public/otel/v1/traces` | yes, into any trace | yes, into its tenant's traces | no (403) |
| `GET /api/audit` | every entry | no (403) | the entries of its tenant |
| `GET /api/traces`, `GET /api/traces/{id}`, `GET /api/traces/{id}/scores` | every trace | no (403) | the traces its tenant ingested (another tenant's: 404) |
| `POST /api/policy/test-mask` | yes | yes | yes |
| every other route, `/api/sessions...` and `/api/chat` included | yes | no (403) | no (403) |

A developer writes and spends and reads nothing back; an auditor reads and neither writes nor spends. A role is checked, and a route's request rate counted, before the request body is read; a route that does not exist answers a key that is not the system administrator's 403, as any other route does (404 for another method of `/api/decide` with a key that may call it).

- **OTLP ingest** stores one request in one transaction: a request is stored whole or not at all. A developer writes only into traces its tenant created and never replaces a span of another trace (such spans are counted in `spans_rejected`, the others in `spans_ingested`), and may send 600 requests a minute (429 beyond). A trace with no tenant (a run of this server, or one ingested before 0.2.1) belongs to the system administrator. Trace and span ids are one namespace for all tenants: a span rejected for an id another tenant holds is counted in `spans_rejected`, so use random ids, as OTLP does.
- **Trace limits at ingest.** A token count above 1,000,000,000 is stored as that number, a cost that is negative or not finite is dropped, and a span time before 1970 or more than 10^12 seconds after it is taken as not sent. A request carries at most 2,000 spans (413 beyond, nothing stored). A trace takes 5,000 spans, 1,000 scores and 48 levels below its root; a span beyond these is rejected (`spans_rejected`), with everything below it in the same request. A span's prompt and completion are cut to 32 KiB each, its name and its agent's name to 256 bytes, its scores to 16; a span whose attributes are over 16 KiB keeps its token counts, cost and type and loses the attributes (`attributes_truncated`); an id over 128 bytes rejects the span. A request's transaction is rolled back (503, nothing stored) once it has held the database for one second. Two requests of a tenant (429) and four in all (503) are stored or wait at once.
- **Trace limits at read.** Stored data that cannot be read is answered 500, never with a shorter list. A tenant's place among its 2 audit and trace reads is held until the answer has been written. `GET /api/traces/{id}` carries at most 5,000 spans and 8 MiB of their texts (`spans_truncated` says when spans were left out), 1,000 scores, and a `span_tree` of 48 levels (a span at the last level that has children carries `children_truncated`). A list carries the first 1,000 characters of a prompt and 500 of the output preview. For a key that is not the system administrator's: 120 trace reads and 30 audit reads a minute for a tenant (429), two reads of a tenant (429) and four of all tenants (503) at once, and five seconds for a read's queries (503). A run's `checkpoint` is shown to the system administrator only.
- **Sessions.** A create, fork or close whose client leaves is still carried out and recorded; a stop first closes the live sessions and then waits up to 5 s for such calls. A name lookup for an MCP server is given up after 5 s.
- **Database work** runs on the server's own threads: eight for reads and one for writes, which are carried out in the order they arrive. When 64 requests wait for one of them, the next is answered 503.
- **`/api/decide`** caps the caller's timing fields (absent ones are set): `timeout` 60 s, `retry_attempts` 2, `connect_timeout` 10 s, `headers_timeout` 60 s, `idle_timeout` 60 s, `retry_backoff_base` 1 s, `retry_backoff_max` 5 s; a value of the wrong type is refused (400). At most 32 calls run at once (503 beyond), at most 8 of them of one tenant (429 beyond; a call whose client left keeps its place until the provider call ends), the reply comes within 200 s (504 after), and a provider's error text is cut to 512 characters. A tenant's keys may call it 60 times a minute (`ISH_DECISIONS_RATE_LIMIT`; 429 beyond), and `POST /api/policy/test-mask` 120 times. `provider` and `model` are strings of at most 256 bytes (400 otherwise).
- **Model endpoints and headers.** `extra_headers` are refused (400) on a `/api/decide` or `/api/chat` request that uses the server's provider key. A `base_url` with the server's key, and any `base_url` on `/api/decide` from a key other than the system administrator's, must be listed in `ISH_ALLOWED_BASE_URLS` (400 otherwise). A session's turn uses the server's key only when the caller of its prompt may use it (a system administrator).
- **Connections.** HTTP/1.1, at most 256 connections at once (503 beyond). A request head must arrive within 30 s (also between requests on a kept-alive connection) and a body within 60 s (408). The control database is kept in write-ahead-log mode, so a long read does not stop writes; where the file system cannot provide that mode the server starts with a warning. A connection that takes nothing of a waiting reply for 30 s is closed. Bodies are limited to 1 MiB; `POST /api/sessions/{id}/prompt`, `POST /api/sessions/{id}/queue` and `PATCH /api/sessions/{id}/queue/{message_id}` take 8 MiB (the same as `serve_http`, so a prompt with an image part fits). A declared length over the limit is refused before the body is read.
- **Audit chain.** It is verified in full at start (a server does not start on a chain that fails) and by `GET /api/audit` (`integrity_valid`, `integrity_error`, and `integrity_checked_at`, the Unix time of the verification); each append checks the entry it links to and any entries another server wrote since. One verification runs at a time: readers that arrive while it runs wait for it and get its result. An entry's details are at most 8 KiB; larger details are replaced by `{"tenant", "details_truncated": true, "details_bytes"}`. No audited request loses its entry silently: `/api/decide` is not sent when its entry cannot be written (500), a skill is not saved or rolled back (500), and a session route that has already acted answers 500 with the outcome in `result`.
- **Session event streams.** At most 224 of the 256 connections may be event streams (`GET /api/sessions/{id}/events`, `POST /api/sessions/{id}/prompt`); one more is answered 503 and its prompt is not run, so the requests that control or close streams are still served.
- **Stopping.** Ctrl-C or `SIGTERM` (on Windows also Ctrl-Break, closing the console and system shutdown) lets open requests finish for 10 s and then closes the live sessions. When the console window closes or the system shuts down, Windows ends the process about 5 s later, so open requests get 1 s and the sessions the rest.

## Approvals and side effects

`POST /api/approvals/{id}/resolve` answers 409 when the approved run is being resumed, was already resumed, or must be reconciled first (0.2.0 answered 200). It and `POST /api/side-effects/{id}/reconcile` answer 500 when the database fails (0.2.0 answered 404 and 409). Error bodies carry `error`. The change and its audit entry are saved together, so a refused request leaves no audit entry.

## Sessions while a turn runs

`POST /api/sessions/{id}/queue` queues or steers a message, `GET`, `PATCH` and `DELETE` list, change and remove those that wait, `POST .../queue/resume` goes on with a held queue, and `POST .../questions/{request_id}` and `POST .../plans/{request_id}` answer the model. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

## Inspect the SQLite state

The database is in write-ahead-log mode, so the latest commits may be only in `<database>-wal`: a copy of the database file alone is not a backup. To back it up while the server runs, use SQLite's backup (`sqlite3 FILE '.backup COPY'`), or copy the `-wal` file with it.

| Command | Shows |
| --- | --- |
| `logs` | Recent traces: agent, status, duration and prompt |
| `inspect TRACE_ID` | The spans of one trace |
| `workflows` | Workflows with step counts and last activity |
| `inspect-workflow WORKFLOW_ID` | The steps of one workflow: status, duration and output |
| `memories` | A note that `MemoryStore` is process-local and not stored in this database |

Each command accepts `--db PATH`; the list commands also accept `--limit N`.

## Embedding

The crate is a library too. `start_control_plane(ControlPlaneConfig, Arc<dyn CoreHost>)`:

- binds the listener (port 0 picks a free port);
- opens the SQLite control state;
- serves on its own thread and Tokio runtime.

The returned `ServerHandle` reports `local_addr()`, `url()` and `uptime()`. `shutdown(timeout)` stops accepting connections, drains open ones for up to `timeout`, then closes the live sessions (at most 25 s more) before it returns.

`CoreHost` is how the server reaches the ISH core (`invoke(operation, request)` and `abi_version()`), so this crate does not depend on `ish-core`. The binary passes `StandaloneCoreHost`.

## Use it from an SDK

`ish-core` depends on this crate behind its default-on `server` feature. It exposes the server to every SDK as the `control_plane.start`, `control_plane.status` and `control_plane.stop` operations (the `ControlPlaneServer` facade), so SDK applications can run the control plane in-process without building this binary.

Built with `--no-default-features`, `ish-core` keeps those operations and fails them with code `feature_disabled`.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-server)
