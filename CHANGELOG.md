# Changelog

All notable changes to this project are documented in this file.

## 0.1.1

- Fixed empty BAO transfers: senders return the empty-data BLAKE3 root without writing bytes, and receivers verify that root without consuming bytes. Incorrect roots still return decoding errors.
- Kept nonempty BAO encoding, ordinary framing, and RPC schemas unchanged.

## 0.1.0

Initial public release.

- Added RPC dispatch over one bidirectional iroh stream per call, with raw and bincode 2 message framing.
- Added optional whole-payload BAO transfers and documented their authentication and memory-bound requirements.
- Added serial hello negotiation, per-connection contexts with authenticated iroh peer identity, bounded ordinary-handler concurrency, and coordinated shutdown.
- Added the echo client/server example for iroh 1.x.
