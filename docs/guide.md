# Guide

[Overview](../README.md) · **Guide** · [Verification](verification.md)

---

- [Pages and packets](#pages-and-packets)
- [Reading a file](#reading-a-file)
- [Writing a stream](#writing-a-stream)
- [Multi-stream muxing and demuxing](#multi-stream-muxing-and-demuxing)
- [Seeking in Ogg streams](#seeking-in-ogg-streams)
- [The bit packers](#the-bit-packers)
- [Correspondence with libogg](#correspondence-with-libogg)
- [Differences from libogg](#differences-from-libogg)

## Pages and packets

An Ogg file is a run of **pages**, each up to about 64 KB: a 27-byte header (the capture
pattern `OggS`, the stream's serial number, the page's number in its stream, a granule
position, a checksum) and a segment table, then the body. A **packet**, the unit a codec
writes, is cut into segments of up to 255 bytes and spread over as many pages as it needs.
Several logical streams (a video and its sound) are interleaved page by page in one file,
each known by its serial number.

## Reading a file

`SyncState` takes the file's bytes, in pieces of any size (`write`, or `read_from` with the
`std` feature), and gives whole pages (`pageout` or `next_page`), checking each one's
checksum and skipping to the next capture pattern past damage. `pageout` returns libogg's
three answers: 1 and a page, 0 when it needs more bytes, and -1 when bytes were skipped.

`StreamState::new(serial)` takes the pages of one stream (`pagein`, which refuses a page of
another stream) and gives its packets (`packetout` / `next_packet`, or `packetpeek` /
`peek_packet` to look without taking). A gap in the page numbers shows as a -1 (`PacketOut::Hole`)
from `packetout`: a packet was lost there.

A page or packet is a pair of slices borrowed from the state that made it, good until the
next call on that state; copy what you keep.

## Writing a stream

`StreamState::packetin` takes packets, with their granule position and the beginning- and
end-of-stream flags; `pageout` gives a page once enough is buffered for one, and `flush`
gives whatever is buffered as a page at once (after the headers, before seeking). As in
libogg, `pageout_fill` and `flush_fill` take the page size to aim for.

## Multi-stream muxing and demuxing

For files carrying multiple logical bitstreams at once (such as Theora video and Vorbis or
Opus audio), `OggMuxer` and `OggDemuxer` handle RFC 3533 stream ordering automatically in
both `std` and `#![no_std]` + `alloc` builds:

- **`OggMuxer`** registers streams in order via `add_stream(serialno)`, stages codec headers
  via `submit_header_packet(serialno, data)` + `flush_headers()` so that every stream's `BOS`
  page is emitted first in registration order followed by secondary header pages, and accepts
  data packets tagged with a monotonic `sort_key: u64` (such as microseconds) via
  `submit_packet(serialno, &packet, sort_key)`. Completed `MuxPage`s come out in lowest-`sort_key`
  order from `next_page()` and `finish()`.
- **`OggDemuxer`** feeds container bytes into an internal `SyncState` and routes each page to
  its dynamically discovered `StreamState`, yielding `(serialno, PacketOut)` from
  `next_packet()`.

```rust
use ogg_nrp::{OggDemuxer, OggMuxer, Packet};

let mut muxer = OggMuxer::new();
muxer.add_stream(10).unwrap();
muxer.add_stream(20).unwrap();
muxer.submit_header_packet(10, b"video-bos").unwrap();
muxer.submit_header_packet(20, b"audio-bos").unwrap();
muxer.flush_headers();

let mut vp = Packet::new(b"keyframe");
vp.granulepos = 1;
vp.e_o_s = 1;
muxer.submit_packet(10, &vp, 33_333).unwrap();

let mut ap = Packet::new(b"samples");
ap.granulepos = 960;
ap.e_o_s = 1;
muxer.submit_packet(20, &ap, 20_000).unwrap();

let stream_bytes: Vec<u8> = muxer
    .finish()
    .into_iter()
    .flat_map(|p| p.to_bytes())
    .collect();

let mut demuxer = OggDemuxer::new();
demuxer.write(&stream_bytes);
demuxer.mark_eof();
assert_eq!(demuxer.next_packet().unwrap().0, 10);
```

## Seeking in Ogg streams

With the default `std` feature enabled, `ogg_nrp::seek` provides generic seeking over any
`R: std::io::Read + std::io::Seek` via `OggSeeker` or the standalone functions:

- `scan_next_page(reader, sync)` scans forward with `SyncState::pageseek` and returns
  `Ok(Some((byte_offset, OwnedPage)))` with the exact start byte offset of each valid page.
- `find_end_granule(reader, serialno)` steps backwards from EOF in chunks to find the last
  page of `serialno` with `granulepos >= 0` without reading the whole file.
- `bisect_to_granule(reader, serialno, target_key, key_of_granule)` performs a bounded binary
  search over file byte offsets to locate the last page of `serialno` whose mapped granule
  key is `<= target_key`, positioning `reader` at `SeekResult::byte_offset` so an
  `OggDemuxer` or `StreamState` can resume reading immediately.

```rust
use ogg_nrp::seek::{bisect_to_granule, find_end_granule, scan_next_page};
use ogg_nrp::{OggMuxer, Packet, SyncState};
use std::io::Cursor;

let mut muxer = OggMuxer::new();
muxer.add_stream(1).unwrap();
muxer.submit_header_packet(1, b"id").unwrap();
muxer.flush_headers();
for frame in 1..=5_i64 {
    let mut pkt = Packet::new(&[0u8; 600]);
    pkt.granulepos = frame;
    pkt.e_o_s = i64::from(frame == 5);
    muxer.submit_packet(1, &pkt, frame as u64 * 40_000).unwrap();
    muxer.flush_stream(1, frame as u64 * 40_000).unwrap();
}
let data: Vec<u8> = muxer.finish().into_iter().flat_map(|p| p.to_bytes()).collect();

let mut cursor = Cursor::new(&data);
let mut sync = SyncState::new();
let (first_off, first_page) = scan_next_page(&mut cursor, &mut sync).unwrap().unwrap();
assert_eq!(first_off, 0);
assert!(first_page.bos());

assert_eq!(find_end_granule(&mut cursor, 1).unwrap(), Some(5));
let hit = bisect_to_granule(&mut cursor, 1, 100_000, |gp| {
    (gp >= 0).then_some(gp as u64 * 40_000)
})
.unwrap();
assert_eq!(hit.granulepos, Some(2));
```

## The bit packers

Codecs read and write their packets a bit at a time: `PackWriter` and `PackReader` least
significant bit first (libogg's `oggpack_*`, which Vorbis uses), `PackWriterB` and
`PackReaderB` most significant bit first (its `oggpackB_*`, which Theora uses). `write`
takes a value and a number of bits up to 32; `read` gives them back, or -1 past the end;
`look` reads without moving on.

## Correspondence with libogg

| libogg | ogg_nrp |
|---|---|
| `ogg_sync_state`, `ogg_sync_*` | `SyncState` and its methods |
| `ogg_stream_state`, `ogg_stream_*` | `StreamState` and its methods |
| `ogg_page`, `ogg_page_*` | `Page` (borrowed) and `OwnedPage` / `MuxPage` (owned) |
| `ogg_packet` | `Packet` |
| `oggpack_buffer`, `oggpack_*` | `PackWriter`, `PackReader` |
| `oggpackB_*` | `PackWriterB`, `PackReaderB` |

The return values are libogg's: 0 for success, -1 for failure, and so on, so its
documentation reads for these too.

## Differences from libogg

- A page or a packet the C library returns as pointers into its own buffers is a pair of
  slices borrowed from the state here: it is good until the next call on that state, and the
  compiler holds you to it.
- There is nothing to free: `ogg_stream_destroy`, `ogg_sync_destroy` and `ogg_packet_clear`
  have no counterpart. `clear` is still there, and leaves a state that refuses every call, as
  in the C library.
- A page number is never negative (the C library's `long` where it has 64 bits).
- `StreamState::pagein` refuses a page put together by hand whose lengths disagree with its
  segment table, where the C library would read past its end.
- Higher-level helpers (`OggDemuxer`, `OggMuxer`, and `seek`) build on `SyncState` and
  `StreamState` without altering any low-level framing behaviour.
