# dpc's Iroh Rpc

This is a simple RPC library for Iroh.

Read [Security and reliability](./SECURITY.md) before deploying it against
untrusted peers.

How it works:

* Every rpc call is its own stream.
* `DpcRpc::builder(state)` clones shared state into every handler.
  `DpcRpc::builder_per_connection(app_state, factory)` instead calls `factory`
  exactly once for each admitted connection and clones that connection-local
  context into every hello and ordinary handler on it. The factory receives the
  accepted `iroh::endpoint::Connection` and authenticated `EndpointId`; retaining
  that connection lets handlers make reverse calls through the existing
  `RpcExt` or `RpcExtBincode` methods on the same transport connection.
  The synchronous factory runs on the router task, counts against the hello
  deadline, and cannot be cancelled; it must be fast, nonblocking, and
  nonpanicking. Shutdown waits for an entered factory to return.
* Registering any `handler_hello` activates a serial hello-negotiation phase on
  every connection. While it is active, only hello handlers can run:
  `Continue` accepts the next hello stream, `Promote` enters ordinary concurrent
  dispatch, and `Disconnect` closes the connection. An unknown hello ID, an ID
  read failure, or a hello-handler error also closes the connection; EOF or
  remote close ends negotiation. Ordinary handlers cannot run before
  `Promote`.
* Clients must issue hello RPCs serially and wait for application-level
  confirmation from the promoting hello handler before opening ordinary or
  concurrent RPCs. An early ordinary RPC cannot run before promotion and, if
  accepted as the next hello stream, its unknown ID disconnects the connection.
  There is no framework ACK protocol:
  each handler owns its stream, reply, and stream finishing, and its outcome
  takes effect only after it returns. A `Disconnect` may preempt buffered reply
  delivery.
* The complete hello phase has a 10-second deadline by default, measured from
  server acceptance across stream waits and all hello handler calls. Configure
  it with `DpcRpc::builder(...).hello_negotiation_timeout(...)`. Expiry drops
  the active handler, closes the connection, and never promotes it. Router
  shutdown likewise cancels an active hello phase and closes the connection.
  The setting has no effect when no hello handler is registered.
* Each connection runs at most 64 ordinary request handlers concurrently by
  default. Configure the nonzero per-connection limit with
  `DpcRpc::builder(...).max_concurrent_requests_per_connection(...)`; streams
  above the limit remain subject to iroh's transport backpressure.
  This is a fairness bound, not a global admission limit: applications exposed
  to untrusted peers must separately limit accepted connections or authorize
  peers. Hello phases are serial per connection but are not globally bounded.
* Router shutdown cancels blocked hello and ordinary handlers and waits for
  their tasks to terminate. It explicitly closes accepted connections and drops
  the library-owned per-connection context after handler drain but before
  shutdown returns. Ordinary-handler errors and panics are logged instead of
  being silently detached. Handler futures must be cancellation-safe: shutdown
  can drop them at any await point. Application-retained context clones and
  application-spawned tasks can outlive library shutdown.
* Each stream starts with an unsigned big-endian `u16` rpc id.
* After that both sides can send one or more messages. Ordinary raw and
  `bincode` messages use an exact four-byte, big-endian `u32` length prefix and
  accept payloads through 16 MiB. Receivers reject larger lengths before
  allocating, and senders reject larger payloads before writing.
* BAO transfers are exempt from the ordinary 16 MiB cap and intended for large
  payloads, but they are not ordinary framed messages. The application must
  convey and authenticate the `(u32 length, BLAKE3 root)` metadata out of band.
  The current convenience receiver accepts lengths through `u32::MAX`,
  preallocates for that length, and materializes the full verified payload.
  The sender takes a complete slice and builds an in-memory outboard. Both
  methods return encoding, verification, or transport failures; partial
  verification does not make them streaming APIs. A receive failure can leave
  unread unframed bytes, so callers must abandon that RPC stream rather than
  attempt another read.

Support:

* `bincode`-encoded messages
* `bao-tree`-encoded transfers with authenticated whole-payload verification

Not exactly rocket science.

TODO:

* `cbor` encoding
* configurable msg size limits

See [Echo Example](./examples/echo.rs). It shares only an endpoint ID, which
the N0 preset resolves through Number 0's external DNS and relay infrastructure.

## AI usage disclosure

[I use LLMs when working on my projects.](https://dpc.pw/posts/he-went-to-the-slop-side/)
