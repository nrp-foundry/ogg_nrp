//! Deterministic fuzz-smoke suite feeding 600+ adversarial, truncated,
//! bit-flipped, bogus-`OggS`, and pseudo-random multi-stream inputs through
//! `ogg_nrp`'s framing, bitpacking, muxing, demuxing, and seeking APIs.

use ogg_nrp::{
    OggDemuxer, OggMuxer, OggSeeker, PackReader, PackReaderB, PackWriter, PackWriterB, Packet,
    StreamState, SyncState,
};
use std::collections::BTreeMap;
use std::io::Cursor;

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 16) as u32
    }

    fn fill_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((self.next_u64() & 0xff) as u8);
        }
        out
    }
}

fn exercise_untrusted_bytes(data: &[u8], chunk_size: usize) {
    let chunk_size = chunk_size.max(1);

    // 1. Multi-stream demux + bitpackers.
    let mut demux = OggDemuxer::with_max_streams(8);
    for chunk in data.chunks(chunk_size) {
        assert_eq!(demux.write(chunk), 0);
        while let Some((_serial, out)) = demux.next_packet() {
            if let Some(pkt) = out.into_packet() {
                let mut lsb = PackReader::new(pkt.packet);
                let _ = lsb.look(24);
                let _ = lsb.read(13);
                let _ = lsb.read1();
                let mut msb = PackReaderB::new(pkt.packet);
                let _ = msb.look(24);
                let _ = msb.read(13);
                let _ = msb.read1();
            }
        }
    }
    demux.mark_eof();
    while demux.next_packet().is_some() {}

    // 2. Direct `SyncState::pageseek` and `pageout_eof`.
    let mut sync = SyncState::new();
    assert_eq!(sync.write(data), 0);
    let mut guard = 0usize;
    loop {
        let (ret, _) = sync.pageseek();
        if ret == 0 || guard > 512 {
            break;
        }
        guard += 1;
    }
    while sync.pageout_eof().is_some() {}

    // 3. `OggSeeker` page scan, backward end-granule scan, and bisection.
    let mut seeker = OggSeeker::new(Cursor::new(data));
    let mut first_serial = None;
    let mut prev_end = 0u64;
    while let Some((offset, page)) = seeker.scan_next_page().unwrap() {
        assert!(offset >= prev_end);
        let end = offset + page.byte_len() as u64;
        assert!(end <= data.len() as u64);
        assert_eq!(
            &data[offset as usize..end as usize],
            page.to_bytes().as_slice()
        );
        if first_serial.is_none() {
            first_serial = Some(page.serialno());
        }
        prev_end = end;
    }

    let serial = first_serial.unwrap_or(1);
    let _ = seeker.find_end_granule(serial);
    let _ = seeker.bisect_to_granule(serial, 500, |gp| (gp >= 0).then_some(gp as u64));
}

fn build_seed_container() -> Vec<u8> {
    let mut seed_mux = OggMuxer::with_page_fill(512);
    seed_mux.add_stream(1).unwrap();
    seed_mux.add_stream(2).unwrap();
    seed_mux.submit_header_packet(1, b"bos-video").unwrap();
    seed_mux.submit_header_packet(2, b"bos-audio").unwrap();
    seed_mux.flush_headers();
    for i in 0..12u64 {
        let v_data = vec![(i & 0xff) as u8; 400];
        let mut vp = Packet::new(&v_data);
        vp.granulepos = i as i64 + 1;
        vp.e_o_s = i64::from(i == 11);
        seed_mux.submit_packet(1, &vp, (i + 1) * 40).unwrap();

        let a_data = vec![((i * 7) & 0xff) as u8; 255];
        let mut ap = Packet::new(&a_data);
        ap.granulepos = ((i + 1) * 100) as i64;
        ap.e_o_s = i64::from(i == 11);
        seed_mux.submit_packet(2, &ap, (i + 1) * 20).unwrap();
    }
    seed_mux
        .finish()
        .into_iter()
        .flat_map(|p| p.to_bytes())
        .collect()
}

#[test]
fn fuzz_smoke_adversarial_and_corrupted_inputs_350_cases() {
    let valid_bytes = build_seed_container();

    // Case group A: empty and tiny boundary prefixes (50 cases).
    for prefix_len in 0..50usize {
        let slice = &valid_bytes[..prefix_len.min(valid_bytes.len())];
        exercise_untrusted_bytes(slice, 17);
    }

    // Case group B: 300 deterministic adversarial mutations (truncations, bit-flips,
    // spliced bogus `"OggS"` headers with 255*255 segment claims, and random noise).
    let mut rng = Rng::new(0xCAFE_BABE_1234_5678);
    for case in 0..300usize {
        let chunk_size = (rng.next_u32() as usize % 512) + 1;
        let mode = case % 5;
        let buf = match mode {
            0 => {
                // Random pure noise with embedded `"OggS"` markers.
                let len = (rng.next_u32() as usize % 2048) + 1;
                let mut b = rng.fill_bytes(len);
                if len >= 32 {
                    let pos = rng.next_u32() as usize % (len - 28);
                    b[pos..pos + 4].copy_from_slice(b"OggS");
                    b[pos + 26] = (rng.next_u32() & 0xff) as u8;
                }
                b
            }
            1 => {
                // Valid container with random bit-flips across headers and bodies.
                let mut b = valid_bytes.clone();
                let flips = (rng.next_u32() % 12) + 1;
                for _ in 0..flips {
                    let idx = rng.next_u32() as usize % b.len();
                    b[idx] ^= 1u8 << (rng.next_u32() % 8);
                }
                b
            }
            2 => {
                // Valid container truncated at arbitrary midpoint.
                let cut = rng.next_u32() as usize % valid_bytes.len();
                valid_bytes[..cut].to_vec()
            }
            3 => {
                // Valid container with a slice excised from the middle (page hole) + bogus OggS tail.
                let mut b = valid_bytes.clone();
                let start = rng.next_u32() as usize % (b.len() / 2);
                let drop_len = (rng.next_u32() as usize % 600).min(b.len() - start);
                b.drain(start..start + drop_len);
                b.extend_from_slice(b"OggS\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00");
                b.resize(b.len() + 40, 0xff);
                b
            }
            _ => {
                // Handcrafted bogus StreamState/Page segments and spliced garbage.
                let mut s = StreamState::new(case as i32);
                let payload_len = (rng.next_u32() as usize % 1200) + 1;
                let payload = rng.fill_bytes(payload_len);
                let mut p = Packet::new(&payload);
                p.granulepos = (rng.next_u64() as i64).abs();
                p.e_o_s = 1;
                assert_eq!(s.packetin(&p), 0);
                let mut out = rng.fill_bytes(29);
                out[..4].copy_from_slice(b"OggS");
                while let Some(pg) = s.flush() {
                    out.extend_from_slice(pg.header);
                    out.extend_from_slice(pg.body);
                }
                out
            }
        };
        exercise_untrusted_bytes(&buf, chunk_size);
    }
}

fn check_bitpackers(rng: &mut Rng) {
    let words = [(rng.next_u32(), (rng.next_u32() % 32 + 1) as i32); 4];
    let mut pw = PackWriter::with_capacity(32);
    let mut pwb = PackWriterB::with_capacity(32);
    for (val, bits) in words {
        pw.write(val, bits);
        pwb.write(val, bits);
    }
    let mut pr = PackReader::new(pw.get_buffer());
    let mut prb = PackReaderB::new(pwb.get_buffer());
    for (val, bits) in words {
        let mask = if bits == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << bits) - 1
        };
        assert_eq!(pr.read(bits) as u64, u64::from(val) & mask);
        assert_eq!(prb.read(bits) as u64, u64::from(val) & mask);
    }
}

#[allow(clippy::too_many_lines)]
fn run_roundtrip_seed(seed: usize, rng: &mut Rng) {
    let stream_count = (rng.next_u32() as usize % 4) + 1;
    let page_fill = (rng.next_u32() % 4096) as i32;
    let mut muxer = OggMuxer::with_page_fill(page_fill);

    let mut serials = Vec::with_capacity(stream_count);
    let mut expected: BTreeMap<i32, Vec<Vec<u8>>> = BTreeMap::new();
    let mut last_page_granule: BTreeMap<i32, i64> = BTreeMap::new();

    for s in 0..stream_count {
        let serial = ((seed * 10 + s + 1) as i32).wrapping_mul(37);
        serials.push(serial);
        muxer.add_stream(serial).unwrap();

        let id_len = (rng.next_u32() as usize % 80) + 1;
        let id_hdr = rng.fill_bytes(id_len);
        muxer.submit_header_packet(serial, &id_hdr).unwrap();
        expected.insert(serial, vec![id_hdr]);

        if rng.next_u32().is_multiple_of(2) {
            let comment_len = rng.next_u32() as usize % 400;
            let comment_hdr = rng.fill_bytes(comment_len);
            muxer.submit_header_packet(serial, &comment_hdr).unwrap();
            expected.get_mut(&serial).unwrap().push(comment_hdr);
        }
    }
    muxer.flush_headers();

    let packet_total = (rng.next_u32() as usize % 20) + 1;
    let mut granules = vec![0i64; stream_count];
    for p_idx in 0..packet_total {
        let s_idx = rng.next_u32() as usize % stream_count;
        let serial = serials[s_idx];

        let len = match rng.next_u32() % 8 {
            0 => 0,
            1 => 254,
            2 => 255,
            3 => 256,
            4 => 510,
            _ => rng.next_u32() as usize % 1500,
        };
        let payload = rng.fill_bytes(len);
        granules[s_idx] += i64::from((rng.next_u32() % 500) + 1);

        let gp = if p_idx + 1 < packet_total && rng.next_u32().is_multiple_of(5) {
            -1
        } else {
            granules[s_idx]
        };
        let sort_key = if gp >= 0 { (gp as u64) * 10 } else { 0 };

        let pkt = Packet {
            packet: &payload,
            b_o_s: 0,
            e_o_s: 0,
            granulepos: gp,
            packetno: 0,
        };
        muxer.submit_packet(serial, &pkt, sort_key).unwrap();
        if rng.next_u32().is_multiple_of(6) {
            muxer.flush_stream(serial, sort_key).unwrap();
        }
        expected.get_mut(&serial).unwrap().push(payload);
    }

    let mut file = Vec::new();
    while let Some(p) = muxer.next_page() {
        if p.as_page().granulepos() >= 0 {
            last_page_granule.insert(p.serialno, p.as_page().granulepos());
        }
        file.extend_from_slice(&p.to_bytes());
    }
    for p in muxer.finish() {
        if p.as_page().granulepos() >= 0 {
            last_page_granule.insert(p.serialno, p.as_page().granulepos());
        }
        file.extend_from_slice(&p.to_bytes());
    }

    let mut demux = OggDemuxer::new();
    let mut got: BTreeMap<i32, Vec<Vec<u8>>> = BTreeMap::new();
    let chunk_len = (rng.next_u32() as usize % 700) + 1;
    for chunk in file.chunks(chunk_len) {
        assert_eq!(demux.write(chunk), 0);
        while let Some((serial, out)) = demux.next_packet() {
            let pkt = out.into_packet().unwrap();
            got.entry(serial).or_default().push(pkt.packet.to_vec());
        }
    }
    demux.mark_eof();
    while let Some((serial, out)) = demux.next_packet() {
        let pkt = out.into_packet().unwrap();
        got.entry(serial).or_default().push(pkt.packet.to_vec());
    }
    assert_eq!(got, expected, "roundtrip mismatch on seed {seed}");

    let mut seeker = OggSeeker::new(Cursor::new(&file));
    for &serial in &serials {
        let end_gp = seeker.find_end_granule(serial).unwrap();
        assert_eq!(end_gp, last_page_granule.get(&serial).copied());
    }

    let max_gp = last_page_granule[&serials[0]];
    let target = (max_gp as u64) / 2;
    let seek_res = seeker
        .bisect_to_granule(serials[0], target, |g| (g >= 0).then_some(g as u64))
        .unwrap();
    assert!(seek_res.key.unwrap() <= target);
    check_bitpackers(rng);
}

#[test]
fn fuzz_smoke_mux_demux_seek_roundtrip_260_cases() {
    let mut rng = Rng::new(0x0DDC_0FFE_EE11_2233);
    for seed in 0..260usize {
        run_roundtrip_seed(seed, &mut rng);
    }
}
