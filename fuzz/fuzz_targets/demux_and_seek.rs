#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use ogg_nrp::{OggDemuxer, OggSeeker, PackReader, PackReaderB};
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    let chunk_size = data.first().map_or(64, |&b| usize::from(b).max(1));

    // 1. Streaming multi-track demux over arbitrary untrusted chunks.
    let mut demux = OggDemuxer::with_max_streams(16);
    for chunk in data.chunks(chunk_size) {
        let _ = demux.write(chunk);
        while let Some((_serial, out)) = demux.next_packet() {
            if let Some(pkt) = out.into_packet() {
                let mut lsb = PackReader::new(pkt.packet);
                let _ = lsb.look(16);
                let _ = lsb.read(8);
                let mut msb = PackReaderB::new(pkt.packet);
                let _ = msb.look(16);
                let _ = msb.read(8);
            }
        }
    }
    demux.mark_eof();
    while demux.next_packet().is_some() {}

    // 2. Page scanning, end-granule backward search, and granule bisection.
    let mut seeker = OggSeeker::new(Cursor::new(data));
    let mut first_serial = None;
    let mut pages_seen = 0usize;
    while let Ok(Some((offset, page))) = seeker.scan_next_page() {
        assert!((offset as usize) + page.byte_len() <= data.len());
        if first_serial.is_none() {
            first_serial = Some(page.serialno());
        }
        pages_seen += 1;
        if pages_seen > 64 {
            break;
        }
    }

    let probe_serial = first_serial.unwrap_or(1);
    let _ = seeker.find_end_granule(probe_serial);
    let target = data.get(1).map_or(0, |&b| u64::from(b) * 128);
    let _ = seeker.bisect_to_granule(probe_serial, target, |gp| (gp >= 0).then_some(gp as u64));
});
