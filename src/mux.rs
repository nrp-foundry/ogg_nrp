//! Multi-stream Ogg multiplexing for concurrently interleaved bitstreams (such
//! as `.ogv` files carrying both Theora video and Vorbis audio).
//!
//! [`OggMuxer`] enforces the physical bitstream ordering required by RFC 3533:
//!
//! 1. Initial beginning-of-stream (`BOS`) identification pages of all logical
//!    streams appear first, in stream registration order.
//! 2. Remaining secondary header pages (such as comment and setup headers) are
//!    flushed next in stream registration order before any data pages begin.
//! 3. Data pages across streams are emitted in lowest-`sort_key` order (for
//!    example microseconds or scaled granule timestamps), breaking ties by
//!    stream registration order and packet submission sequence.

use crate::framing::{Packet, Page, StreamState};
use alloc::collections::{BinaryHeap, VecDeque};
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;

/// Default nominal page fill threshold in bytes (matching `libogg`'s 4096-byte
/// `ogg_stream_pageout` target).
const DEFAULT_PAGE_FILL: i32 = 4096;

/// Errors returned by [`OggMuxer`] when registering streams or submitting
/// packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MuxError {
    /// A logical stream with this `serialno` has already been registered.
    DuplicateStream(i32),
    /// No logical stream with this `serialno` is registered in the muxer.
    StreamNotFound(i32),
    /// Stream registration or header packet submission was attempted after
    /// headers were already finalized.
    HeadersAlreadyFlushed,
    /// A packet was submitted to a stream that has already reached end-of-stream.
    StreamEnded(i32),
    /// The underlying [`StreamState`] rejected the packet (for example if it
    /// exceeds `libogg`'s maximum stream storage).
    PacketRejected,
}

impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::DuplicateStream(serialno) => {
                write!(f, "duplicate Ogg logical stream serial number {serialno}")
            }
            Self::StreamNotFound(serialno) => {
                write!(f, "unknown Ogg logical stream serial number {serialno}")
            }
            Self::HeadersAlreadyFlushed => f.write_str(
                "cannot register streams or submit header packets after flushing headers",
            ),
            Self::StreamEnded(serialno) => {
                write!(
                    f,
                    "cannot submit packet to ended Ogg logical stream {serialno}"
                )
            }
            Self::PacketRejected => f.write_str("packet rejected by Ogg StreamState"),
        }
    }
}

impl core::error::Error for MuxError {}

/// An owned Ogg page emitted by [`OggMuxer`], tagged with its stream serial
/// number and multiplexing sort key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MuxPage {
    /// The encoded page header (27-byte Ogg header plus segment table).
    pub header: Vec<u8>,
    /// The encoded page body containing laced packet segments.
    pub body: Vec<u8>,
    /// Logical stream serial number that produced this page.
    pub serialno: i32,
    /// Monotonic sort key assigned to this page (`0` for header pages).
    pub sort_key: u64,
}

impl MuxPage {
    fn from_page(page: &Page<'_>, serialno: i32, sort_key: u64) -> Self {
        Self {
            header: page.header.to_vec(),
            body: page.body.to_vec(),
            serialno,
            sort_key,
        }
    }

    /// Borrows this owned page as a [`Page`] slice view.
    #[must_use]
    pub fn as_page(&self) -> Page<'_> {
        Page {
            header: &self.header,
            body: &self.body,
        }
    }

    /// Concatenates `header` and `body` into a single contiguous byte vector.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.header.len() + self.body.len());
        bytes.extend_from_slice(&self.header);
        bytes.extend_from_slice(&self.body);
        bytes
    }

    /// Total encoded byte length (`header.len() + body.len()`).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.header.len() + self.body.len()
    }

    /// Writes `header` followed by `body` to `writer`.
    ///
    /// # Errors
    ///
    /// Returns any I/O error reported by `writer`.
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    pub fn write_to<W: std::io::Write>(&self, writer: &mut W) -> std::io::Result<()> {
        self.as_page().write_to(writer)
    }
}

#[derive(Clone, Debug)]
struct QueuedPage {
    sort_key: u64,
    reg_index: usize,
    seq: u64,
    page: MuxPage,
}

impl PartialEq for QueuedPage {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueuedPage {}

impl PartialOrd for QueuedPage {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedPage {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering so `BinaryHeap::pop` yields the lowest `sort_key`
        // first, breaking ties by stream registration order and sequence number.
        (other.sort_key, other.reg_index, other.seq).cmp(&(self.sort_key, self.reg_index, self.seq))
    }
}

#[derive(Clone, Debug)]
struct MuxStream {
    serialno: i32,
    state: StreamState,
    has_bos: bool,
    bos_pages: Vec<MuxPage>,
    secondary_header_pages: Vec<MuxPage>,
    last_sort_key: u64,
}

impl MuxStream {
    fn new(serialno: i32) -> Self {
        Self {
            serialno,
            state: StreamState::new(serialno),
            has_bos: false,
            bos_pages: Vec::new(),
            secondary_header_pages: Vec::new(),
            last_sort_key: 0,
        }
    }
}

/// A multi-stream Ogg multiplexer that orders header pages by stream
/// registration order and interleaves data pages in lowest-`sort_key` order.
///
/// # Example
///
/// ```
/// use ogg_nrp::{OggDemuxer, OggMuxer, Packet};
///
/// let mut muxer = OggMuxer::new();
/// muxer.add_stream(1).unwrap();
/// muxer.add_stream(2).unwrap();
///
/// muxer.submit_header_packet(1, b"video-bos").unwrap();
/// muxer.submit_header_packet(2, b"audio-bos").unwrap();
/// muxer.flush_headers();
///
/// let mut v_pkt = Packet::new(b"video-frame");
/// v_pkt.granulepos = 1;
/// v_pkt.e_o_s = 1;
/// muxer.submit_packet(1, &v_pkt, 33_333).unwrap();
///
/// let mut a_pkt = Packet::new(b"audio-frame");
/// a_pkt.granulepos = 960;
/// a_pkt.e_o_s = 1;
/// muxer.submit_packet(2, &a_pkt, 20_000).unwrap();
///
/// let mut file = Vec::new();
/// for page in muxer.finish() {
///     file.extend_from_slice(&page.to_bytes());
/// }
///
/// let mut demuxer = OggDemuxer::new();
/// demuxer.write(&file);
/// assert!(demuxer.next_packet().is_some());
/// ```
#[derive(Clone, Debug)]
pub struct OggMuxer {
    streams: Vec<MuxStream>,
    header_queue: VecDeque<MuxPage>,
    page_heap: BinaryHeap<QueuedPage>,
    headers_flushed: bool,
    has_staged_headers: bool,
    next_seq: u64,
    page_fill: i32,
}

impl Default for OggMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl OggMuxer {
    /// Creates a new multi-stream multiplexer using `libogg`'s default 4096-byte
    /// nominal page fill size.
    #[must_use]
    pub fn new() -> Self {
        Self::with_page_fill(DEFAULT_PAGE_FILL)
    }

    /// Creates a new multi-stream multiplexer with a custom nominal `page_fill`
    /// threshold in bytes (negative values are clamped to `0`).
    #[must_use]
    pub fn with_page_fill(page_fill: i32) -> Self {
        Self {
            streams: Vec::new(),
            header_queue: VecDeque::new(),
            page_heap: BinaryHeap::new(),
            headers_flushed: false,
            has_staged_headers: false,
            next_seq: 0,
            page_fill: page_fill.max(0),
        }
    }

    /// Registers a new logical stream identified by `serialno`.
    ///
    /// Streams must be registered before [`flush_headers`](Self::flush_headers)
    /// or data packet submission; their `BOS` pages will be emitted in the exact
    /// order in which [`add_stream`](Self::add_stream) was called.
    ///
    /// # Errors
    ///
    /// Returns [`MuxError::DuplicateStream`] if `serialno` is already
    /// registered, or [`MuxError::HeadersAlreadyFlushed`] if headers have
    /// already been finalized.
    pub fn add_stream(&mut self, serialno: i32) -> Result<(), MuxError> {
        if self.headers_flushed {
            return Err(MuxError::HeadersAlreadyFlushed);
        }
        if self.find_stream(serialno).is_some() {
            return Err(MuxError::DuplicateStream(serialno));
        }
        self.streams.push(MuxStream::new(serialno));
        Ok(())
    }

    /// Submits a codec header packet (`granulepos = 0`) for `serialno`.
    ///
    /// The first header packet submitted to a stream produces its initial `BOS`
    /// page; any additional header packets (such as comment and setup headers)
    /// are staged as secondary headers and flushed cleanly before data packets
    /// when [`flush_headers`](Self::flush_headers) is called.
    ///
    /// # Errors
    ///
    /// Returns [`MuxError::StreamNotFound`] if `serialno` is not registered,
    /// [`MuxError::HeadersAlreadyFlushed`] if headers were already finalized,
    /// [`MuxError::StreamEnded`] if the stream has ended, or
    /// [`MuxError::PacketRejected`] if `data` exceeds stream storage limits.
    pub fn submit_header_packet(&mut self, serialno: i32, data: &[u8]) -> Result<(), MuxError> {
        if self.headers_flushed {
            return Err(MuxError::HeadersAlreadyFlushed);
        }
        let idx = self
            .find_stream(serialno)
            .ok_or(MuxError::StreamNotFound(serialno))?;
        if self.streams[idx].state.eos() {
            return Err(MuxError::StreamEnded(serialno));
        }

        self.has_staged_headers = true;
        let page_fill = self.page_fill;
        let stream = &mut self.streams[idx];

        if stream.has_bos {
            let pkt = Packet {
                packet: data,
                b_o_s: 0,
                e_o_s: 0,
                granulepos: 0,
                packetno: 0,
            };
            if stream.state.packetin(&pkt) != 0 {
                return Err(MuxError::PacketRejected);
            }
            while let Some(page) = stream.state.pageout_fill(page_fill) {
                stream
                    .secondary_header_pages
                    .push(MuxPage::from_page(&page, serialno, 0));
            }
        } else {
            let pkt = Packet {
                packet: data,
                b_o_s: 1,
                e_o_s: 0,
                granulepos: 0,
                packetno: 0,
            };
            if stream.state.packetin(&pkt) != 0 {
                return Err(MuxError::PacketRejected);
            }
            while let Some(page) = stream.state.flush_fill(page_fill) {
                let owned = MuxPage::from_page(&page, serialno, 0);
                if page.bos() {
                    stream.bos_pages.push(owned);
                } else {
                    stream.secondary_header_pages.push(owned);
                }
            }
            stream.has_bos = true;
        }
        Ok(())
    }

    /// Finalizes the header phase, queuing all `BOS` pages first in stream
    /// registration order followed by all remaining flushed secondary header
    /// pages in stream registration order.
    ///
    /// Calling this method more than once has no additional effect.
    pub fn flush_headers(&mut self) {
        if self.headers_flushed {
            return;
        }
        let page_fill = self.page_fill;
        for stream in &mut self.streams {
            for page in stream.bos_pages.drain(..) {
                self.header_queue.push_back(page);
            }
        }
        for stream in &mut self.streams {
            while let Some(page) = stream.state.flush_fill(page_fill) {
                stream
                    .secondary_header_pages
                    .push(MuxPage::from_page(&page, stream.serialno, 0));
            }
            for page in stream.secondary_header_pages.drain(..) {
                self.header_queue.push_back(page);
            }
        }
        self.headers_flushed = true;
    }

    /// Submits a data packet to `serialno` tagged with `sort_key` (for example
    /// microseconds or scaled granule time).
    ///
    /// If header packets were previously staged via
    /// [`submit_header_packet`](Self::submit_header_packet) and
    /// [`flush_headers`](Self::flush_headers) has not yet been called, headers
    /// are flushed automatically first. If `sort_key` is smaller than the
    /// stream's previous sort key (for example when `packet.granulepos < 0`), it
    /// is clamped to the stream's last sort key to preserve per-stream page
    /// sequence order.
    ///
    /// # Errors
    ///
    /// Returns [`MuxError::StreamNotFound`] if `serialno` is not registered,
    /// [`MuxError::StreamEnded`] if the stream already received an `e_o_s`
    /// packet, or [`MuxError::PacketRejected`] if `packet` is rejected by
    /// [`StreamState`].
    pub fn submit_packet(
        &mut self,
        serialno: i32,
        packet: &Packet<'_>,
        sort_key: u64,
    ) -> Result<(), MuxError> {
        let idx = self
            .find_stream(serialno)
            .ok_or(MuxError::StreamNotFound(serialno))?;
        if self.streams[idx].state.eos() {
            return Err(MuxError::StreamEnded(serialno));
        }

        if !self.headers_flushed {
            if self.has_staged_headers {
                self.flush_headers();
            } else {
                self.headers_flushed = true;
            }
        }

        let effective_key = sort_key.max(self.streams[idx].last_sort_key);
        self.streams[idx].last_sort_key = effective_key;

        if self.streams[idx].state.packetin(packet) != 0 {
            return Err(MuxError::PacketRejected);
        }
        self.streams[idx].has_bos = true;

        let page_fill = self.page_fill;
        let mut produced = Vec::new();
        while let Some(page) = self.streams[idx].state.pageout_fill(page_fill) {
            produced.push(MuxPage::from_page(&page, serialno, effective_key));
        }
        for mux_page in produced {
            self.push_data_page(idx, mux_page);
        }
        Ok(())
    }

    /// Forces any buffered packet segments in `serialno` out into pages tagged
    /// with `sort_key` (clamped to at least the stream's previous sort key).
    ///
    /// # Errors
    ///
    /// Returns [`MuxError::StreamNotFound`] if `serialno` is not registered.
    pub fn flush_stream(&mut self, serialno: i32, sort_key: u64) -> Result<(), MuxError> {
        let idx = self
            .find_stream(serialno)
            .ok_or(MuxError::StreamNotFound(serialno))?;

        if !self.headers_flushed {
            if self.has_staged_headers {
                self.flush_headers();
            } else {
                self.headers_flushed = true;
            }
        }

        let effective_key = sort_key.max(self.streams[idx].last_sort_key);
        self.streams[idx].last_sort_key = effective_key;

        let page_fill = self.page_fill;
        let mut produced = Vec::new();
        while let Some(page) = self.streams[idx].state.flush_fill(page_fill) {
            produced.push(MuxPage::from_page(&page, serialno, effective_key));
        }
        for mux_page in produced {
            self.push_data_page(idx, mux_page);
        }
        Ok(())
    }

    /// Flushes any staged headers and flushes all remaining buffered packet data
    /// across every registered stream into the output queue.
    pub fn flush_all(&mut self) {
        if !self.headers_flushed {
            self.flush_headers();
        }
        let page_fill = self.page_fill;
        for idx in 0..self.streams.len() {
            let serialno = self.streams[idx].serialno;
            let key = self.streams[idx].last_sort_key;
            let mut produced = Vec::new();
            while let Some(page) = self.streams[idx].state.flush_fill(page_fill) {
                produced.push(MuxPage::from_page(&page, serialno, key));
            }
            for mux_page in produced {
                self.push_data_page(idx, mux_page);
            }
        }
    }

    /// Pops and returns the next ready [`MuxPage`], yielding queued header pages
    /// first and then data pages in lowest-`sort_key` order, or `None` if no
    /// complete page is currently queued.
    #[must_use]
    pub fn next_page(&mut self) -> Option<MuxPage> {
        if let Some(header_page) = self.header_queue.pop_front() {
            return Some(header_page);
        }
        self.page_heap.pop().map(|queued| queued.page)
    }

    /// Flushes headers and all registered streams, returning every remaining
    /// [`MuxPage`] in header order followed by lowest-`sort_key` order.
    #[must_use]
    pub fn finish(&mut self) -> Vec<MuxPage> {
        self.flush_all();
        let mut out = Vec::with_capacity(self.pending_pages());
        while let Some(page) = self.next_page() {
            out.push(page);
        }
        out
    }

    /// Returns the number of registered logical streams.
    #[must_use]
    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    /// Returns the number of completed pages currently queued for retrieval via
    /// [`next_page`](Self::next_page).
    #[must_use]
    pub fn pending_pages(&self) -> usize {
        self.header_queue.len() + self.page_heap.len()
    }

    /// Returns `true` once [`flush_headers`](Self::flush_headers) (or data
    /// packet submission) has finalized header ordering.
    #[must_use]
    pub fn headers_flushed(&self) -> bool {
        self.headers_flushed
    }

    /// Returns whether the stream with `serialno` has buffered its end-of-stream
    /// packet, or `None` if `serialno` is not registered.
    #[must_use]
    pub fn stream_eos(&self, serialno: i32) -> Option<bool> {
        self.find_stream(serialno)
            .map(|idx| self.streams[idx].state.eos())
    }

    /// Removes all registered streams and queued pages, returning the muxer to
    /// an empty state while preserving its configured `page_fill`.
    pub fn clear(&mut self) {
        self.streams.clear();
        self.header_queue.clear();
        self.page_heap.clear();
        self.headers_flushed = false;
        self.has_staged_headers = false;
        self.next_seq = 0;
    }

    fn find_stream(&self, serialno: i32) -> Option<usize> {
        self.streams.iter().position(|s| s.serialno == serialno)
    }

    fn push_data_page(&mut self, reg_index: usize, page: MuxPage) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.page_heap.push(QueuedPage {
            sort_key: page.sort_key,
            reg_index,
            seq,
            page,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::OggDemuxer;
    use alloc::vec;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn mux_and_demux_two_streams_losslessly() {
        const VIDEO_SERIAL: i32 = 0x1010;
        const AUDIO_SERIAL: i32 = 0x2020;

        let mut muxer = OggMuxer::new();
        muxer.add_stream(VIDEO_SERIAL).unwrap();
        muxer.add_stream(AUDIO_SERIAL).unwrap();
        assert_eq!(
            muxer.add_stream(VIDEO_SERIAL),
            Err(MuxError::DuplicateStream(VIDEO_SERIAL))
        );

        // Submit audio headers BEFORE video headers to verify that `OggMuxer`
        // still emits BOS and secondary headers in stream registration order!
        let audio_id = b"\x01vorbis-identification-header";
        let audio_comment = b"\x03vorbis-comment-header";
        let audio_setup: Vec<u8> = (0..3_500usize)
            .map(|i| ((i * 13 + 7) & 0xff) as u8)
            .collect();
        muxer.submit_header_packet(AUDIO_SERIAL, audio_id).unwrap();
        muxer
            .submit_header_packet(AUDIO_SERIAL, audio_comment)
            .unwrap();
        muxer
            .submit_header_packet(AUDIO_SERIAL, &audio_setup)
            .unwrap();

        let video_id = b"\x80theora-identification-header";
        let video_comment = b"\x81theora-comment-header";
        let video_setup: Vec<u8> = (0..2_200usize)
            .map(|i| ((i * 5 + 3) & 0xff) as u8)
            .collect();
        muxer.submit_header_packet(VIDEO_SERIAL, video_id).unwrap();
        muxer
            .submit_header_packet(VIDEO_SERIAL, video_comment)
            .unwrap();
        muxer
            .submit_header_packet(VIDEO_SERIAL, &video_setup)
            .unwrap();

        muxer.flush_headers();
        assert!(muxer.headers_flushed());
        assert_eq!(
            muxer.add_stream(0x3030),
            Err(MuxError::HeadersAlreadyFlushed)
        );
        assert_eq!(
            muxer.submit_header_packet(VIDEO_SERIAL, b"late"),
            Err(MuxError::HeadersAlreadyFlushed)
        );

        let mut emitted_pages = Vec::new();
        while let Some(page) = muxer.next_page() {
            emitted_pages.push(page);
        }

        // First two pages MUST be Video BOS then Audio BOS, followed by secondary headers.
        assert!(emitted_pages.len() >= 4);
        assert!(emitted_pages[0].as_page().bos());
        assert_eq!(emitted_pages[0].serialno, VIDEO_SERIAL);
        assert!(emitted_pages[1].as_page().bos());
        assert_eq!(emitted_pages[1].serialno, AUDIO_SERIAL);
        assert!(!emitted_pages[2].as_page().bos());

        // Generate simulated video (30 fps = 33_333 us/frame) and audio (50 packets/s = 20_000 us/pkt).
        let mut expected_video: Vec<(i64, bool, Vec<u8>)> = vec![
            (0, false, video_id.to_vec()),
            (-1, false, video_comment.to_vec()),
            (0, false, video_setup),
        ];
        let mut expected_audio: Vec<(i64, bool, Vec<u8>)> = vec![
            (0, false, audio_id.to_vec()),
            (-1, false, audio_comment.to_vec()),
            (0, false, audio_setup),
        ];

        let video_frames = 24usize;
        let audio_frames = 40usize;

        for v in 0..video_frames {
            let payload_len = if v.is_multiple_of(8) {
                18_000 + v * 37
            } else {
                950 + v * 19
            };
            let payload: Vec<u8> = (0..payload_len)
                .map(|j| ((v * 31 + j * 17) & 0xff) as u8)
                .collect();
            let granule = (v + 1) as i64;
            let eos = v + 1 == video_frames;
            let sort_key = (v as u64 + 1) * 33_333;

            let mut pkt = Packet::new(&payload);
            pkt.granulepos = granule;
            pkt.e_o_s = i64::from(eos);
            muxer.submit_packet(VIDEO_SERIAL, &pkt, sort_key).unwrap();
            expected_video.push((granule, eos, payload));
        }

        for a in 0..audio_frames {
            let payload_len = 220 + (a % 7) * 41;
            let payload: Vec<u8> = (0..payload_len)
                .map(|j| ((a * 53 + j * 11 + 9) & 0xff) as u8)
                .collect();
            let granule = ((a + 1) * 960) as i64;
            let eos = a + 1 == audio_frames;
            let sort_key = (a as u64 + 1) * 20_000;

            let mut pkt = Packet::new(&payload);
            pkt.granulepos = granule;
            pkt.e_o_s = i64::from(eos);
            muxer.submit_packet(AUDIO_SERIAL, &pkt, sort_key).unwrap();
            if a % 9 == 8 {
                muxer.flush_stream(AUDIO_SERIAL, sort_key).unwrap();
            }
            expected_audio.push((granule, eos, payload));
        }

        // Even though ALL video packets were submitted before audio packets above,
        // `finish()` interleaves all queued & flushed data pages in non-decreasing `sort_key` order!
        let rest = muxer.finish();
        for pair in rest.windows(2) {
            assert!(
                pair[0].sort_key <= pair[1].sort_key,
                "pages emitted out of sort_key order: {} > {}",
                pair[0].sort_key,
                pair[1].sort_key
            );
        }
        emitted_pages.extend(rest);

        // Concatenate physical Ogg container bytes.
        let mut container = Vec::new();
        for page in &emitted_pages {
            container.extend_from_slice(&page.to_bytes());
        }

        // Demux in arbitrary small chunks and verify 100% lossless packet reconstruction!
        let mut demuxer = OggDemuxer::new();
        let mut got_video = Vec::new();
        let mut got_audio = Vec::new();

        for chunk in container.chunks(613) {
            assert_eq!(demuxer.write(chunk), 0);
            while let Some((serial, out)) = demuxer.next_packet() {
                let pkt = out
                    .into_packet()
                    .expect("clean multiplexed stream has no holes");
                if serial == VIDEO_SERIAL {
                    got_video.push((pkt.granulepos, pkt.eos(), pkt.packet.to_vec()));
                } else if serial == AUDIO_SERIAL {
                    got_audio.push((pkt.granulepos, pkt.eos(), pkt.packet.to_vec()));
                } else {
                    panic!("unexpected stream serial {serial}");
                }
            }
        }
        demuxer.mark_eof();
        assert!(demuxer.next_packet().is_none());

        assert_eq!(got_video.len(), expected_video.len());
        for (idx, (got, exp)) in got_video.iter().zip(expected_video.iter()).enumerate() {
            assert_eq!(got.1, exp.1, "video packet {idx} eos mismatch");
            assert_eq!(got.2, exp.2, "video packet {idx} payload mismatch");
        }
        assert_eq!(got_video.last().unwrap().0, video_frames as i64);

        assert_eq!(got_audio.len(), expected_audio.len());
        for (idx, (got, exp)) in got_audio.iter().zip(expected_audio.iter()).enumerate() {
            assert_eq!(got.1, exp.1, "audio packet {idx} eos mismatch");
            assert_eq!(got.2, exp.2, "audio packet {idx} payload mismatch");
        }
        assert_eq!(got_audio.last().unwrap().0, (audio_frames * 960) as i64);
    }

    #[test]
    fn mux_error_conditions_and_non_monotonic_clamping() {
        let mut muxer = OggMuxer::with_page_fill(512);
        assert_eq!(
            muxer.submit_header_packet(99, b"missing"),
            Err(MuxError::StreamNotFound(99))
        );
        assert_eq!(
            muxer.submit_packet(99, &Packet::new(b"missing"), 0),
            Err(MuxError::StreamNotFound(99))
        );
        assert_eq!(muxer.flush_stream(99, 0), Err(MuxError::StreamNotFound(99)));

        muxer.add_stream(7).unwrap();
        muxer.submit_header_packet(7, b"bos").unwrap();

        let mut p1 = Packet::new(&[0xAA; 600]);
        p1.granulepos = 100;
        muxer.submit_packet(7, &p1, 1_000).unwrap();

        // Intermediate packet with smaller sort_key (e.g. from -1 granulepos) clamps cleanly.
        let mut p2 = Packet::new(&[0xBB; 600]);
        p2.granulepos = 200;
        p2.e_o_s = 1;
        muxer.submit_packet(7, &p2, 0).unwrap();

        assert_eq!(
            muxer.submit_packet(7, &Packet::new(b"after-eos"), 2_000),
            Err(MuxError::StreamEnded(7))
        );

        let pages = muxer.finish();
        assert!(pages.len() >= 2);
        assert!(pages[0].as_page().bos());
        for w in pages.windows(2) {
            assert!(w[0].as_page().pageno() < w[1].as_page().pageno());
            assert!(w[0].sort_key <= w[1].sort_key);
        }
    }
}
