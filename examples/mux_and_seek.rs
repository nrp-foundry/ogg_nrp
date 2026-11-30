//! End-to-end example demonstrating multi-stream Ogg multiplexing with
//! [`OggMuxer`], duration discovery and binary-search seeking with
//! [`OggSeeker`], and resumed demultiplexing with [`OggDemuxer`].

use ogg_nrp::{OggDemuxer, OggMuxer, OggSeeker, Packet, PacketOut};
use std::io::Cursor;

const VIDEO_SERIAL: i32 = 0x1001;
const AUDIO_SERIAL: i32 = 0x2002;

/// Microseconds per simulated video frame (~25 fps = 40,000 us).
const VIDEO_FRAME_US: u64 = 40_000;
/// Audio sample rate in Hz (48 kHz, 960 samples = 20,000 us per frame).
const AUDIO_SAMPLE_RATE: u64 = 48_000;
const AUDIO_FRAME_SAMPLES: i64 = 960;

fn video_granule_to_us(granulepos: i64) -> Option<u64> {
    (granulepos >= 0).then_some((granulepos as u64) * VIDEO_FRAME_US)
}

fn audio_granule_to_us(granulepos: i64) -> Option<u64> {
    (granulepos >= 0).then_some((granulepos as u64) * 1_000_000 / AUDIO_SAMPLE_RATE)
}

fn build_multiplexed_stream() -> Vec<u8> {
    let mut muxer = OggMuxer::with_page_fill(2048);
    muxer.add_stream(VIDEO_SERIAL).expect("register video");
    muxer.add_stream(AUDIO_SERIAL).expect("register audio");

    // Submit codec identification and comment headers; BOS pages are queued
    // first in registration order (video BOS, then audio BOS).
    muxer
        .submit_header_packet(VIDEO_SERIAL, b"\x80theora-ident")
        .expect("video ident");
    muxer
        .submit_header_packet(VIDEO_SERIAL, b"\x81theora-comments")
        .expect("video comments");
    muxer
        .submit_header_packet(AUDIO_SERIAL, b"\x01vorbis-ident")
        .expect("audio ident");
    muxer
        .submit_header_packet(AUDIO_SERIAL, b"\x03vorbis-comments")
        .expect("audio comments");
    muxer.flush_headers();

    let mut container = Vec::new();
    while let Some(page) = muxer.next_page() {
        page.write_to(&mut container).expect("write header page");
    }

    // Multiplex 2 seconds of simulated video (50 frames) and audio (100 frames).
    let total_video_frames = 50usize;
    let total_audio_frames = 100usize;

    for v in 0..total_video_frames {
        let time_us = (v as u64 + 1) * VIDEO_FRAME_US;
        let len = if v.is_multiple_of(10) { 6_000 } else { 1_200 };
        let payload: Vec<u8> = (0..len).map(|i| ((v * 17 + i) & 0xff) as u8).collect();
        let mut pkt = Packet::new(&payload);
        pkt.granulepos = (v + 1) as i64;
        pkt.e_o_s = i64::from(v + 1 == total_video_frames);
        muxer
            .submit_packet(VIDEO_SERIAL, &pkt, time_us)
            .expect("submit video packet");

        for sub in 0..2usize {
            let a = v * 2 + sub;
            let a_granule = (a as i64 + 1) * AUDIO_FRAME_SAMPLES;
            let a_time_us = audio_granule_to_us(a_granule).unwrap();
            let a_payload: Vec<u8> = (0..480).map(|i| ((a * 13 + i) & 0xff) as u8).collect();
            let mut a_pkt = Packet::new(&a_payload);
            a_pkt.granulepos = a_granule;
            a_pkt.e_o_s = i64::from(a + 1 == total_audio_frames);
            muxer
                .submit_packet(AUDIO_SERIAL, &a_pkt, a_time_us)
                .expect("submit audio packet");
        }

        while let Some(page) = muxer.next_page() {
            page.write_to(&mut container).expect("write data page");
        }
    }

    for page in muxer.finish() {
        page.write_to(&mut container).expect("write trailing page");
    }
    container
}

fn main() {
    let container = build_multiplexed_stream();
    println!("Multiplexed Ogg stream size: {} bytes", container.len());

    // 4. Inspect end granules and seek to t = 1.20s (1,200,000 us) with `OggSeeker`.
    let mut seeker = OggSeeker::new(Cursor::new(&container));
    let end_video = seeker
        .find_end_granule(VIDEO_SERIAL)
        .expect("find video end")
        .expect("video end granule");
    let end_audio = seeker
        .find_end_granule(AUDIO_SERIAL)
        .expect("find audio end")
        .expect("audio end granule");
    println!("End granules -> video: {end_video} frames, audio: {end_audio} samples");

    let target_us = 1_200_000;
    let seek_hit = seeker
        .bisect_to_granule(VIDEO_SERIAL, target_us, video_granule_to_us)
        .expect("bisect video stream");
    println!(
        "Seek to {target_us} us -> byte_offset={}, matched_granule={:?}, matched_key={:?}",
        seek_hit.byte_offset, seek_hit.granulepos, seek_hit.key
    );

    // 5. Resume demultiplexing directly from the sought reader position!
    let mut demuxer = OggDemuxer::new();
    let mut resumed_video_packets = 0usize;
    let mut resumed_audio_packets = 0usize;
    loop {
        let n = demuxer
            .read_from(seeker.reader_mut(), 4096)
            .expect("read sought stream");
        while let Some((serial, out)) = demuxer.next_packet() {
            if let PacketOut::Packet(_pkt) = out {
                if serial == VIDEO_SERIAL {
                    resumed_video_packets += 1;
                } else if serial == AUDIO_SERIAL {
                    resumed_audio_packets += 1;
                }
            }
        }
        if n == 0 {
            break;
        }
    }
    println!(
        "Decoded after seek -> {resumed_video_packets} video packets, {resumed_audio_packets} audio packets"
    );
}
