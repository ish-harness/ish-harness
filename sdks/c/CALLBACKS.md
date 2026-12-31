# Completion-based host callbacks (ABI 1.105)

The classic callbacks (`ish_tool_callback` and friends) block the Rust thread
inside a host function pointer until the host returns. That forces every host
handler of one run to run one at a time and, for hosts whose handlers are
asynchronous (Node.js, Python asyncio), makes a handler that waits on another
handler deadlock. The completion mode removes the blocking function pointer.
The classic mode is unchanged and stays the contract of the Go, C# and Java
SDKs.

## How it works

1. The host registers one `ish_completion_callback`, the notify function, with
   `ish_ffi_call_with_completion_handlers`, `ish_ffi_agent_run_completion_v2` or
   `ish_ffi_agent_stream_completion_v2`.
2. When Rust needs a handler or tool it allocates an id (process-wide, from 1,
   never reused), calls `notify(id, name, args_json, user_data)` and waits on
   that id only. `name` and `args_json` are borrowed for the call; copy them.
3. `notify` returns at once. It only records or dispatches the request.
4. The host completes the id later, from any thread:
   - `ish_ffi_callback_complete(id, result_json)` is success. The text is a JSON
     text for named handlers and the tool result text for agent tools.
   - `ish_ffi_callback_fail(id, error_text)` is the handler's error (a nonzero
     status of the classic callbacks).
   - `ish_ffi_callback_cancel(id)` fails that one request with
     `operation cancelled`.
   - `ish_ffi_callback_chunk(id, text)` (ABI 1.108) streams one text chunk of a
     pending `__ish_model` request whose request JSON has `"stream": true`; call
     it before completing. A request that does not stream ignores chunks.
   - `ish_ffi_callback_reject_async(id)` (ABI 1.117) is for a blocking call
     whose handler answered with a pending awaitable (a promise, coroutine or
     unfinished future): a blocking call serves its handlers synchronously, so
     the host rejects the request instead of waiting, and Rust ends the call
     with code `async_handler_in_sync_call` and its own message. Every SDK
     applies this rule; the asynchronous form of a call awaits such handlers.
     The function may run already, so Rust also sends the request's
     `__ish_cancel` notice: keep the function's cancellation until its work ends.
   - `ish_ffi_callback_answers_later(id)` asks Rust instead of deciding in the
     host: call it when the function is asynchronous (before it starts) or
     answered with an awaitable. `0` says that the call waits for the answer.
     Any other answer says that the request is over, in a blocking call because
     Rust refused it now as `ish_ffi_callback_reject_async` does: do not start
     the function; one that runs already keeps its cancellation until it ends.
   - `ish_ffi_callback_on_loop(id, event_loop)` is for a host that serves the
     request on an event loop. The host also says which loop a thread runs
     (`ish_ffi_thread_loop(event_loop)`). When a blocking operation on that
     thread cannot end before the request is answered, Rust refuses the request
     as `ish_ffi_callback_reject_async` does and sends its `__ish_cancel`
     notice, whichever of the two came first. A nonzero answer means that the
     request is over: do not start the function. If it runs already (it returned
     a promise or a future), keep its cancellation until it ends: the request's
     `__ish_cancel` notice may still be on its way. A host that starts its
     functions on threads of its own calls it with `event_loop` 0 right before
     the start: `2` says that Rust gave the request up while the thread was
     starting.
5. Any number of requests of one call can be outstanding at once, so async
   handlers run concurrently and one handler can wait on another.

Return codes of these completion functions are safe for any id: `0` ok,
`1` the id was never issued, `2` the id already finished (completed, cancelled,
timed out or abandoned), `3` a NULL or non-UTF-8 string.

## Cancellation and timeouts

- A cancelled `IshCancellationToken` fails every pending request of the call
  with `operation cancelled` (error code `stream_cancelled`) and stops new ones.
- A deadline is `callback_timeout_ms` (request member of
  `ish_ffi_call_with_completion_handlers`, parameter of the agent entry
  points); for `server.handle_request` the payload's `options.handler_timeout_ms`
  is the default. A missed deadline fails the request with
  `HandlerTimeout: ...` (error code `handler_timeout`), and `server.handle_request`
  answers its existing `handler_timeout` response.
- When Rust abandons a pending id (cancelled or timed out) or refuses it, it calls
  `notify(0, "__ish_cancel", {"id": N, "reason": "cancelled"|"timeout"}, ...)`
  so the host can stop the work. Id 0 expects no completion. A later completion
  of the abandoned id returns `2`.

## Stream-handler failure

Stream callbacks return `void`, so Rust cannot see a failing host handler.
The host reports it on the run's token, from any thread, also after the
callback returned:

```c
ish_ffi_cancellation_token_fail(token, "on_event raised: ...");
```

This cancels the run. The call returns the error envelope with code
`stream_handler_failed` and text `StreamHandlerFailed: <message>` (the first
reported message wins) instead of a plain cancellation. It works with every
`*_cancelable` entry point, `ish_ffi_agent_stream_completion_v2` and
`ish_ffi_call_with_completion_handlers`. In completion mode a failing named
stream handler (`server.handle_request` `stream`) is simply
`ish_ffi_callback_fail`.

A failing storage request of `ish_ffi_persistence_open_connector_completion` surfaces the text passed to
`ish_ffi_callback_fail(id, text)` as the storage error message (non-JSON text is wrapped as `{"error": text}`);
a synchronous connector callback may do the same by returning a nonzero status and writing `{"error": "..."}` or
plain text through its result pointer.

## Threading rules

- `notify` may be called from the calling thread or from Rust worker threads,
  possibly concurrently. It must be thread-safe, must not block, and must not
  unwind or throw into Rust.
- The `ish_ffi_callback_*` functions may be called from any thread, including
  from inside `notify`, and concurrently.
- The call itself (`ish_ffi_call_with_completion_handlers`, ...) blocks its
  thread until the operation finishes, so run it on a thread that does not
  need to serve the completions (a worker thread or an async native call).
- `user_data`, `notify` and the token must stay valid until the call returns.
  Request ids stay valid only until their request finishes. Rust never calls
  `notify` of a call that returned (not even `__ish_cancel` for a request a
  detached Rust thread abandons afterwards); a persistence connector's `notify`
  stays in use until `__ish_storage_closed`.
- A persistence connector gets one request `__ish_storage_close` when its store
  closes, unless its open options say `"close_function": false` (the host has
  nothing to do at the close; Rust then sends only `__ish_storage_closed`). Answer it like any other request (`null` when the close succeeded, or
  the failure). Only a `handle.close` that dropped the last reference waits for
  the answer, at most `callback_timeout_ms` where that is set, and reports the
  failure. A `handle.release`, or a released object that held the store, returns
  at once: the request comes from a thread of Rust's own, a failure is only
  logged, and it can arrive after the call that dropped the store returned.
- Rust threads outlive every call (the shared runtime, the WASI epoch ticker),
  so libish_core pins itself in memory on the first `ish_ffi_abi_version` or
  `ish_ffi_call`: a host that unloads it (koffi does at every Node.js exit and
  worker termination) cannot unmap code those threads still run.

## Host patterns

Node with koffi: run the blocking call as an async native call and complete
from the JS event loop.

```js
const Notify = koffi.proto('void ish_completion_callback(uint64 id, str name, str args, void *ud)');
const notify = koffi.register((id, name, args) => {
  if (id === 0n) return;                       // __ish_cancel notice
  Promise.resolve(handlers[name](JSON.parse(args))).then(
    (r) => lib.ish_ffi_callback_complete(id, JSON.stringify(r)),
    (e) => lib.ish_ffi_callback_fail(id, String(e)));
}, koffi.pointer(Notify));
const out = await call.async(request, notify, null, null);   // ish_ffi_call_with_completion_handlers
```

This pattern is for the main thread and for calls that end before their environment does. A koffi
callback that a Rust thread calls while a Node worker ends, or is terminated, crashes the process:
Node unloads koffi under that thread. The TypeScript SDK therefore gives Rust no JavaScript callback.
It loads the library as a Node-API module too (`process.dlopen`, cargo feature `node-api`) and routes
its sessions to a pump: `module.exports.notify` is the `notify` its sessions name, and
`module.exports.watch(pump, wake)` has the event loop call `wake()` when the pump holds something for
`ish_ffi_pump_next(0, pump)`. Node ends the wake-up with the environment, Rust then releases the pump,
and the requests nobody can answer any more fail.

Python with ctypes: run the call in an executor thread; complete from asyncio.

```python
NOTIFY = ctypes.CFUNCTYPE(None, ctypes.c_uint64, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p)
@NOTIFY
def notify(id, name, args, _):
    if id:
        asyncio.run_coroutine_threadsafe(run(id, name.decode(), args.decode()), loop)
# in run(): lib.ish_ffi_callback_complete(id, json.dumps(r).encode()) or ish_ffi_callback_fail
out = await loop.run_in_executor(None, lib.ish_ffi_call_with_completion_handlers,
                                 request, notify, None, None)
```

Keep the registered callback object alive until the call returns.
