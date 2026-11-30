# ogg_nrp

**The Ogg container in pure, safe Rust, byte for byte as libogg.**

**Overview** · [Guide](docs/guide.md) · [Verification](docs/verification.md)

---

ogg_nrp is a native Rust port of [libogg](https://github.com/xiph/ogg) 1.3.5 by the
Xiph.Org Foundation: the container of Vorbis, Theora, Opus and FLAC streams. It finds the
pages in a file and gives each stream's packets, puts packets into pages, multiplexes and
demultiplexes multi-stream files, seeks by granule position, and has the bit packers a codec
reads and writes its packets with.

## Highlights

- **Byte-for-byte output.** Every page, packet and return value matches libogg's, in both
  directions, damaged input included.

- **Everything libogg has, plus multi-stream muxing and seeking.** `SyncState` finds pages in
  bytes given in pieces of any size, past damage; `StreamState` turns pages into packets and
  packets into pages; `OggDemuxer` and `OggMuxer` demultiplex and multiplex interleaved
  multi-stream containers; `seek` (`OggSeeker`, `scan_next_page`, `find_end_granule`,
  `bisect_to_granule`) performs exact byte-offset page scanning and bounded binary-search
  seeking; and the bit packers work least or most significant bit first.

- **libogg's names.** The core functions keep their names without the `ogg_` prefix, as
  methods, and return what libogg returns, so its documentation reads for this crate too.

- **Zero dependencies & `#![no_std]` ready.** Core framing, bitpacking, `OggDemuxer` and
  `OggMuxer` work in `#![no_std]` + `alloc` environments (`default-features = false`),
  verified on `thumbv7em-none-eabihf` and `wasm32-unknown-unknown`.

- **No `unsafe` code.** Enforced by `#![forbid(unsafe_code)]`.

## Installation

```toml
[dependencies]
ogg_nrp = "0.3"
```

For `#![no_std]` + `alloc` environments without `std::io` helpers or `seek`:

```toml
[dependencies]
ogg_nrp = { version = "0.3", default-features = false }
```

## Quick start

### Reading a stream

```rust
use ogg_nrp::{StreamState, SyncState};

fn packets(file: &[u8]) -> Vec<Vec<u8>> {
    let mut sync = SyncState::new();
    sync.write(file);
    let mut stream: Option<StreamState> = None;
    let mut found = Vec::new();
    loop {
        let (got, page) = sync.pageout();
        if got == 0 {
            break; // no more whole pages
        }
        let Some(page) = page else { continue }; // bytes skipped to the next page
        let stream = stream.get_or_insert_with(|| StreamState::new(page.serialno()));
        if stream.pagein(&page) != 0 {
            continue; // a page of another stream
        }
        loop {
            match stream.packetout() {
                (0, None) => break, // no more whole packets on this page
                (1, Some(packet)) => found.push(packet.packet.to_vec()),
                _ => {} // -1: a hole before the next packet; keep reading
            }
        }
    }
    found
}
# assert!(packets(&[]).is_empty());
```

### Multi-stream multiplexing, demultiplexing, and seeking

```rust
use ogg_nrp::{OggDemuxer, OggMuxer, OggSeeker, Packet};
use std::io::Cursor;

let mut muxer = OggMuxer::new();
muxer.add_stream(1).unwrap(); // video
muxer.add_stream(2).unwrap(); // audio

muxer.submit_header_packet(1, b"\x80theora-id").unwrap();
muxer.submit_header_packet(2, b"\x01vorbis-id").unwrap();
muxer.flush_headers();

let mut v_pkt = Packet::new(b"video-frame-1");
v_pkt.granulepos = 1;
v_pkt.e_o_s = 1;
muxer.submit_packet(1, &v_pkt, 40_000).unwrap();

let mut a_pkt = Packet::new(b"audio-frame-1");
a_pkt.granulepos = 960;
a_pkt.e_o_s = 1;
muxer.submit_packet(2, &a_pkt, 20_000).unwrap();

let mut bytes = Vec::new();
for page in muxer.finish() {
    page.write_to(&mut bytes).unwrap();
}

// Query end granule and bisect to a target timestamp:
let mut seeker = OggSeeker::new(Cursor::new(&bytes));
assert_eq!(seeker.find_end_granule(2).unwrap(), Some(960));
let hit = seeker
    .bisect_to_granule(1, 40_000, |gp| (gp >= 0).then_some(gp as u64 * 40_000))
    .unwrap();
assert_eq!(hit.granulepos, Some(1));

// Demultiplex all interleaved streams back into packets:
let mut demuxer = OggDemuxer::new();
demuxer.write(&bytes);
demuxer.mark_eof();
let mut count = 0;
while let Some((_serial, out)) = demuxer.next_packet() {
    if out.into_packet().is_some() {
        count += 1;
    }
}
assert_eq!(count, 4);
```

See [`examples/mux_and_seek.rs`](examples/mux_and_seek.rs) for a complete runnable walkthrough.
The [Guide](docs/guide.md) covers writing pages, multi-stream muxing and seeking, the bit
packers, and where the crate differs from libogg. [theora_nrp](https://github.com/nrp-foundry/theora_nrp),
a Theora video decoder, reads its packets with it.

## Licence

BSD 3-clause, as libogg is; see [`LICENSE`](LICENSE), which keeps libogg's copyright notice.

Bug reports and contributions are welcome, above all any input that ogg_nrp reads or writes
differently from libogg.
