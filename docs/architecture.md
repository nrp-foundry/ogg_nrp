# Architecture Overview — ogg_nrp

> Keep this document concise and high-signal so any engineer or coding agent can understand the system in one read. Update it when boundaries or data flows change.

## System Summary

Zero-dependency Ogg container crate split across `src/framing.rs` (`SyncState`, `StreamState`), `src/bitwise.rs` (LSB/MSB bitpackers), `src/demux.rs` & `src/mux.rs` (`no_std` multi-stream muxing), and `src/seek.rs` (`std` granule seeking).

## Components & Boundaries

| Component | Location | Responsibility |
| :--- | :--- | :--- |
| _TBD_ | _TBD_ | _Populate as core modules are created._ |

## Key Invariants & Contracts

Zero external dependencies, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` core framing/muxing, bounded granule bisection, and byte-for-byte parity with `libogg` 1.3.5.

## External Integrations & Data Stores

- _List external APIs, databases, queues, or third-party services as they are added._

## Decision History

Significant architectural choices are recorded in [`docs/decisions/`](./decisions/0000-template.md).
