//! Generic byte-accurate seeking and page scanning over seekable Ogg streams
//! (`R: std::io::Read + std::io::Seek`).
//!
//! This module provides both standalone functions ([`scan_next_page`],
//! [`find_end_granule`], [`bisect_to_granule`]) and a stateful [`OggSeeker`]
//! wrapper that reuses an internal [`SyncState`] across operations.

use crate::framing::{Page, SyncState};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};

/// Chunk size used when feeding bytes from a reader into [`SyncState`].
const SCAN_READ_CHUNK: usize = 8192;

/// Backward step size (64 KiB, slightly above the 65,307-byte maximum Ogg page
/// size) used by [`find_end_granule`].
const END_SCAN_STEP: u64 = 65_536;

/// Remaining byte span threshold below which [`bisect_to_granule`] switches
/// from binary search to a bounded linear scan.
const BISECT_LINEAR_THRESHOLD: u64 = 65_536;

/// Hard upper bound on binary search iterations (sufficient for `2^64` bytes).
const MAX_BISECT_ITERATIONS: usize = 64;

/// Errors returned by Ogg stream scanning and seeking operations.
#[derive(Debug)]
pub enum SeekError {
    /// An I/O error occurred while reading from or seeking the underlying stream.
    Io(std::io::Error),
    /// The input contains no valid Ogg pages or has a corrupt container structure.
    CorruptStream,
    /// Valid Ogg pages were present, but none belonged to the requested `serialno`.
    StreamNotFound,
}

impl fmt::Display for SeekError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error while seeking Ogg stream: {err}"),
            Self::CorruptStream => f.write_str("corrupt or non-Ogg stream"),
            Self::StreamNotFound => f.write_str("requested Ogg logical stream serial not found"),
        }
    }
}

impl std::error::Error for SeekError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::CorruptStream | Self::StreamNotFound => None,
        }
    }
}

impl From<std::io::Error> for SeekError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// An owned Ogg page (`header` + `body`) yielded by [`scan_next_page`] and
/// [`SeekResult`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OwnedPage {
    /// The encoded page header (27-byte header plus segment table).
    pub header: Vec<u8>,
    /// The encoded page body.
    pub body: Vec<u8>,
}

impl OwnedPage {
    /// Copies a borrowed [`Page`] into an [`OwnedPage`].
    #[must_use]
    pub fn from_page(page: &Page<'_>) -> Self {
        Self {
            header: page.header.to_vec(),
            body: page.body.to_vec(),
        }
    }

    /// Borrows this page as a [`Page`] slice view.
    #[must_use]
    pub fn as_page(&self) -> Page<'_> {
        Page {
            header: &self.header,
            body: &self.body,
        }
    }

    /// Concatenates `header` and `body` into a single byte vector.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.byte_len());
        out.extend_from_slice(&self.header);
        out.extend_from_slice(&self.body);
        out
    }

    /// Returns the total encoded length of this page (`header.len() + body.len()`).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.header.len() + self.body.len()
    }

    /// Stream structure version (`ogg_page_version`).
    #[must_use]
    pub fn version(&self) -> i32 {
        self.as_page().version()
    }

    /// Whether this page begins with a continued packet (`ogg_page_continued`).
    #[must_use]
    pub fn continued(&self) -> bool {
        self.as_page().continued()
    }

    /// Whether this page is the beginning of its logical stream (`ogg_page_bos`).
    #[must_use]
    pub fn bos(&self) -> bool {
        self.as_page().bos()
    }

    /// Whether this page is the end of its logical stream (`ogg_page_eos`).
    #[must_use]
    pub fn eos(&self) -> bool {
        self.as_page().eos()
    }

    /// Granule position recorded on this page (`ogg_page_granulepos`).
    #[must_use]
    pub fn granulepos(&self) -> i64 {
        self.as_page().granulepos()
    }

    /// Serial number of the logical stream this page belongs to (`ogg_page_serialno`).
    #[must_use]
    pub fn serialno(&self) -> i32 {
        self.as_page().serialno()
    }

    /// Sequence number of this page in its logical stream (`ogg_page_pageno`).
    #[must_use]
    pub fn pageno(&self) -> i64 {
        self.as_page().pageno()
    }

    /// Count of packets completing on this page (`ogg_page_packets`).
    #[must_use]
    pub fn packets(&self) -> i32 {
        self.as_page().packets()
    }

    /// Writes `header` followed by `body` to `writer`.
    ///
    /// # Errors
    ///
    /// Returns any I/O error reported by `writer`.
    pub fn write_to<W: std::io::Write>(&self, writer: &mut W) -> std::io::Result<()> {
        self.as_page().write_to(writer)
    }
}

/// Outcome of [`bisect_to_granule`] (and [`OggSeeker::bisect_to_granule`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeekResult {
    /// Exact byte offset in the stream to resume reading from (and where
    /// `reader` is positioned upon return).
    ///
    /// When a page of `serialno` with `key_of_granule(granulepos) <= target_key`
    /// exists, this is the exact start offset of that page so that packets on
    /// (or spanning out of) that page are decoded cleanly without gaps. When
    /// `target_key` precedes every keyed page of `serialno`, this is the start
    /// offset of the earliest discovered page of `serialno`.
    pub byte_offset: u64,
    /// Exact byte offset immediately following `page` (or equal to
    /// `byte_offset` when `page` is `None`).
    pub next_page_offset: u64,
    /// Granule position of the matched page, if any page satisfied
    /// `key_of_granule(granulepos) <= target_key`.
    pub granulepos: Option<i64>,
    /// Mapped key `key_of_granule(granulepos)` of the matched page, if found.
    pub key: Option<u64>,
    /// Owned copy of the last page of `serialno` whose
    /// `key_of_granule(granulepos) <= target_key`, if found.
    pub page: Option<OwnedPage>,
}

/// Scans forward using [`SyncState::pageseek`] to find the next valid,
/// checksum-verified Ogg page, returning `(page_start_offset, owned_page)` or
/// `Ok(None)` at physical EOF.
///
/// If `reader` was manually sought to a new position since `sync` was last
/// used, call [`SyncState::reset`] before calling `scan_next_page` so buffered
/// bytes from the previous position are discarded.
///
/// # Errors
///
/// Returns [`SeekError::Io`] if reading or querying stream position fails.
pub fn scan_next_page<R: Read + Seek>(
    reader: &mut R,
    sync: &mut SyncState,
) -> Result<Option<(u64, OwnedPage)>, SeekError> {
    let reader_pos = reader.stream_position()?;
    let buffered = sync.buffered_bytes() as u64;
    let mut cursor_offset = reader_pos.saturating_sub(buffered);

    loop {
        match sync.pageseek() {
            (ret, Some(page)) if ret > 0 => {
                return Ok(Some((cursor_offset, OwnedPage::from_page(&page))));
            }
            (ret, _) if ret < 0 => {
                cursor_offset = cursor_offset.saturating_add((-ret) as u64);
                continue;
            }
            _ => {}
        }

        let n = sync.read_from(reader, SCAN_READ_CHUNK)?;
        if n == 0 {
            if sync.buffered_bytes() < 27 {
                sync.reset();
                return Ok(None);
            }
            // At physical EOF, the candidate `"OggS"` at `cursor_offset` claims
            // more bytes than exist in the file; skip past it to recover any
            // valid smaller page before EOF.
            let skipped = sync.skip_eof_candidate();
            cursor_offset = cursor_offset.saturating_add(skipped as u64);
        }
    }
}

/// Seeks backwards from EOF in chunks to locate the last page belonging to
/// `serialno` whose `granulepos >= 0`.
///
/// Returns `Ok(Some(granulepos))` when found, or `Ok(None)` if pages for
/// `serialno` exist in the file but all carry `granulepos < 0`.
///
/// # Errors
///
/// Returns [`SeekError::Io`] on I/O failure, [`SeekError::CorruptStream`] if
/// the file contains no valid Ogg pages at all, or
/// [`SeekError::StreamNotFound`] if no page in the file has `serialno`.
pub fn find_end_granule<R: Read + Seek>(
    reader: &mut R,
    serialno: i32,
) -> Result<Option<i64>, SeekError> {
    let mut sync = SyncState::new();
    find_end_granule_with_sync(reader, &mut sync, serialno)
}

fn find_end_granule_with_sync<R: Read + Seek>(
    reader: &mut R,
    sync: &mut SyncState,
    serialno: i32,
) -> Result<Option<i64>, SeekError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len == 0 {
        return Err(SeekError::CorruptStream);
    }

    let mut window_end_anchor = file_len;
    let mut cutoff = file_len;
    let mut any_valid_page = false;
    let mut any_serial_page = false;

    loop {
        let window_start = window_end_anchor.saturating_sub(END_SCAN_STEP);
        reader.seek(SeekFrom::Start(window_start))?;
        sync.reset();

        let mut first_synced_in_window: Option<u64> = None;
        let mut last_granule_in_window: Option<i64> = None;

        while let Some((page_offset, page)) = scan_next_page(reader, sync)? {
            any_valid_page = true;
            if first_synced_in_window.is_none() {
                first_synced_in_window = Some(page_offset);
            }
            if page_offset >= cutoff {
                break;
            }
            if page.serialno() == serialno {
                any_serial_page = true;
                let gp = page.granulepos();
                if gp >= 0 {
                    last_granule_in_window = Some(gp);
                }
            }
        }

        if let Some(gp) = last_granule_in_window {
            return Ok(Some(gp));
        }

        if window_start == 0 {
            break;
        }

        if let Some(first_off) = first_synced_in_window
            && first_off < cutoff
        {
            cutoff = first_off;
        }
        window_end_anchor = window_start;
    }

    if !any_valid_page {
        Err(SeekError::CorruptStream)
    } else if !any_serial_page {
        Err(SeekError::StreamNotFound)
    } else {
        Ok(None)
    }
}

/// Performs a bounded binary search over byte offsets using
/// [`SyncState::pageseek`] to locate the last page of `serialno` whose
/// `key_of_granule(page.granulepos())` yields `Some(key)` with
/// `key <= target_key`.
///
/// Multi-stream Ogg files (such as interleaved video + audio) and continuation
/// pages (`granulepos == -1`, for which `key_of_granule` typically returns
/// `None`) are handled cleanly. Before returning `Ok(result)`, `reader` is
/// positioned at `result.byte_offset`.
///
/// # Errors
///
/// Returns [`SeekError::Io`] on I/O failure, [`SeekError::CorruptStream`] if
/// the stream contains no valid Ogg pages, or [`SeekError::StreamNotFound`] if
/// no pages belonging to `serialno` exist in the stream.
pub fn bisect_to_granule<R, F>(
    reader: &mut R,
    serialno: i32,
    target_key: u64,
    key_of_granule: F,
) -> Result<SeekResult, SeekError>
where
    R: Read + Seek,
    F: Fn(i64) -> Option<u64>,
{
    let mut sync = SyncState::new();
    bisect_to_granule_with_sync(reader, &mut sync, serialno, target_key, key_of_granule)
}

#[allow(clippy::too_many_lines)]
fn bisect_to_granule_with_sync<R, F>(
    reader: &mut R,
    sync: &mut SyncState,
    serialno: i32,
    target_key: u64,
    key_of_granule: F,
) -> Result<SeekResult, SeekError>
where
    R: Read + Seek,
    F: Fn(i64) -> Option<u64>,
{
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len == 0 {
        return Err(SeekError::CorruptStream);
    }

    let mut low = 0u64;
    let mut high = file_len;
    let mut any_valid_page = false;
    let mut found_serial = false;
    let mut earliest_serial_offset: Option<u64> = None;
    let mut best: Option<(u64, u64, OwnedPage)> = None; // (page_offset, key, page)

    for _ in 0..MAX_BISECT_ITERATIONS {
        if high.saturating_sub(low) <= BISECT_LINEAR_THRESHOLD {
            break;
        }
        let mid = low + (high - low) / 2;
        reader.seek(SeekFrom::Start(mid))?;
        sync.reset();

        let mut decision: Option<(u64, u64, OwnedPage)> = None;
        while let Some((page_offset, page)) = scan_next_page(reader, sync)? {
            any_valid_page = true;
            if page_offset >= high {
                break;
            }
            if page.serialno() == serialno {
                found_serial = true;
                earliest_serial_offset =
                    Some(earliest_serial_offset.map_or(page_offset, |prev| prev.min(page_offset)));
                if let Some(key) = key_of_granule(page.granulepos()) {
                    decision = Some((page_offset, key, page));
                    break;
                }
            }
        }

        match decision {
            Some((page_offset, key, page)) if key <= target_key => {
                let next_off = (page_offset + page.byte_len() as u64).min(high);
                if best
                    .as_ref()
                    .is_none_or(|(prev_off, _, _)| page_offset >= *prev_off)
                {
                    best = Some((page_offset, key, page));
                }
                low = next_off;
            }
            Some(_) | None => {
                // Either the first keyed page of `serialno` in `[mid, high)` already
                // exceeds `target_key`, or no keyed page of `serialno` started in
                // `[mid, high)`. Any valid match not yet recorded must start in `[low, mid)`.
                high = mid;
            }
        }
    }

    // Final linear pass across `[low, high)`. Note that `low` is either `0` or
    // the exact byte offset immediately after a previously verified page.
    if low < high {
        reader.seek(SeekFrom::Start(low))?;
        sync.reset();
        while let Some((page_offset, page)) = scan_next_page(reader, sync)? {
            any_valid_page = true;
            if page_offset >= high {
                break;
            }
            if page.serialno() == serialno {
                found_serial = true;
                earliest_serial_offset =
                    Some(earliest_serial_offset.map_or(page_offset, |prev| prev.min(page_offset)));
                if let Some(key) = key_of_granule(page.granulepos()) {
                    if key <= target_key {
                        if best
                            .as_ref()
                            .is_none_or(|(prev_off, _, _)| page_offset >= *prev_off)
                        {
                            best = Some((page_offset, key, page));
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }

    // If `best` is still `None` and we have not yet seen `serialno` (for example
    // if `serialno` only has unkeyed `granulepos == -1` pages after `high` in a
    // chained file), verify stream presence from `high` only when needed.
    if !found_serial && high < file_len {
        // Check initial BOS headers at offset 0 first if `low > 0`.
        if low > 0 {
            reader.seek(SeekFrom::Start(0))?;
            sync.reset();
            while let Some((page_offset, page)) = scan_next_page(reader, sync)? {
                any_valid_page = true;
                if page_offset >= low || !page.bos() {
                    break;
                }
                if page.serialno() == serialno {
                    found_serial = true;
                    earliest_serial_offset = Some(
                        earliest_serial_offset.map_or(page_offset, |prev| prev.min(page_offset)),
                    );
                    break;
                }
            }
        }
    }

    if !any_valid_page {
        return Err(SeekError::CorruptStream);
    }
    if !found_serial {
        return Err(SeekError::StreamNotFound);
    }

    let result = if let Some((page_offset, key, page)) = best {
        let next_page_offset = page_offset + page.byte_len() as u64;
        let granulepos = page.granulepos();
        SeekResult {
            byte_offset: page_offset,
            next_page_offset,
            granulepos: Some(granulepos),
            key: Some(key),
            page: Some(page),
        }
    } else {
        let start_offset = earliest_serial_offset.unwrap_or(0);
        SeekResult {
            byte_offset: start_offset,
            next_page_offset: start_offset,
            granulepos: None,
            key: None,
            page: None,
        }
    };

    reader.seek(SeekFrom::Start(result.byte_offset))?;
    sync.reset();
    Ok(result)
}

/// Stateful Ogg stream seeker over `R: Read + Seek` that reuses an internal
/// [`SyncState`] across page scans and binary-search seeks.
#[derive(Clone, Debug)]
pub struct OggSeeker<R> {
    reader: R,
    sync: SyncState,
}

impl<R: Read + Seek> OggSeeker<R> {
    /// Wraps `reader` in a new [`OggSeeker`] with an empty [`SyncState`].
    #[must_use]
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            sync: SyncState::new(),
        }
    }

    /// Consumes the seeker and returns the underlying reader.
    #[must_use]
    pub fn into_inner(self) -> R {
        self.reader
    }

    /// Returns a shared reference to the underlying reader.
    #[must_use]
    pub fn reader(&self) -> &R {
        &self.reader
    }

    /// Returns a mutable reference to the underlying reader.
    ///
    /// If you seek the reader directly via this reference, call
    /// [`reset`](Self::reset) afterwards so the internal [`SyncState`] discards
    /// any previously buffered bytes.
    #[must_use]
    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    /// Returns a shared reference to the internal [`SyncState`].
    #[must_use]
    pub fn sync(&self) -> &SyncState {
        &self.sync
    }

    /// Resets the internal [`SyncState`], discarding any buffered bytes.
    pub fn reset(&mut self) {
        self.sync.reset();
    }

    /// Seeks the underlying reader to `byte_offset` from the start of the
    /// stream and resets the internal [`SyncState`].
    ///
    /// # Errors
    ///
    /// Returns [`SeekError::Io`] if seeking fails.
    pub fn seek_to_offset(&mut self, byte_offset: u64) -> Result<u64, SeekError> {
        let pos = self.reader.seek(SeekFrom::Start(byte_offset))?;
        self.sync.reset();
        Ok(pos)
    }

    /// Scans forward from the current stream position to the next valid Ogg
    /// page, returning `(page_start_offset, owned_page)` or `Ok(None)` at EOF.
    ///
    /// # Errors
    ///
    /// Returns [`SeekError::Io`] on I/O failure.
    pub fn scan_next_page(&mut self) -> Result<Option<(u64, OwnedPage)>, SeekError> {
        scan_next_page(&mut self.reader, &mut self.sync)
    }

    /// Finds the last `granulepos >= 0` of `serialno` near EOF using backward
    /// chunked scanning.
    ///
    /// # Errors
    ///
    /// Returns [`SeekError::Io`], [`SeekError::CorruptStream`], or
    /// [`SeekError::StreamNotFound`].
    pub fn find_end_granule(&mut self, serialno: i32) -> Result<Option<i64>, SeekError> {
        find_end_granule_with_sync(&mut self.reader, &mut self.sync, serialno)
    }

    /// Bisects the stream to locate the last page of `serialno` whose
    /// `key_of_granule(granulepos) <= target_key`, positioning the reader at
    /// [`SeekResult::byte_offset`] with a freshly reset [`SyncState`].
    ///
    /// # Errors
    ///
    /// Returns [`SeekError::Io`], [`SeekError::CorruptStream`], or
    /// [`SeekError::StreamNotFound`].
    pub fn bisect_to_granule<F>(
        &mut self,
        serialno: i32,
        target_key: u64,
        key_of_granule: F,
    ) -> Result<SeekResult, SeekError>
    where
        F: Fn(i64) -> Option<u64>,
    {
        bisect_to_granule_with_sync(
            &mut self.reader,
            &mut self.sync,
            serialno,
            target_key,
            key_of_granule,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::OggDemuxer;
    use crate::framing::{Packet, PacketOut, StreamState};
    use crate::mux::OggMuxer;
    use std::io::Cursor;

    struct MultistreamFixture {
        bytes: Vec<u8>,
        video_pages: Vec<(u64, i64)>,
        audio_pages: Vec<(u64, i64)>,
    }

    fn build_multistream_test_file() -> MultistreamFixture {
        const VIDEO: i32 = 100;
        const AUDIO: i32 = 200;

        let mut muxer = OggMuxer::with_page_fill(1024);
        muxer.add_stream(VIDEO).unwrap();
        muxer.add_stream(AUDIO).unwrap();

        muxer
            .submit_header_packet(VIDEO, b"\x80theora-hdr")
            .unwrap();
        muxer
            .submit_header_packet(VIDEO, b"\x81theora-cmt")
            .unwrap();
        muxer
            .submit_header_packet(AUDIO, b"\x01vorbis-hdr")
            .unwrap();
        muxer
            .submit_header_packet(AUDIO, b"\x03vorbis-cmt")
            .unwrap();
        muxer.flush_headers();

        // Build ~350 KB multi-stream container (> 5x 64 KB bisect threshold) so
        // both backward chunked scanning and multi-step binary search are exercised!
        for i in 0..80usize {
            let v_granule = (i as i64 + 1) * 10;
            let v_time_us = (i as u64 + 1) * 40_000;
            let v_len = if i.is_multiple_of(10) { 9_000 } else { 1_800 };
            let v_body: Vec<u8> = (0..v_len)
                .map(|k| ((i * 29 + k * 7) & 0xff) as u8)
                .collect();
            let mut v_pkt = Packet::new(&v_body);
            v_pkt.granulepos = v_granule;
            v_pkt.e_o_s = i64::from(i + 1 == 80);
            muxer.submit_packet(VIDEO, &v_pkt, v_time_us).unwrap();

            for sub in 0..2usize {
                let a_idx = i * 2 + sub;
                let a_granule = (a_idx as i64 + 1) * 960;
                let a_time_us = (a_idx as u64 + 1) * 20_000;
                let a_body: Vec<u8> = (0..700)
                    .map(|k| ((a_idx * 17 + k * 3 + 1) & 0xff) as u8)
                    .collect();
                let mut a_pkt = Packet::new(&a_body);
                a_pkt.granulepos = a_granule;
                a_pkt.e_o_s = i64::from(a_idx + 1 == 160);
                muxer.submit_packet(AUDIO, &a_pkt, a_time_us).unwrap();
            }
        }

        let pages = muxer.finish();
        let mut bytes = Vec::new();
        let mut video_pages = Vec::new();
        let mut audio_pages = Vec::new();

        for p in pages {
            let offset = bytes.len() as u64;
            let gp = p.as_page().granulepos();
            if p.serialno == VIDEO && gp >= 0 {
                video_pages.push((offset, gp));
            } else if p.serialno == AUDIO && gp >= 0 {
                audio_pages.push((offset, gp));
            }
            bytes.extend_from_slice(&p.to_bytes());
        }
        assert!(bytes.len() > 250_000);
        MultistreamFixture {
            bytes,
            video_pages,
            audio_pages,
        }
    }

    #[test]
    fn scan_next_page_reports_exact_offsets_and_resyncs_mid_page() {
        let fixture = build_multistream_test_file();
        let file = &fixture.bytes;
        let mut seeker = OggSeeker::new(Cursor::new(file));

        let mut scanned_video = Vec::new();
        let mut scanned_audio = Vec::new();
        while let Some((offset, page)) = seeker.scan_next_page().unwrap() {
            assert_eq!(
                &file[offset as usize..offset as usize + page.byte_len()],
                page.to_bytes().as_slice()
            );
            if page.serialno() == 100 && page.granulepos() >= 0 {
                scanned_video.push((offset, page.granulepos()));
            } else if page.serialno() == 200 && page.granulepos() >= 0 {
                scanned_audio.push((offset, page.granulepos()));
            }
        }
        assert_eq!(scanned_video, fixture.video_pages);
        assert_eq!(scanned_audio, fixture.audio_pages);

        // Seek right into the middle of an arbitrary byte offset and confirm
        // `scan_next_page` resyncs to the exact next page start!
        let probe_pos = (file.len() / 3) as u64;
        seeker.seek_to_offset(probe_pos).unwrap();
        let (synced_offset, synced_page) = seeker.scan_next_page().unwrap().unwrap();
        assert!(synced_offset >= probe_pos);
        assert_eq!(
            &file[synced_offset as usize..synced_offset as usize + synced_page.byte_len()],
            synced_page.to_bytes().as_slice()
        );
    }

    #[test]
    fn find_end_granule_multistream_and_errors() {
        let fixture = build_multistream_test_file();
        let mut cursor = Cursor::new(&fixture.bytes);

        assert_eq!(
            find_end_granule(&mut cursor, 100).unwrap(),
            Some(fixture.video_pages.last().unwrap().1)
        );
        assert_eq!(
            find_end_granule(&mut cursor, 200).unwrap(),
            Some(fixture.audio_pages.last().unwrap().1)
        );
        assert!(matches!(
            find_end_granule(&mut cursor, 999),
            Err(SeekError::StreamNotFound)
        ));

        let mut empty = Cursor::new(Vec::<u8>::new());
        assert!(matches!(
            find_end_granule(&mut empty, 100),
            Err(SeekError::CorruptStream)
        ));

        let mut garbage = Cursor::new(vec![0x55u8; 200_000]);
        assert!(matches!(
            find_end_granule(&mut garbage, 100),
            Err(SeekError::CorruptStream)
        ));
    }

    #[test]
    fn bisect_to_granule_matches_oracle_across_all_targets() {
        let fixture = build_multistream_test_file();
        let mut seeker = OggSeeker::new(Cursor::new(&fixture.bytes));

        // Check video targets across the entire file: 0, exact granules, midpoints, past end.
        for target in [0u64, 1, 15, 100, 335, 500, 790, 800, 9999] {
            let expected = fixture
                .video_pages
                .iter()
                .copied()
                .rfind(|&(_, gp)| (gp as u64) <= target)
                .unwrap();

            let res = seeker
                .bisect_to_granule(100, target, |gp| (gp >= 0).then_some(gp as u64))
                .unwrap();
            assert_eq!(res.byte_offset, expected.0, "video target={target}");
            assert_eq!(res.granulepos, Some(expected.1), "video target={target}");
            assert_eq!(res.key, Some(expected.1 as u64), "video target={target}");

            // Confirm `seeker` is already positioned at `res.byte_offset` so
            // `scan_next_page` yields that exact page!
            let (next_off, next_page) = seeker.scan_next_page().unwrap().unwrap();
            assert_eq!(next_off, expected.0);
            assert_eq!(next_page.granulepos(), expected.1);
        }

        // Check audio targets as well, plus resuming demuxing from `byte_offset`!
        for target in [0u64, 960, 25_000, 77_000, 153_600, 500_000] {
            let expected = fixture
                .audio_pages
                .iter()
                .copied()
                .rfind(|&(_, gp)| (gp as u64) <= target)
                .unwrap();

            let res = seeker
                .bisect_to_granule(200, target, |gp| (gp >= 0).then_some(gp as u64))
                .unwrap();
            assert_eq!(res.byte_offset, expected.0, "audio target={target}");
            assert_eq!(res.granulepos, Some(expected.1), "audio target={target}");

            // Resume decoding with `OggDemuxer` right from `seeker.reader_mut()`!
            let mut demux = OggDemuxer::new();
            let mut saw_audio_packet = false;
            while !saw_audio_packet {
                let n = demux.read_from(seeker.reader_mut(), 4096).unwrap();
                while let Some((serial, out)) = demux.next_packet() {
                    if serial == 200
                        && let PacketOut::Packet(pkt) = out
                        && pkt.granulepos >= 0
                    {
                        assert!(pkt.granulepos >= expected.1);
                        saw_audio_packet = true;
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            assert!(saw_audio_packet);
        }

        // Target smaller than every positive-granule page when `gp == 0` is excluded:
        let before_first = seeker
            .bisect_to_granule(100, 5, |gp| (gp > 0).then_some(gp as u64))
            .unwrap();
        assert_eq!(before_first.page, None);
        assert_eq!(before_first.granulepos, None);
        assert_eq!(before_first.byte_offset, 0);

        // Non-existent stream returns `StreamNotFound`.
        assert!(matches!(
            seeker.bisect_to_granule(777, 10, |gp| (gp >= 0).then_some(gp as u64)),
            Err(SeekError::StreamNotFound)
        ));
    }

    #[test]
    fn scan_next_page_recovers_past_bogus_oggs_near_eof() {
        let mut s = StreamState::new(42);
        assert_eq!(s.packetin(&Packet::new(b"bos")), 0);
        let p0 = s.flush().unwrap();
        let b0 = [p0.header, p0.body].concat();

        let mut eos = Packet::new(b"eos");
        eos.granulepos = 777;
        eos.e_o_s = 1;
        assert_eq!(s.packetin(&eos), 0);
        let p1 = s.flush().unwrap();
        let b1 = [p1.header, p1.body].concat();

        let mut bogus = vec![0u8; 27 + 150];
        bogus[..4].copy_from_slice(b"OggS");
        bogus[26] = 150;
        bogus[27..].fill(255);

        let mut raw = Vec::new();
        raw.extend_from_slice(&b0);
        let bogus_len = bogus.len();
        raw.extend_from_slice(&bogus);
        let expected_eos_offset = (b0.len() + bogus_len) as u64;
        raw.extend_from_slice(&b1);

        let mut cursor = Cursor::new(raw);
        let mut sync = SyncState::new();
        let (off0, got0) = scan_next_page(&mut cursor, &mut sync).unwrap().unwrap();
        assert_eq!(off0, 0);
        assert!(got0.bos());

        let (off1, got1) = scan_next_page(&mut cursor, &mut sync).unwrap().unwrap();
        assert_eq!(off1, expected_eos_offset);
        assert_eq!(got1.granulepos(), 777);
        assert!(scan_next_page(&mut cursor, &mut sync).unwrap().is_none());

        assert_eq!(find_end_granule(&mut cursor, 42).unwrap(), Some(777));
    }
}
