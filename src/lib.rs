//! The Ogg container, ported to Rust from libogg 1.3.5 by the Xiph.Org
//! Foundation (<https://github.com/xiph/ogg>).
//!
//! It has five parts:
//!
//! - [`framing`] (the port of `framing.c`): a stream of bytes cut into pages
//!   with [`SyncState`], and pages turned into packets and packets into pages
//!   with [`StreamState`].
//! - [`bitwise`] (the port of `bitwise.c`): the bit packers a codec writes and
//!   reads its packets with, least significant bit first ([`PackWriter`],
//!   [`PackReader`]) and most significant bit first ([`PackWriterB`],
//!   [`PackReaderB`]).
//! - [`demux`]: [`OggDemuxer`], a multi-stream demuxer that routes multiplexed
//!   pages from a [`SyncState`] by serial number to dynamically tracked
//!   [`StreamState`]s.
//! - [`mux`]: [`OggMuxer`], a `#![no_std]` + `alloc` multi-stream multiplexer
//!   that emits BOS and secondary header pages in stream registration order and
//!   interleaves data pages by lowest monotonic sort key.
//! - [`seek`] (with the `std` feature): [`OggSeeker`] and stream-seeking helpers
//!   for scanning pages with exact byte offsets, finding end granule positions,
//!   and bisecting multi-stream Ogg files by granule key.
//!
//! The functions keep the C library's names without their `ogg_` prefixes, as
//! methods, and return what it returns. Where the C library hands out a pointer
//! into its own buffer, the Rust hands out a slice borrowed from the state, so
//! it cannot be kept past the next call.
//!
//! Reading a file:
//!
//! ```
//! use ogg_nrp::{StreamState, SyncState};
//!
//! fn packets(file: &[u8]) -> Vec<Vec<u8>> {
//!     let mut sync = SyncState::new();
//!     sync.write(file);
//!     let mut stream: Option<StreamState> = None;
//!     let mut found = Vec::new();
//!     loop {
//!         let (got, page) = sync.pageout();
//!         if got == 0 {
//!             break; // No more whole pages.
//!         }
//!         // None: bytes were skipped to the next page.
//!         let Some(page) = page else { continue };
//!         let serialno = page.serialno();
//!         let stream =
//!             stream.get_or_insert_with(|| StreamState::new(serialno));
//!         if stream.pagein(&page) != 0 {
//!             continue; // A page of another stream.
//!         }
//!         loop {
//!             match stream.packetout() {
//!                 (0, None) => break,
//!                 (1, Some(packet)) => found.push(packet.packet.to_vec()),
//!                 _ => {} // -1: a hole before the next packet; keep reading.
//!             }
//!         }
//!     }
//!     found
//! }
//! # assert!(packets(&[]).is_empty());
//! ```

#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
// The arithmetic is kept as the C library writes it.
#![allow(clippy::manual_div_ceil)]

extern crate alloc;

pub mod bitwise;
pub mod demux;
pub mod framing;
pub mod mux;
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
pub mod seek;

pub use bitwise::{PackReader, PackReaderB, PackWriter, PackWriterB};
pub use demux::OggDemuxer;
pub use framing::{Packet, PacketOut, Page, PageOut, StreamState, SyncState, page_checksum_set};
pub use mux::{MuxError, MuxPage, OggMuxer};
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
pub use seek::{OggSeeker, OwnedPage, SeekError, SeekResult};

#[cfg(all(doctest, feature = "std"))]
mod markdown_doctests {
    #[doc = include_str!("../README.md")]
    struct ReadmeDoctests;

    #[doc = include_str!("../docs/guide.md")]
    struct GuideDoctests;
}
