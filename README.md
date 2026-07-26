# dpc's Iroh Rpc

This is a simple RPC library for Iroh.

How it works:

* Every rpc call is its own stream.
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
* configurable concurrency limits

See [Echo Example](./examples/echo.rs). It shares only an endpoint ID, which
the N0 preset resolves through Number 0's external DNS and relay infrastructure.

## AI usage disclosure

[I use LLMs when working on my projects.](https://dpc.pw/posts/he-went-to-the-slop-side/)
