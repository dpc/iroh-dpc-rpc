# iroh-dpc-rpc

Typed RPC dispatch over bidirectional [iroh] streams. Each call gets its own
bidirectional stream and starts with a big-endian `u16` RPC ID.

> **Release status:** The API is in its initial `0.1.x` release series. Wire protocols
> are application-defined and are not automatically version-negotiated.

Read [Security and reliability](./SECURITY.md) before deploying against
untrusted peers.

## Radicle note

This project uses [Radicle][radicle] as its primary distributed code
collaboration platform. GitHub is only a read-only mirror. The repository has
RID `rad:z6mGakj4BEGBzMNutxC8vWViztYj` and its [canonical Radicle site][project-radicle]
is recorded, but public server-side seeding is still pending and availability
from the listed node has not yet been verified.

## Install

The minimum supported Rust version (MSRV) is **1.91**.

```toml
[dependencies]
iroh-dpc-rpc = "0.1.1"
```

The crate targets **iroh 1.x**. Applications choose an iroh crypto provider;
the library does not enable one. The example selects iroh's `tls-ring` feature.

## Features

| Feature | Default | Provides |
| --- | --- | --- |
| `bincode` | yes | Bincode 2 values in bounded ordinary frames |
| `bao` | yes | Authenticated whole-payload BAO convenience transfers |

Disable defaults when only raw framing is needed:

```toml
[dependencies]
iroh-dpc-rpc = { version = "0.1.1", default-features = false }
```

## Use

Register handlers with `DpcRpc::builder`, attach the service to an iroh router,
and use `RpcExt` or `RpcExtBincode` on a connection. A minimal bincode handler is:

```rust,no_run
use iroh_dpc_rpc::{DpcRpc, bincode::RpcExtBincode as _};

let rpc = DpcRpc::builder(())
    .handler(1, |_, mut write, mut read| async move {
        let request: String = read.read_message_bincode().await?;
        write.write_message_bincode(&request).await?;
        Ok(())
    })
    .build();
```

See [`examples/echo.rs`](./examples/echo.rs) for complete client/server and
manual router setup. Run it with:

```console
cargo run --example echo -- server
cargo run --example echo -- client --ticket <ENDPOINT_ID> --message hello
```

The N0 preset used by the example can depend on Number 0 DNS and relay
infrastructure.

## Protocol, limits, and security

- Every call occupies one bidirectional stream. The initiator first writes an
  unsigned big-endian `u16` RPC ID.
- Raw and bincode messages use a four-byte big-endian `u32` length prefix and
  are capped at 16 MiB. Read failures do not guarantee framing recovery; abandon
  that RPC stream.
- BAO transfers are not ordinary frames. Applications must convey and
  authenticate `(u32 length, BLAKE3 root)` metadata out of band. Current helpers
  materialize the complete payload and can allocate up to the declared length;
  authorize and cap it before receiving untrusted data.
- Registering hello handlers enables serial per-connection negotiation. Clients
  must wait for application confirmation of promotion before ordinary calls.
- Ordinary handlers are limited to 64 concurrent calls per connection by
  default. This is not a global connection/admission bound.
- The library authenticates no application operation, adds no request deadline,
  retry policy, idempotency rule, or error frame, and does not make handler
  futures cancellation-safe for you.

Peers must agree on RPC IDs, hello order, codec features, message schemas,
bincode configuration, and handler-specific errors. Changing any of these can
break wire compatibility. See [`SECURITY.md`](./SECURITY.md) for the full trust,
resource, lifecycle, and infrastructure model.

## Support

Use the [`#support:dpc.pw` Matrix channel][matrix], the [Discord server][discord],
or the author's [Rostra profile][rostra]. The project is early-stage; review its
limits before production use.

## License

Licensed at your option under [MIT](./LICENSE-MIT),
[Apache-2.0](./LICENSE-APACHE), or [MPL-2.0](./LICENSE-MPL-2.0).

## AI usage disclosure

[I use LLMs when working on my projects.](https://dpc.pw/posts/he-went-to-the-slop-side/)

[iroh]: https://www.iroh.computer/
[radicle]: https://radicle.xyz
[project-radicle]: https://app.radicle.xyz/nodes/radicle.dpc.pw/rad:z6mGakj4BEGBzMNutxC8vWViztYj
[matrix]: https://matrix.to/#/#support:dpc.pw
[discord]: https://discord.gg/zens2jjA3U
[rostra]: https://rostra.me/profile/rse1okfyp4yj75i6riwbz86mpmbgna3f7qr66aj1njceqoigjabegy
