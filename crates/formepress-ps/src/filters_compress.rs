// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Compression, fax, predictor, and JPEG framing filters for PostScript Level
//! 2/3 streams (`/FlateDecode`, `/LZWDecode`, `/CCITTFaxDecode`, `/DCTDecode`,
//! and TIFF/PNG `/Predictor` post-processing).
//!
//! Every filter implements [`crate::stream::StreamFilter`] with byte-accurate EOD
//! termination so inline filter pipelines over `currentfile` leave trailing
//! PostScript operators completely intact.

use std::collections::VecDeque;
use std::fmt;

use crate::stream::{ByteSource, StreamError, StreamFilter};
use flate2::{Decompress, FlushDecompress, Status};
use hayro_ccitt::{
    DecodeError as CcittError, DecodeSettings, Decoder, DecoderContext, EncodingMode,
};
use weezl::BitOrder;
use weezl::decode::Decoder as LzwDecoder;

/// Maximum raw encoded bytes buffered by bounded block decoders (`CCITTFax`,
/// `DCT`) to guard against pathological inputs without valid EOD markers.
const MAX_ENCODED_FILTER_INPUT: usize = 64 * 1024 * 1024;

/// Maximum pixel width accepted by `/CCITTFaxDecode` (`1,048,576` pixels =
/// `128 KiB` per 1-bit scanline).
const MAX_CCITT_COLUMNS: u32 = 1_048_576;

/// Deterministic internal state accounting for `FlateDecodeFilter` (`flate2`
/// inflate window + state ~40 KiB).
const FLATE_STATE_BYTES: usize = 40 * 1024;

/// Deterministic internal state accounting for `LzwDecodeFilter` (`weezl`
/// 4096-code dictionary + decode buffer ~32 KiB).
const LZW_STATE_BYTES: usize = 32 * 1024;

/// Common `/DecodeParms` predictor parameters shared by `/FlateDecode` and
/// `/LZWDecode` (PLRM Table 3.19 / 3.20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredictorParams {
    /// `1` = identity, `2` = TIFF horizontal differencing, `10..=15` = PNG.
    pub predictor: u8,
    /// Components per pixel (`>= 1`, default `1`).
    pub colors: u32,
    /// Bits per component (`1, 2, 4, 8, 16`, default `8`).
    pub bits_per_component: u8,
    /// Samples (pixels) per scanline (`>= 1`, default `1`).
    pub columns: u32,
}

impl Default for PredictorParams {
    fn default() -> Self {
        Self {
            predictor: 1,
            colors: 1,
            bits_per_component: 8,
            columns: 1,
        }
    }
}

/// Wraps `inner` with TIFF Predictor 2 or PNG Predictor 10–15 reconstruction if
/// requested by `params`, returning `inner` directly when `predictor <= 1`.
///
/// # Errors
///
/// Returns [`StreamError::SyntaxError`] if `params.predictor` is unsupported or
/// if `params.colors` / `params.bits_per_component` / `params.columns` are
/// out of range.
pub fn wrap_with_predictor(
    inner: Box<dyn StreamFilter>,
    params: PredictorParams,
) -> Result<Box<dyn StreamFilter>, StreamError> {
    match params.predictor {
        0 | 1 => Ok(inner),
        2 | 10..=15 => Ok(Box::new(PredictorFilter::new(inner, params)?)),
        _ => Err(StreamError::SyntaxError(
            "unsupported Predictor value in filter dictionary",
        )),
    }
}

/// PLRM §3.13.3 `/FlateDecode` filter backed by pure-Rust `flate2::Decompress`.
///
/// Feeds source bytes one at a time so reading stops immediately at
/// `Z_STREAM_END` without over-reading trailing PostScript tokens on
/// `currentfile`. Transparently falls back to raw DEFLATE when the first two
/// bytes do not form a valid RFC 1950 zlib header.
pub struct FlateDecodeFilter {
    state: Option<Decompress>,
    header_buf: [u8; 2],
    header_len: u8,
    header_fed: u8,
    done: bool,
}

impl fmt::Debug for FlateDecodeFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlateDecodeFilter")
            .field("initialized", &self.state.is_some())
            .field("done", &self.done)
            .finish()
    }
}

impl Default for FlateDecodeFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl FlateDecodeFilter {
    /// Creates a new `/FlateDecode` filter detecting zlib vs. raw DEFLATE from
    /// the leading two input bytes.
    pub fn new() -> Self {
        Self {
            state: None,
            header_buf: [0; 2],
            header_len: 0,
            header_fed: 0,
            done: false,
        }
    }

    /// Checks whether `(b0, b1)` satisfy the RFC 1950 §2.2 zlib header
    /// invariants (`CM == 8`, `CINFO <= 7`, `FDICT == 0`, and
    /// `(CMF * 256 + FLG) % 31 == 0`).
    fn is_valid_zlib_header(b0: u8, b1: u8) -> bool {
        let cm = b0 & 0x0F;
        let cinfo = b0 >> 4;
        let fdict = (b1 & 0x20) != 0;
        let check = (u16::from(b0) << 8) | u16::from(b1);
        cm == 8 && cinfo <= 7 && !fdict && check.is_multiple_of(31)
    }

    /// Drains any already-decoded bytes buffered inside `flate2::Decompress`
    /// without consuming new source input.
    fn drain_pending(&mut self, out: &mut Vec<u8>) -> Result<(usize, bool), StreamError> {
        let Some(dec) = &mut self.state else {
            return Ok((0, false));
        };
        let mut total = 0usize;
        let mut tmp = [0u8; 4096];
        loop {
            let before_out = dec.total_out();
            let status = dec
                .decompress(&[], &mut tmp, FlushDecompress::None)
                .map_err(|_| StreamError::SyntaxError("corrupt FlateDecode stream"))?;
            let written = (dec.total_out() - before_out) as usize;
            if written > 0 {
                out.extend_from_slice(&tmp[..written]);
                total += written;
            }
            if status == Status::StreamEnd {
                self.done = true;
                return Ok((total, true));
            }
            if written < tmp.len() {
                return Ok((total, false));
            }
        }
    }

    /// Feeds exactly one compressed byte into `flate2::Decompress` and appends
    /// all resulting decompressed output into `out`.
    fn feed_byte(&mut self, byte: u8, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        let Some(dec) = &mut self.state else {
            return Ok(0);
        };
        let mut total = 0usize;
        let mut tmp = [0u8; 4096];
        let mut consumed = false;
        while !consumed && !self.done {
            let input: &[u8] = if consumed {
                &[]
            } else {
                std::slice::from_ref(&byte)
            };
            let before_in = dec.total_in();
            let before_out = dec.total_out();
            let status = dec
                .decompress(input, &mut tmp, FlushDecompress::None)
                .map_err(|_| StreamError::SyntaxError("corrupt FlateDecode stream"))?;
            if dec.total_in() > before_in {
                consumed = true;
            }
            let written = (dec.total_out() - before_out) as usize;
            if written > 0 {
                out.extend_from_slice(&tmp[..written]);
                total += written;
            }
            if status == Status::StreamEnd {
                self.done = true;
                return Ok(total);
            }
            if !consumed && written == 0 {
                return Err(StreamError::SyntaxError(
                    "FlateDecode stalled without progress",
                ));
            }
        }
        let (extra, _) = self.drain_pending(out)?;
        Ok(total + extra)
    }
}

impl StreamFilter for FlateDecodeFilter {
    fn retained_bytes(&self) -> usize {
        if self.done { 0 } else { FLATE_STATE_BYTES }
    }

    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }

        if self.state.is_none() {
            while self.header_len < 2 {
                match src.next_byte()? {
                    Some(b) => {
                        self.header_buf[usize::from(self.header_len)] = b;
                        self.header_len += 1;
                    }
                    None => {
                        if self.header_len == 0 {
                            self.done = true;
                            return Ok(0);
                        }
                        break;
                    }
                }
            }
            let use_zlib = self.header_len == 2
                && Self::is_valid_zlib_header(self.header_buf[0], self.header_buf[1]);
            self.state = Some(Decompress::new(use_zlib));
        }

        loop {
            while self.header_fed < self.header_len {
                let b = self.header_buf[usize::from(self.header_fed)];
                self.header_fed += 1;
                let n = self.feed_byte(b, out)?;
                if n > 0 || self.done {
                    return Ok(n);
                }
            }

            match src.next_byte()? {
                Some(b) => {
                    let n = self.feed_byte(b, out)?;
                    if n > 0 || self.done {
                        return Ok(n);
                    }
                }
                None => {
                    // Flush any buffered final block on truncated streams missing
                    // the 4-byte zlib Adler-32 trailer.
                    let Some(dec) = &mut self.state else {
                        self.done = true;
                        return Ok(0);
                    };
                    let mut tmp = [0u8; 4096];
                    let mut total = 0usize;
                    loop {
                        let before_out = dec.total_out();
                        let _ = dec.decompress(&[], &mut tmp, FlushDecompress::Sync);
                        let written = (dec.total_out() - before_out) as usize;
                        if written > 0 {
                            out.extend_from_slice(&tmp[..written]);
                            total += written;
                        }
                        if written < tmp.len() {
                            break;
                        }
                    }
                    self.done = true;
                    return Ok(total);
                }
            }
        }
    }
}

/// PLRM §3.13.3 `/LZWDecode` filter backed by `weezl::decode::Decoder`.
///
/// PostScript LZW uses MSB-first code packing with 8-bit literal symbols
/// (`Clear = 256`, `EOD = 257`, initial width `9` bits). `early_change = true`
/// corresponds to the PLRM default `/EarlyChange 1`.
pub struct LzwDecodeFilter {
    decoder: LzwDecoder,
    pending_byte: Option<u8>,
    done: bool,
}

impl fmt::Debug for LzwDecodeFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LzwDecodeFilter")
            .field("done", &self.done)
            .finish()
    }
}

impl LzwDecodeFilter {
    /// Creates an MSB-first `/LZWDecode` filter (`early_change = true` selects
    /// the standard PLRM `/EarlyChange 1` code-width transition rule).
    pub fn new(early_change: bool) -> Self {
        let decoder = if early_change {
            LzwDecoder::with_tiff_size_switch(BitOrder::Msb, 8)
        } else {
            LzwDecoder::new(BitOrder::Msb, 8)
        };
        Self {
            decoder,
            pending_byte: None,
            done: false,
        }
    }
}

impl StreamFilter for LzwDecodeFilter {
    fn retained_bytes(&self) -> usize {
        if self.done { 0 } else { LZW_STATE_BYTES }
    }

    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        let mut tmp = [0u8; 4096];
        loop {
            // Drain any remaining decoded bytes buffered inside `weezl` first.
            let drain = self.decoder.decode_bytes(&[], &mut tmp);
            if drain.consumed_out > 0 {
                out.extend_from_slice(&tmp[..drain.consumed_out]);
                return Ok(drain.consumed_out);
            }
            if drain.status.is_err() {
                self.done = true;
                return Err(StreamError::SyntaxError("corrupt LZWDecode stream"));
            }
            if self.decoder.has_ended() {
                if let Some(b) = self.pending_byte.take() {
                    src.unread_byte(b);
                }
                self.done = true;
                return Ok(0);
            }

            let b = match self.pending_byte.take() {
                Some(b) => b,
                None => match src.next_byte()? {
                    Some(b) => b,
                    None => {
                        self.done = true;
                        return Ok(0);
                    }
                },
            };

            let res = self
                .decoder
                .decode_bytes(std::slice::from_ref(&b), &mut tmp);
            if res.consumed_in == 0 {
                self.pending_byte = Some(b);
            }
            if res.consumed_out > 0 {
                out.extend_from_slice(&tmp[..res.consumed_out]);
                return Ok(res.consumed_out);
            }
            if res.status.is_err() {
                self.done = true;
                return Err(StreamError::SyntaxError("corrupt LZWDecode stream"));
            }
            if self.decoder.has_ended() {
                if let Some(unconsumed) = self.pending_byte.take() {
                    src.unread_byte(unconsumed);
                }
                self.done = true;
                return Ok(0);
            }
            if res.consumed_in == 0 {
                self.done = true;
                return Err(StreamError::SyntaxError(
                    "LZWDecode stalled without progress",
                ));
            }
        }
    }
}

/// Parameters for PLRM §3.13.3 `/CCITTFaxDecode` (Table 3.21).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CcittParams {
    /// `< 0`: pure 2D Group 4; `0`: pure 1D Group 3; `> 0`: mixed Group 3 2D.
    pub k: i32,
    /// Whether end-of-line (`EOL`) bit patterns are required before scanlines.
    pub end_of_line: bool,
    /// Whether each encoded scanline is padded to an 8-bit byte boundary.
    pub encoded_byte_align: bool,
    /// Image width in pixels per scanline (default `1728`).
    pub columns: u32,
    /// Expected scanline count; `0` indicates indeterminate height terminated by RTC/EOFB.
    pub rows: u32,
    /// Whether the stream expects a Group 3 RTC or Group 4 EOFB terminator.
    pub end_of_block: bool,
    /// When `true`, bit `1` represents black and `0` white; default `false` reverses this.
    pub black_is_1: bool,
}

impl Default for CcittParams {
    fn default() -> Self {
        Self {
            k: 0,
            end_of_line: false,
            encoded_byte_align: false,
            columns: 1728,
            rows: 0,
            end_of_block: true,
            black_is_1: false,
        }
    }
}

/// PLRM §3.13.3 `/CCITTFaxDecode` filter backed by `hayro_ccitt`.
///
/// Decodes 1-bit bi-level scanlines (MSB first, padded to row byte boundaries)
/// while restoring any unconsumed suffix bytes back onto `src` via
/// [`ByteSource::unread_byte`] so inline `currentfile` streams resume cleanly.
#[derive(Debug)]
pub struct CcittFaxDecodeFilter {
    params: CcittParams,
    max_output_bytes: usize,
    decoded: VecDeque<u8>,
    initialized: bool,
    done: bool,
}

/// Bit-packing output accumulator translating `hayro_ccitt` pixel runs into
/// byte-aligned 1-bit PostScript scanlines.
struct PackedRowSink {
    bytes: Vec<u8>,
    cur_byte: u8,
    bits_used: u8,
    rows_completed: u32,
    max_bytes: usize,
    overflowed: bool,
}

impl PackedRowSink {
    /// Creates an empty 1-bit row packer capped at `max_bytes` of output.
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cur_byte: 0,
            bits_used: 0,
            rows_completed: 0,
            max_bytes,
            overflowed: false,
        }
    }
}

impl Decoder for PackedRowSink {
    fn push_pixels(&mut self, white: bool, mut count: u32) {
        if self.overflowed {
            return;
        }
        // In default PostScript/PDF DeviceGray 1-bpc (`BlackIs1 = false`),
        // `0` = black and `1` = white. `hayro_ccitt` already applies
        // `invert_black` before passing `white`, so setting bit = `1` when
        // `white` matches PLRM Table 3.21 (`BlackIs1 = false`: white=1, black=0;
        // `BlackIs1 = true` via `invert_black = true`: white=0, black=1).
        let bit_one = white;
        while count > 0 {
            if self.bits_used == 0 && count >= 8 {
                let full_bytes = (count / 8) as usize;
                if self.bytes.len().saturating_add(full_bytes) > self.max_bytes {
                    self.overflowed = true;
                    return;
                }
                let fill = if bit_one { 0xFF } else { 0x00 };
                self.bytes.resize(self.bytes.len() + full_bytes, fill);
                count %= 8;
                continue;
            }
            let space = 8 - self.bits_used;
            let take = count.min(u32::from(space)) as u8;
            if bit_one {
                let mask = ((1u16 << take) - 1) as u8;
                self.cur_byte |= mask << (space - take);
            }
            self.bits_used += take;
            count -= u32::from(take);
            if self.bits_used == 8 {
                if self.bytes.len() >= self.max_bytes {
                    self.overflowed = true;
                    return;
                }
                self.bytes.push(self.cur_byte);
                self.cur_byte = 0;
                self.bits_used = 0;
            }
        }
    }

    fn next_line(&mut self) {
        if self.overflowed {
            return;
        }
        if self.bits_used > 0 {
            if self.bytes.len() >= self.max_bytes {
                self.overflowed = true;
                return;
            }
            self.bytes.push(self.cur_byte);
            self.cur_byte = 0;
            self.bits_used = 0;
        }
        self.rows_completed = self.rows_completed.saturating_add(1);
    }
}

impl CcittFaxDecodeFilter {
    /// Creates a new `/CCITTFaxDecode` filter configured with `params` and the
    /// default output byte limit.
    pub fn new(params: CcittParams) -> Self {
        Self::new_with_limit(
            params,
            usize::try_from(crate::stream::DEFAULT_FILTER_OUTPUT_LIMIT).unwrap_or(usize::MAX),
        )
    }

    /// Creates a new `/CCITTFaxDecode` filter configured with `params` and an
    /// explicit maximum decoded output byte budget.
    pub fn new_with_limit(params: CcittParams, max_output_bytes: usize) -> Self {
        Self {
            params,
            max_output_bytes,
            decoded: VecDeque::new(),
            initialized: false,
            done: false,
        }
    }

    /// Maps PostScript [`CcittParams`] onto `hayro_ccitt::DecodeSettings`.
    fn settings(&self) -> Result<DecodeSettings, StreamError> {
        if self.params.columns > MAX_CCITT_COLUMNS {
            return Err(StreamError::SyntaxError(
                "CCITTFaxDecode Columns exceeds safety bound",
            ));
        }
        let encoding = if self.params.k < 0 {
            EncodingMode::Group4
        } else if self.params.k == 0 {
            EncodingMode::Group3_1D
        } else {
            EncodingMode::Group3_2D {
                k: self.params.k as u32,
            }
        };
        Ok(DecodeSettings {
            columns: self.params.columns.max(1),
            rows: if self.params.rows == 0 {
                u32::MAX
            } else {
                self.params.rows
            },
            end_of_block: self.params.end_of_block,
            end_of_line: self.params.end_of_line,
            rows_are_byte_aligned: self.params.encoded_byte_align,
            encoding,
            invert_black: self.params.black_is_1,
        })
    }

    /// Reads CCITT-encoded bytes in doubling probe windows until decoding
    /// completes at `rows` or RTC/EOFB, pushing any trailing bytes back to `src`.
    fn decode_all(&mut self, src: &mut dyn ByteSource) -> Result<(), StreamError> {
        let settings = self.settings()?;
        let mut encoded = Vec::new();
        let mut target_chunk = 64usize;
        let max_out = self.max_output_bytes;
        let max_cumulative_work = max_out.saturating_mul(2).max(64 * 1024);
        let mut cumulative_decoded = 0usize;

        loop {
            let mut hit_src_eof = false;
            while encoded.len() < target_chunk {
                match src.next_byte()? {
                    Some(b) => encoded.push(b),
                    None => {
                        hit_src_eof = true;
                        break;
                    }
                }
            }
            if encoded.is_empty() {
                return Ok(());
            }

            let mut sink = PackedRowSink::new(max_out);
            let mut ctx = DecoderContext::new(settings);
            let res = hayro_ccitt::decode(&encoded, &mut sink, &mut ctx);
            cumulative_decoded = cumulative_decoded.saturating_add(sink.bytes.len());
            if sink.overflowed || cumulative_decoded > max_cumulative_work {
                return Err(StreamError::OutputLimitExceeded {
                    limit: max_out as u64,
                });
            }

            match res {
                Ok(consumed) => {
                    // Notice `hayro_ccitt` stops cleanly when `reader.at_end()`.
                    // When `hit_src_eof` is false, we only accept completion if
                    // either all requested `rows` were decoded OR `consumed <
                    // encoded.len()` (proving an explicit RTC/EOFB marker halted
                    // decoding before the end of our probe window).
                    let finished_rows =
                        self.params.rows > 0 && sink.rows_completed >= self.params.rows;
                    if hit_src_eof || finished_rows || consumed < encoded.len() {
                        if let Some(tail) = encoded.get(consumed..) {
                            for &b in tail.iter().rev() {
                                src.unread_byte(b);
                            }
                        }
                        self.decoded = VecDeque::from(sink.bytes);
                        return Ok(());
                    }
                }
                Err(CcittError::UnexpectedEof) if !hit_src_eof => {}
                Err(_) if !hit_src_eof && encoded.len() < 256 => {
                    // Group 3 RTC or 24-bit EOFB split across a tiny initial
                    // probe window can briefly look malformed; grow window once.
                }
                Err(_) => {
                    return Err(StreamError::SyntaxError("corrupt CCITTFaxDecode stream"));
                }
            }

            if encoded.len() >= MAX_ENCODED_FILTER_INPUT {
                return Err(StreamError::OutputLimitExceeded {
                    limit: MAX_ENCODED_FILTER_INPUT as u64,
                });
            }
            target_chunk = target_chunk.saturating_mul(2).min(MAX_ENCODED_FILTER_INPUT);
        }
    }
}

impl StreamFilter for CcittFaxDecodeFilter {
    fn retained_bytes(&self) -> usize {
        self.decoded.len()
    }

    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        if !self.initialized {
            self.initialized = true;
            self.decode_all(src)?;
        }
        let n = self.decoded.len().min(4096);
        if n == 0 {
            self.decoded = VecDeque::new();
            self.done = true;
            return Ok(0);
        }
        out.extend(self.decoded.drain(..n));
        if self.decoded.is_empty() {
            self.decoded = VecDeque::new();
            self.done = true;
        }
        Ok(n)
    }
}

/// ISO/IEC 10918-1 JPEG marker-framing filter for PostScript `/DCTDecode`.
///
/// Consumes the exact JPEG stream from `SOI` (`0xFF 0xD8`) through the matching
/// top-level `EOI` (`0xFF 0xD9`) — handling segment lengths, embedded EXIF
/// thumbnails inside `APPn`, stuffed `0xFF 0x00` entropy bytes, `RST0..RST7`
/// restart markers, and multi-scan progressive JPEGs — without wasting CPU
/// decoding DCT blocks that text-extraction backends discard.
///
/// Yields `width * height * components` zero sample bytes computed from the
/// `SOF` frame header so PostScript callers reading expected scanline counts
/// see exact stream lengths.
#[derive(Debug, Default)]
pub struct DctDecodeFilter {
    remaining_dummy_samples: u64,
    framed: bool,
    done: bool,
}

impl DctDecodeFilter {
    /// Creates a new `/DCTDecode` JPEG marker-framing filter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Advances `src` from `SOI` (`0xFFD8`) through the matching top-level
    /// `EOI` (`0xFFD9`) and computes the expected uncompressed sample byte count.
    fn scan_jpeg_to_eoi(&mut self, src: &mut dyn ByteSource) -> Result<(), StreamError> {
        let mut bytes_seen = 0usize;
        // Skip optional leading PS whitespace before `SOI`.
        let first = loop {
            if bytes_seen >= MAX_ENCODED_FILTER_INPUT {
                return Err(StreamError::OutputLimitExceeded {
                    limit: MAX_ENCODED_FILTER_INPUT as u64,
                });
            }
            match src.next_byte()? {
                Some(ws) if crate::stream::is_ps_whitespace(ws) => {
                    bytes_seen += 1;
                    continue;
                }
                Some(b) => {
                    bytes_seen += 1;
                    break b;
                }
                None => return Ok(()),
            }
        };
        let second = src
            .next_byte()?
            .ok_or(StreamError::SyntaxError("truncated DCTDecode header"))?;
        bytes_seen += 1;
        if first != 0xFF || second != 0xD8 {
            return Err(StreamError::SyntaxError(
                "DCTDecode stream missing JPEG SOI marker (0xFFD8)",
            ));
        }

        let mut width = 0u32;
        let mut height = 0u32;
        let mut components = 0u32;

        loop {
            if bytes_seen >= MAX_ENCODED_FILTER_INPUT {
                return Err(StreamError::OutputLimitExceeded {
                    limit: MAX_ENCODED_FILTER_INPUT as u64,
                });
            }
            let Some(b) = src.next_byte()? else {
                return Err(StreamError::SyntaxError(
                    "truncated DCTDecode stream before EOI marker",
                ));
            };
            bytes_seen += 1;
            if b != 0xFF {
                continue;
            }

            // Skip repeated 0xFF fill bytes permitted before any JPEG marker.
            let marker = loop {
                if bytes_seen >= MAX_ENCODED_FILTER_INPUT {
                    return Err(StreamError::OutputLimitExceeded {
                        limit: MAX_ENCODED_FILTER_INPUT as u64,
                    });
                }
                let m = src
                    .next_byte()?
                    .ok_or(StreamError::SyntaxError("truncated DCTDecode marker byte"))?;
                bytes_seen += 1;
                if m != 0xFF {
                    break m;
                }
            };

            match marker {
                // Stuffed literal 0xFF inside entropy data (or stray padding).
                0x00 => continue,
                // End of Image: stop immediately without reading one byte past 0xD9!
                0xD9 => break,
                // Standalone parameterless markers (`TEM`, `RST0..RST7`, duplicate `SOI`).
                0x01 | 0xD0..=0xD8 => continue,
                _ => {
                    if bytes_seen.saturating_add(2) > MAX_ENCODED_FILTER_INPUT {
                        return Err(StreamError::OutputLimitExceeded {
                            limit: MAX_ENCODED_FILTER_INPUT as u64,
                        });
                    }
                    let hi = src.next_byte()?.ok_or(StreamError::SyntaxError(
                        "truncated DCTDecode segment length",
                    ))?;
                    let lo = src.next_byte()?.ok_or(StreamError::SyntaxError(
                        "truncated DCTDecode segment length",
                    ))?;
                    bytes_seen += 2;
                    let seg_len = usize::from(u16::from_be_bytes([hi, lo]));
                    if seg_len < 2 {
                        return Err(StreamError::SyntaxError(
                            "invalid DCTDecode segment length (< 2)",
                        ));
                    }
                    let payload_len = seg_len - 2;
                    if bytes_seen.saturating_add(payload_len) > MAX_ENCODED_FILTER_INPUT {
                        return Err(StreamError::OutputLimitExceeded {
                            limit: MAX_ENCODED_FILTER_INPUT as u64,
                        });
                    }
                    let is_sof = matches!(
                        marker,
                        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
                    );
                    if is_sof && payload_len >= 6 {
                        let mut sof = [0u8; 6];
                        for slot in &mut sof {
                            *slot = src.next_byte()?.ok_or(StreamError::SyntaxError(
                                "truncated DCTDecode SOF header",
                            ))?;
                        }
                        bytes_seen += 6;
                        height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
                        width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
                        components = u32::from(sof[5]);
                        if components == 0 {
                            return Err(StreamError::SyntaxError(
                                "invalid DCTDecode SOF component count (0)",
                            ));
                        }
                        for _ in 6..payload_len {
                            src.next_byte()?.ok_or(StreamError::SyntaxError(
                                "truncated DCTDecode SOF payload",
                            ))?;
                            bytes_seen += 1;
                        }
                    } else if marker == 0xDC && payload_len >= 2 && height == 0 {
                        // `DNL` marker defining line count when `SOF` height was 0.
                        let h_hi = src
                            .next_byte()?
                            .ok_or(StreamError::SyntaxError("truncated DCTDecode DNL segment"))?;
                        let h_lo = src
                            .next_byte()?
                            .ok_or(StreamError::SyntaxError("truncated DCTDecode DNL segment"))?;
                        bytes_seen += 2;
                        height = u32::from(u16::from_be_bytes([h_hi, h_lo]));
                        for _ in 2..payload_len {
                            src.next_byte()?.ok_or(StreamError::SyntaxError(
                                "truncated DCTDecode DNL segment",
                            ))?;
                            bytes_seen += 1;
                        }
                    } else {
                        for _ in 0..payload_len {
                            src.next_byte()?.ok_or(StreamError::SyntaxError(
                                "truncated DCTDecode marker segment",
                            ))?;
                            bytes_seen += 1;
                        }
                    }
                }
            }
        }

        let dummy_samples = u64::from(width)
            .saturating_mul(u64::from(height))
            .saturating_mul(u64::from(components));
        if dummy_samples > crate::stream::DEFAULT_FILTER_OUTPUT_LIMIT {
            return Err(StreamError::OutputLimitExceeded {
                limit: crate::stream::DEFAULT_FILTER_OUTPUT_LIMIT,
            });
        }
        self.remaining_dummy_samples = dummy_samples;
        Ok(())
    }
}

impl StreamFilter for DctDecodeFilter {
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        if !self.framed {
            self.framed = true;
            self.scan_jpeg_to_eoi(src)?;
        }
        if self.remaining_dummy_samples == 0 {
            self.done = true;
            return Ok(0);
        }
        let emit = (self.remaining_dummy_samples.min(8192)) as usize;
        out.resize(out.len() + emit, 0);
        self.remaining_dummy_samples -= emit as u64;
        if self.remaining_dummy_samples == 0 {
            self.done = true;
        }
        Ok(emit)
    }
}

/// Scans a raw JPEG stream from `src` and returns the complete verbatim JPEG
/// byte slice (`0xFFD8 ..= 0xFFD9`) without over-reading past `EOI`. Useful if
/// a backend wishes to embed `/Filter /DCTDecode` pass-through objects.
///
/// # Errors
///
/// Returns [`StreamError::SyntaxError`] on missing `SOI`, invalid segment
/// lengths, or premature EOF before `EOI`, or [`StreamError::OutputLimitExceeded`]
/// if the compressed stream exceeds the 64 MiB frame cap.
pub fn read_raw_jpeg_frame(src: &mut dyn ByteSource) -> Result<Vec<u8>, StreamError> {
    let mut raw = Vec::new();
    let mut ws_skipped = 0usize;
    let first = loop {
        if ws_skipped >= MAX_ENCODED_FILTER_INPUT {
            return Err(StreamError::OutputLimitExceeded {
                limit: MAX_ENCODED_FILTER_INPUT as u64,
            });
        }
        match src.next_byte()? {
            Some(ws) if crate::stream::is_ps_whitespace(ws) => {
                ws_skipped += 1;
                continue;
            }
            Some(b) => break b,
            None => return Ok(raw),
        }
    };
    let second = src
        .next_byte()?
        .ok_or(StreamError::SyntaxError("truncated DCTDecode header"))?;
    if first != 0xFF || second != 0xD8 {
        return Err(StreamError::SyntaxError(
            "DCTDecode stream missing JPEG SOI marker (0xFFD8)",
        ));
    }
    raw.push(first);
    raw.push(second);

    loop {
        if raw.len() >= MAX_ENCODED_FILTER_INPUT {
            return Err(StreamError::OutputLimitExceeded {
                limit: MAX_ENCODED_FILTER_INPUT as u64,
            });
        }
        let b = src.next_byte()?.ok_or(StreamError::SyntaxError(
            "truncated DCTDecode stream before EOI marker",
        ))?;
        raw.push(b);
        if b != 0xFF {
            continue;
        }
        let marker = loop {
            if raw.len() >= MAX_ENCODED_FILTER_INPUT {
                return Err(StreamError::OutputLimitExceeded {
                    limit: MAX_ENCODED_FILTER_INPUT as u64,
                });
            }
            let m = src
                .next_byte()?
                .ok_or(StreamError::SyntaxError("truncated DCTDecode marker byte"))?;
            raw.push(m);
            if m != 0xFF {
                break m;
            }
        };
        match marker {
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            0xD9 => return Ok(raw),
            _ => {
                if raw.len().saturating_add(2) > MAX_ENCODED_FILTER_INPUT {
                    return Err(StreamError::OutputLimitExceeded {
                        limit: MAX_ENCODED_FILTER_INPUT as u64,
                    });
                }
                let hi = src.next_byte()?.ok_or(StreamError::SyntaxError(
                    "truncated DCTDecode segment length",
                ))?;
                let lo = src.next_byte()?.ok_or(StreamError::SyntaxError(
                    "truncated DCTDecode segment length",
                ))?;
                raw.push(hi);
                raw.push(lo);
                let seg_len = usize::from(u16::from_be_bytes([hi, lo]));
                if seg_len < 2 {
                    return Err(StreamError::SyntaxError(
                        "invalid DCTDecode segment length (< 2)",
                    ));
                }
                let payload_len = seg_len - 2;
                if raw.len().saturating_add(payload_len) > MAX_ENCODED_FILTER_INPUT {
                    return Err(StreamError::OutputLimitExceeded {
                        limit: MAX_ENCODED_FILTER_INPUT as u64,
                    });
                }
                for _ in 0..payload_len {
                    let sb = src.next_byte()?.ok_or(StreamError::SyntaxError(
                        "truncated DCTDecode marker segment",
                    ))?;
                    raw.push(sb);
                }
            }
        }
    }
}

/// Scanline post-processor reversing TIFF Predictor 2 and PNG Predictors 10–15.
#[derive(Debug)]
struct PredictorFilter {
    inner: Box<dyn StreamFilter>,
    params: PredictorParams,
    row_bytes: usize,
    bpp: usize,
    raw_buf: VecDeque<u8>,
    scratch: Vec<u8>,
    prev_row: Vec<u8>,
    inner_eof: bool,
    done: bool,
}

impl PredictorFilter {
    /// Validates `params` and constructs a scanline reconstruction wrapper around `inner`.
    fn new(inner: Box<dyn StreamFilter>, params: PredictorParams) -> Result<Self, StreamError> {
        if !matches!(params.bits_per_component, 1 | 2 | 4 | 8 | 16)
            || params.colors == 0
            || params.columns == 0
        {
            return Err(StreamError::SyntaxError(
                "invalid Predictor Colors/BitsPerComponent/Columns parameters",
            ));
        }
        let bits_per_pixel = u64::from(params.colors)
            .checked_mul(u64::from(params.bits_per_component))
            .ok_or(StreamError::SyntaxError("Predictor bpp overflow"))?;
        let row_bits = bits_per_pixel
            .checked_mul(u64::from(params.columns))
            .ok_or(StreamError::SyntaxError("Predictor row width overflow"))?;
        let row_bytes_u64 = row_bits.div_ceil(8);
        if row_bytes_u64 == 0 || row_bytes_u64 > 16 * 1024 * 1024 {
            return Err(StreamError::SyntaxError(
                "Predictor scanline exceeds 16 MiB bound",
            ));
        }
        let row_bytes = row_bytes_u64 as usize;
        let bpp = bits_per_pixel.div_ceil(8) as usize;
        Ok(Self {
            inner,
            params,
            row_bytes,
            bpp: bpp.max(1),
            raw_buf: VecDeque::new(),
            scratch: Vec::new(),
            prev_row: vec![0u8; row_bytes],
            inner_eof: false,
            done: false,
        })
    }

    /// Pulls from `self.inner` until `raw_buf` holds at least `needed` bytes or hits EOF.
    fn fill_raw(&mut self, src: &mut dyn ByteSource, needed: usize) -> Result<(), StreamError> {
        while self.raw_buf.len() < needed && !self.inner_eof {
            self.scratch.clear();
            let added = self.inner.pull(src, &mut self.scratch)?;
            if added == 0 {
                self.inner_eof = true;
                break;
            }
            self.raw_buf.extend(self.scratch.iter().copied());
        }
        Ok(())
    }

    /// Reconstructs a single scanline in place using TIFF Predictor 2 horizontal differencing.
    fn decode_tiff_row(&self, row: &mut [u8]) {
        match self.params.bits_per_component {
            8 => {
                for i in self.bpp..row.len() {
                    row[i] = row[i].wrapping_add(row[i - self.bpp]);
                }
            }
            16 => {
                let stride = self.params.colors as usize;
                let samples = row.len() / 2;
                for s in stride..samples {
                    let prev =
                        u16::from_be_bytes([row[(s - stride) * 2], row[(s - stride) * 2 + 1]]);
                    let cur = u16::from_be_bytes([row[s * 2], row[s * 2 + 1]]);
                    let sum = cur.wrapping_add(prev).to_be_bytes();
                    row[s * 2] = sum[0];
                    row[s * 2 + 1] = sum[1];
                }
            }
            bpc @ (1 | 2 | 4) => {
                let colors = self.params.colors as usize;
                let mask = (1u8 << bpc) - 1;
                let per_byte = (8 / bpc) as usize;
                let total_samples = (self.params.columns as usize)
                    .saturating_mul(colors)
                    .min(row.len().saturating_mul(per_byte));
                let get_sample = |buf: &[u8], idx: usize| -> u8 {
                    let byte_idx = idx / per_byte;
                    let shift = 8 - bpc * ((idx % per_byte) as u8 + 1);
                    (buf[byte_idx] >> shift) & mask
                };
                for idx in colors..total_samples {
                    let prev = get_sample(row, idx - colors);
                    let cur = get_sample(row, idx);
                    let sum = cur.wrapping_add(prev) & mask;
                    let byte_idx = idx / per_byte;
                    let shift = 8 - bpc * ((idx % per_byte) as u8 + 1);
                    row[byte_idx] = (row[byte_idx] & !(mask << shift)) | (sum << shift);
                }
            }
            _ => {}
        }
    }

    /// Reconstructs a single scanline in place using PNG filter `tag` (`0..=4`)
    /// per RFC 2083 §6 and updates `self.prev_row`.
    fn decode_png_row(&mut self, tag: u8, row: &mut [u8]) -> Result<(), StreamError> {
        let bpp = self.bpp;
        match tag {
            0 => {} // None
            1 => {
                // Sub
                for i in bpp..row.len() {
                    row[i] = row[i].wrapping_add(row[i - bpp]);
                }
            }
            2 => {
                // Up
                for (r, &u) in row.iter_mut().zip(self.prev_row.iter()) {
                    *r = r.wrapping_add(u);
                }
            }
            3 => {
                // Average
                for i in 0..row.len() {
                    let left = if i >= bpp { u16::from(row[i - bpp]) } else { 0 };
                    let up = u16::from(self.prev_row[i]);
                    row[i] = row[i].wrapping_add(((left + up) / 2) as u8);
                }
            }
            4 => {
                // Paeth
                for i in 0..row.len() {
                    let a = if i >= bpp { row[i - bpp] } else { 0 };
                    let b = self.prev_row[i];
                    let c = if i >= bpp { self.prev_row[i - bpp] } else { 0 };
                    row[i] = row[i].wrapping_add(paeth_predictor(a, b, c));
                }
            }
            _ => {
                return Err(StreamError::SyntaxError(
                    "invalid PNG row filter byte in Predictor stream",
                ));
            }
        }
        self.prev_row[..row.len()].copy_from_slice(row);
        Ok(())
    }

    /// Releases internal scanline buffers once the filter reaches EOF.
    fn release_buffers(&mut self) {
        self.raw_buf = VecDeque::new();
        self.scratch = Vec::new();
        self.prev_row = Vec::new();
    }
}

/// Computes the RFC 2083 §6.6 Paeth reference byte from left (`a`), above (`b`),
/// and upper-left (`c`) neighbors.
#[inline]
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let p = i32::from(a) + i32::from(b) - i32::from(c);
    let pa = (p - i32::from(a)).abs();
    let pb = (p - i32::from(b)).abs();
    let pc = (p - i32::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

impl StreamFilter for PredictorFilter {
    fn retained_bytes(&self) -> usize {
        self.inner
            .retained_bytes()
            .saturating_add(self.prev_row.len())
            .saturating_add(self.raw_buf.len())
            .saturating_add(self.scratch.len())
    }

    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        let is_png = self.params.predictor >= 10;
        let wire_row = if is_png {
            self.row_bytes + 1
        } else {
            self.row_bytes
        };
        self.fill_raw(src, wire_row)?;
        if self.raw_buf.is_empty() {
            self.done = true;
            self.release_buffers();
            return Ok(0);
        }
        if self.raw_buf.len() < wire_row {
            // Trailing partial row on truncated stream: decode in-place over
            // only the available `n` bytes without allocating `self.row_bytes`.
            self.done = true;
            if is_png {
                let tag = self.raw_buf.pop_front().unwrap_or(0);
                let n = self.raw_buf.len();
                let mut partial: Vec<u8> = self.raw_buf.drain(..).collect();
                let res = self.decode_png_row(tag, &mut partial);
                self.release_buffers();
                res?;
                out.extend_from_slice(&partial);
                return Ok(n);
            }
            let n = self.raw_buf.len();
            let mut partial: Vec<u8> = self.raw_buf.drain(..).collect();
            self.decode_tiff_row(&mut partial);
            self.release_buffers();
            out.extend_from_slice(&partial);
            return Ok(n);
        }

        let tag = if is_png {
            self.raw_buf.pop_front().unwrap_or(0)
        } else {
            0
        };
        let start = out.len();
        out.extend(self.raw_buf.drain(..self.row_bytes));
        let row_slice = &mut out[start..];
        if is_png {
            self.decode_png_row(tag, row_slice)?;
        } else {
            self.decode_tiff_row(row_slice);
        }
        Ok(self.row_bytes)
    }
}
