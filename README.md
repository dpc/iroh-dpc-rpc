# dpc's Iroh Rpc

This is a simple RPC library for Iroh.

How it works:

* Every rpc call is its own stream.
* Each stream starts with a `u16` rpc id.
* After that both sides can send one or more length-prefixed messages,
  that might encode payloads they expect.

Support:

* `bincode`-encoded messages
* `bao-tree`-encoded messages (for incremental verification)

Not exactly rocket science.

TODO:

* `cbor` encoding
* configurable msg size limits
* configurable concurrency limits

See [Echo Example](./examples/echo.rs). It shares only an endpoint ID, which
the N0 preset resolves through Number 0's external DNS and relay infrastructure.

## AI usage disclosure

[I use LLMs when working on my projects.](https://dpc.pw/posts/he-went-to-the-slop-side/)
