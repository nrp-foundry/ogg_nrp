#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use ogg_nrp::{OggDemuxer, OggMuxer, OggSeeker, Packet};
use std::collections::BTreeMap;
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        return;
    }

    let stream_count = usize::from(data[0] % 3) + 1;
    let page_fill = i32::from(u16::from_le_bytes([data[1], data[2]]) % 4096) + 128;
    let mut muxer = OggMuxer::with_page_fill(page_fill);

    let mut expected: BTreeMap<i32, Vec<Vec<u8>>> = BTreeMap::new();
    for idx in 0..stream_count {
        let serial = (idx as i32 + 1) * 100;
        muxer.add_stream(serial).unwrap();
        let hdr = [b'H', idx as u8, data[3]];
        muxer.submit_header_packet(serial, &hdr).unwrap();
        expected.insert(serial, vec![hdr.to_vec()]);
    }
    muxer.flush_headers();

    let mut granules = [0i64; 3];
    let mut cursor = 4usize;
    let mut count = 0usize;
    while cursor + 3 <= data.len() && count < 32 {
        let s_idx = usize::from(data[cursor]) % stream_count;
        let serial = (s_idx as i32 + 1) * 100;
        let step = i64::from(data[cursor + 1]);
        let len = usize::from(data[cursor + 2]);
        cursor += 3;
        let end = (cursor + len).min(data.len());
        let payload = &data[cursor..end];
        cursor = end;

        granules[s_idx] += step;
        let sort_key = (granules[s_idx] as u64) * 100;
        let mut pkt = Packet::new(payload);
        pkt.granulepos = granules[s_idx];
        muxer.submit_packet(serial, &pkt, sort_key).unwrap();
        expected.get_mut(&serial).unwrap().push(payload.to_vec());
        count += 1;
    }

    let mut bytes = Vec::new();
    for page in muxer.finish() {
        bytes.extend_from_slice(&page.to_bytes());
    }

    let mut demux = OggDemuxer::new();
    let mut actual: BTreeMap<i32, Vec<Vec<u8>>> = BTreeMap::new();
    assert_eq!(demux.write(&bytes), 0);
    demux.mark_eof();
    while let Some((serial, out)) = demux.next_packet() {
        let pkt = out.into_packet().expect("lossless mux output has no holes");
        actual.entry(serial).or_default().push(pkt.packet.to_vec());
    }
    assert_eq!(actual, expected);

    let mut seeker = OggSeeker::new(Cursor::new(&bytes));
    let end_gp = seeker.find_end_granule(100).unwrap();
    assert_eq!(end_gp, Some(granules[0]));
    let seek_res = seeker
        .bisect_to_granule(100, (granules[0] as u64) / 2, |gp| {
            (gp >= 0).then_some(gp as u64)
        })
        .unwrap();
    assert!((seek_res.byte_offset as usize) < bytes.len());
});
