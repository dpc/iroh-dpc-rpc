# Security and reliability

`iroh-dpc-rpc` is an in-process library, not a standalone service or security
boundary. Applications select the endpoint, protocol identifier, handlers,
admission policy, authorization rules, deadlines, and deployment model.

## Trust boundaries

Iroh authenticates the remote endpoint identity exposed as a `PublicKey`. That
authentication does **not** authorize an RPC or validate application data.
Applications must authorize peers and individual operations. RPC IDs and all
ordinary message lengths and bytes are peer-controlled.

`DpcRpc` handlers receive cloned application state and stream halves, but not
the connection's remote `PublicKey` or a per-connection context. Perform
identity-based admission or authorization outside or in a wrapper around
`DpcRpc`, or authenticate and authorize identity claims carried in the
application protocol. Do not assume the handler arguments identify the peer.

Registering any hello handler puts every connection into a serial hello phase.
The phase accepts only hello IDs, in application-defined order, until a handler
returns `Promote`. Unknown IDs, ID-read failures, handler failures,
`Disconnect`, and the total hello deadline close the connection. The deadline
covers stream acceptance, ID reads, and handler execution. Applications define
and authenticate the hello exchange and must not open ordinary streams until
they receive application-level confirmation of promotion.

## Resource bounds and lifecycle

Ordinary raw and bincode frames have a 16 MiB encoded-size ceiling. Receivers
check the peer's `u32` length before allocating; bounded bincode encoding stops
once output crosses the ceiling. Decoding can still allocate within bincode's
configured 16 MiB allocation limit, so schemas should also bound collection
counts and semantic complexity.

An oversized ordinary frame is rejected after consuming its length prefix but
before consuming its payload. No read failure guarantees framing
resynchronization; abandon that RPC stream rather than attempting another
message read.

Ordinary handler concurrency is bounded per connection (64 by default).
Shutdown cancels accepted connections and their handler tasks and waits for
them to drain. Handler futures must be cancellation-safe because shutdown and
hello timeout can drop them at any await point. The library supplies no
aggregate connection admission limit: deployments must bound accepted
connections and authorize peers to prevent many connections from multiplying
per-connection limits.

The library supplies no per-request deadline, retry policy, idempotency rule,
or error frame. Callers and handlers must add deadlines and define retry and
close behavior appropriate to each operation.

## Protocol and infrastructure

Peers must agree on RPC IDs, hello sequencing, message order, codecs, bincode
data models and configuration, and handler-specific errors. Changes to these
are wire-protocol compatibility changes; there is no built-in negotiation.

Endpoint discovery and relay behavior depend on the application's iroh setup.
In particular, N0 presets can depend on external Number 0 DNS and relay
infrastructure. Include those dependencies in availability and privacy threat
models.

## BAO feature

BAO transfer metadata is out of band: the application must communicate and
authenticate both the `u32` payload length and BLAKE3 root. The current helpers
accept lengths through `u32::MAX`; the receiver preallocates for the declared
length and materializes the full verified payload, while the sender requires a
complete slice and builds an in-memory outboard. Consequently, untrusted
metadata can request very large allocations even though ordinary frames are
bounded. Authorize and cap lengths before calling the helper, and abandon the
stream after a receive failure.

Revisit the convenience API in favor of bounded streaming before using BAO for
payload sizes or adversarial workloads where full materialization is not an
acceptable memory bound.
