# Security and reliability

`iroh-dpc-rpc` is an in-process library, not a standalone service or security
boundary. Applications select the endpoint, protocol identifier, handlers,
admission policy, authorization rules, deadlines, and deployment model.

## Trust boundaries

Iroh authenticates the remote endpoint identity exposed as an `EndpointId`. That
authentication does **not** authorize an RPC or validate application data.
Applications must authorize peers and individual operations. RPC IDs and all
ordinary message lengths and bytes are peer-controlled.

The shared `DpcRpc::builder` does not expose connection identity.
`DpcRpc::builder_per_connection` supplies an application factory with a clone
of the exact accepted connection and its authenticated Iroh `EndpointId`, then
clones the returned context into handlers on that connection. The endpoint
identity identifies the transport peer only. Applications still own credential
verification, authenticated session state, generation and replacement policy,
stale-request rejection, and authorization of every ordinary and reverse
operation. If stale work must not cause side effects, couple the application's
generation check to the protected mutation or transaction.

Connection contexts often contain credentials or other secrets. Do not derive
or emit `Debug` output that exposes them, and do not include them in logs or
errors. Existing `RpcExt` APIs can open reverse RPC streams on the stored
connection; applications own reverse-call deadlines, retries, cancellation, and
task tracking.

The per-connection factory runs synchronously on the router task after lifecycle
admission. It cannot be preempted, counts against the hello deadline, and delays
shutdown once entered. Keep it fast, nonblocking, and nonpanicking; move I/O and
other fallible or asynchronous work into hello handlers.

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
them to drain. It explicitly closes each connection, then drops its own
connection-context anchor after handler drain and before shutdown returns.
Handler futures must be cancellation-safe because shutdown and hello timeout can
drop them at any await point. A context clone intentionally retained by
application code can outlive shutdown, so use weak references in registries when
final context-root destruction must track connection teardown. The library
does not manage application-spawned tasks. The library supplies no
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
Zero-length BAO transfers carry no bytes, but the receiver still checks the
expected empty-data BLAKE3 root before returning an empty payload.

Revisit the convenience API in favor of bounded streaming before using BAO for
payload sizes or adversarial workloads where full materialization is not an
acceptable memory bound.
