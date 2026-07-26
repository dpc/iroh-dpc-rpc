# Changelog

All notable changes to this project are documented in this file.

## 0.1.0

Initial public release.

- Added RPC dispatch over one bidirectional iroh stream per call, with raw and bincode 2 message framing.
- Added optional whole-payload BAO transfers and documented their authentication and memory-bound requirements.
- Added serial hello negotiation, per-connection contexts with authenticated iroh peer identity, bounded ordinary-handler concurrency, and coordinated shutdown.
- Added the echo client/server example for iroh 1.x.
