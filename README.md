# dpc's Iroh Rpc

This is a simple RPC library for Iroh.

How it works:

* Every rpc call is its own stream.
* Each connection runs at most 64 ordinary request handlers concurrently by
  default. Configure the nonzero per-connection limit with
  `DpcRpc::builder(...).max_concurrent_requests_per_connection(...)`; streams
  above the limit remain subject to iroh's transport backpressure.
  This is a fairness bound, not a global admission limit: applications exposed
  to untrusted peers must separately limit accepted connections or authorize
  peers. Hello handlers run serially per connection but are not globally
  bounded.
* Router shutdown cancels blocked hello and ordinary handlers and waits for
  their tasks to terminate. Ordinary-handler errors and panics are logged
  instead of being silently detached. Handler futures must be cancellation-safe:
  shutdown can drop them at any await point.
* Each stream starts with a `u16` rpc id.
* After that both sides can send one or more messages. Ordinary raw and
  `bincode` messages use an exact four-byte, big-endian `u32` length prefix and
  accept payloads through 16 MiB. Receivers reject larger lengths before
  allocating, and senders reject larger payloads before writing.
* BAO transfers are exempt from the ordinary 16 MiB cap and intended for large
  payloads. The current convenience API accepts lengths through `u32::MAX`;
  callers convey the length and authenticated BLAKE3 root out of band, and
  decoding verifies the received bytes against them.

Support:

* `bincode`-encoded messages
* `bao-tree`-encoded messages (for incremental verification)

Not exactly rocket science.

TODO:

* `cbor` encoding
* configurable msg size limits

See [Echo Example](./examples/echo.rs). It shares only an endpoint ID, which
the N0 preset resolves through Number 0's external DNS and relay infrastructure.

## AI usage disclosure

[I use LLMs when working on my projects.](https://dpc.pw/posts/he-went-to-the-slop-side/)
