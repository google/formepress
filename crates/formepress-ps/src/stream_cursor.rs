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

//! Single-byte-accurate PostScript stream cursors and step-wise filter wrappers.
//!
//! Unlike PDF streams (which carry explicit `/Length` dictionaries ahead of raw
//! data), PostScript streams interleave tokenization and raw operator reads
//! (`read`, `readstring`, `readline`, `readhexstring`, `filter`, `eexec`, and
//! inline `image` operators) on the exact same live `currentfile` cursor.
//!
//! This module defines the [`ByteSource`] cursor contract, [`SliceStream`], and
//! step-wise [`StreamFilter`] / [`FilterStream`] transducers guaranteeing zero
//! unrequested lookahead past token or filter EOD boundaries.

use std::collections::VecDeque;
use std::fmt;

/// Default decoded-byte cap per filter stream (256 MiB) to stop bombs.
pub const DEFAULT_FILTER_OUTPUT_LIMIT: u64 = 256 * 1024 * 1024;

/// Maximum recursive filter chain depth permitted in stream tables.
pub const MAX_FILTER_CHAIN_DEPTH: usize = 16;

/// Maximum open stream entries allocated in a single stream table.
pub const MAX_STREAM_TABLE_ENTRIES: usize = 32_768;

/// Returns true if `b` is a PostScript white-space character per PLRM Table 3.1
/// (`NUL`, `HT`, `LF`, `FF`, `CR`, `SP`).
#[inline]
#[must_use]
pub fn is_ps_whitespace(b: u8) -> bool {
    matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

/// Converts a single ASCII hexadecimal byte (`0-9`, `A-F`, `a-f`) to `0..=15`.
#[inline]
#[must_use]
pub fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Errors produced by stream reads, seeks, or filter decoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub enum StreamError {
    /// Handle does not exist in the stream table.
    InvalidHandle,
    /// Attempted to seek a non-reusable filter or stream.
    NotSeekable,
    /// Destination buffer passed to `readstring` or `readhexstring` was empty,
    /// or `readline` filled its destination buffer before encountering EOL or
    /// EOF (maps to PostScript `rangecheck`).
    RangeCheck,
    /// Malformed encoded data inside a filter (maps to PostScript `ioerror`).
    SyntaxError(&'static str),
    /// Filter produced more bytes than its configured safety cap.
    OutputLimitExceeded {
        /// Configured byte cap that was exceeded.
        limit: u64,
    },
    /// Filter chain exceeded [`MAX_FILTER_CHAIN_DEPTH`] or formed a cycle.
    FilterChainTooDeep,
    /// Cumulative open stream slots or retained memory bytes in the stream
    /// table exceeded safety limits (maps to PostScript `limitcheck`).
    TableLimitExceeded,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHandle => write!(f, "invalid stream handle"),
            Self::NotSeekable => write!(f, "stream is not seekable"),
            Self::RangeCheck => {
                write!(
                    f,
                    "stream read destination buffer empty or overflowed (rangecheck)"
                )
            }
            Self::SyntaxError(msg) => write!(f, "stream syntax error: {msg}"),
            Self::OutputLimitExceeded { limit } => {
                write!(f, "filter decoded output exceeded {limit} bytes")
            }
            Self::FilterChainTooDeep => write!(f, "filter chain depth limit exceeded or cyclic"),
            Self::TableLimitExceeded => write!(f, "stream table resource limit exceeded"),
        }
    }
}

impl std::error::Error for StreamError {}

/// Single-byte-accurate input cursor shared by the PostScript scanner, VM file
/// operators, and layered decoding filters.
pub trait ByteSource {
    /// Consumes and returns the next byte, or `Ok(None)` at EOF/EOD.
    fn next_byte(&mut self) -> Result<Option<u8>, StreamError>;

    /// Inspects the next byte without consuming it.
    fn peek_byte(&mut self) -> Result<Option<u8>, StreamError> {
        let Some(b) = self.next_byte()? else {
            return Ok(None);
        };
        self.unread_byte(b);
        Ok(Some(b))
    }

    /// Pushes `byte` back onto the front of the stream so the next
    /// [`Self::next_byte`] yields it again.
    fn unread_byte(&mut self, byte: u8);

    /// Logical number of bytes consumed from this stream (adjusted for unread
    /// bytes).
    fn offset(&self) -> u64;

    /// If the next byte is `\n`, consumes it. Call right after consuming `\r`
    /// to treat `\r\n` as a single PLRM §3.2 end-of-line marker without
    /// consuming any non-`\n` following byte.
    fn consume_lf_after_cr(&mut self) -> Result<(), StreamError> {
        if self.peek_byte()? == Some(b'\n') {
            let _ = self.next_byte()?;
        }
        Ok(())
    }

    /// Implements PostScript `readstring`: fills `buf` until full or EOF,
    /// returning `(bytes_written, filled_completely)`.
    ///
    /// Returns [`StreamError::RangeCheck`] if `buf` is empty per PLRM §8.2.
    fn read_exact_into(&mut self, buf: &mut [u8]) -> Result<(usize, bool), StreamError> {
        if buf.is_empty() {
            return Err(StreamError::RangeCheck);
        }
        let mut i = 0usize;
        while i < buf.len() {
            match self.next_byte()? {
                Some(b) => {
                    buf[i] = b;
                    i += 1;
                }
                None => return Ok((i, false)),
            }
        }
        Ok((i, true))
    }

    /// Implements PostScript `readline`: copies bytes up to `\n`, `\r`, or
    /// `\r\n` into `buf` (excluding the line terminator).
    ///
    /// Returns `(len, true)` if a newline terminated the line, `(len, false)` if
    /// terminated by EOF, or `Err(StreamError::RangeCheck)` if `buf` filled
    /// before reaching an EOL or EOF (leaving the overflowing byte unread on the
    /// stream). Matching PLRM §8.2, an empty `buf` succeeds on an empty line
    /// (`(0, true)`) or immediate EOF (`(0, false)`), and raises `RangeCheck` on
    /// any non-EOL byte.
    fn read_line_into(&mut self, buf: &mut [u8]) -> Result<(usize, bool), StreamError> {
        let mut i = 0usize;
        loop {
            let Some(b) = self.next_byte()? else {
                return Ok((i, false));
            };
            match b {
                b'\n' => return Ok((i, true)),
                b'\r' => {
                    self.consume_lf_after_cr()?;
                    return Ok((i, true));
                }
                _ => {
                    if i >= buf.len() {
                        self.unread_byte(b);
                        return Err(StreamError::RangeCheck);
                    }
                    buf[i] = b;
                    i += 1;
                }
            }
        }
    }

    /// Implements PostScript `readhexstring`: reads pairs of ASCII hex digits
    /// into `buf`, silently skipping all non-hex bytes per PLRM §3.8.4.
    ///
    /// Returns [`StreamError::RangeCheck`] if `buf` is empty per PLRM §8.2. An
    /// odd final hexadecimal digit before EOF pads its low nibble with `0` and
    /// returns `(bytes_written, false)`.
    fn read_hex_into(&mut self, buf: &mut [u8]) -> Result<(usize, bool), StreamError> {
        if buf.is_empty() {
            return Err(StreamError::RangeCheck);
        }
        let mut i = 0usize;
        while i < buf.len() {
            let Some(hi) = next_hex_nibble_ignoring_other(self)? else {
                return Ok((i, false));
            };
            match next_hex_nibble_ignoring_other(self)? {
                Some(lo) => {
                    buf[i] = (hi << 4) | lo;
                    i += 1;
                }
                None => {
                    buf[i] = hi << 4;
                    return Ok((i + 1, false));
                }
            }
        }
        Ok((i, true))
    }

    /// Reads all remaining bytes up to EOF into a `Vec<u8>`, enforcing
    /// `max_bytes`.
    ///
    /// # Errors
    ///
    /// Propagates any [`StreamError`] from [`Self::next_byte`] or returns
    /// [`StreamError::OutputLimitExceeded`] once `max_bytes` bytes have been read.
    fn drain_to_vec(&mut self, max_bytes: u64) -> Result<Vec<u8>, StreamError> {
        let mut out = Vec::new();
        while let Some(b) = self.next_byte()? {
            if out.len() as u64 >= max_bytes {
                return Err(StreamError::OutputLimitExceeded { limit: max_bytes });
            }
            out.push(b);
        }
        Ok(out)
    }
}

/// Scans `src` for the next ASCII hexadecimal digit (`0..=15`), silently
/// discarding all intervening non-hexadecimal bytes per PLRM `readhexstring`.
fn next_hex_nibble_ignoring_other<S: ByteSource + ?Sized>(
    src: &mut S,
) -> Result<Option<u8>, StreamError> {
    while let Some(b) = src.next_byte()? {
        if let Some(n) = hex_nibble(b) {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

/// Borrowed in-memory byte slice cursor implementing [`ByteSource`].
///
/// # Examples
///
/// ```
/// use formepress_ps::stream_cursor::{ByteSource, SliceStream};
///
/// let mut s = SliceStream::new(b"hello\r\nrest");
/// let mut line = [0u8; 8];
/// assert_eq!(s.read_line_into(&mut line).unwrap(), (5, true));
/// assert_eq!(&line[..5], b"hello");
/// assert_eq!(s.drain_to_vec(16).unwrap(), b"rest");
/// ```
#[derive(Debug, Clone, Default)]
pub struct SliceStream<'data> {
    data: &'data [u8],
    pos: usize,
    pushback: Vec<u8>,
}

impl<'data> SliceStream<'data> {
    /// Wraps `data` at byte offset `0`.
    #[must_use]
    pub fn new(data: &'data [u8]) -> Self {
        Self {
            data,
            pos: 0,
            pushback: Vec::new(),
        }
    }

    /// Returns the logical byte offset in the backing slice adjusted for any
    /// unread pushback bytes. Prefer [`ByteSource`] methods for normal reading.
    #[must_use]
    pub fn raw_position(&self) -> usize {
        self.pos.saturating_sub(self.pushback.len())
    }
}

impl ByteSource for SliceStream<'_> {
    fn next_byte(&mut self) -> Result<Option<u8>, StreamError> {
        if let Some(b) = self.pushback.pop() {
            return Ok(Some(b));
        }
        if let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            Ok(Some(b))
        } else {
            Ok(None)
        }
    }

    fn peek_byte(&mut self) -> Result<Option<u8>, StreamError> {
        if let Some(&b) = self.pushback.last() {
            return Ok(Some(b));
        }
        Ok(self.data.get(self.pos).copied())
    }

    fn unread_byte(&mut self, byte: u8) {
        self.pushback.push(byte);
    }

    fn offset(&self) -> u64 {
        (self.pos as u64).saturating_sub(self.pushback.len() as u64)
    }
}

/// Incremental decoding transducer used by [`FilterStream`] and stream tables.
///
/// Implementations MUST consume only the source bytes required to produce the
/// next decoded unit (or confirm EOD), never over-reading past a filter's EOD
/// marker on `src`.
pub trait StreamFilter: fmt::Debug {
    /// Appends the next chunk of decoded bytes to `out` and returns the number
    /// of bytes appended (`Ok(0)` indicates EOD).
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError>;

    /// Approximate heap bytes retained internally by this filter instance so
    /// stream tables can charge stateful filters against their cumulative
    /// live-memory budget.
    fn retained_bytes(&self) -> usize {
        0
    }
}

/// Owned wrapper combining a [`ByteSource`] with a [`StreamFilter`].
#[derive(Debug)]
pub struct FilterStream<S> {
    src: S,
    filter: Box<dyn StreamFilter>,
    buf: VecDeque<u8>,
    scratch: Vec<u8>,
    pushback: Vec<u8>,
    produced: u64,
    delivered: u64,
    limit: u64,
    eof: bool,
}

impl<S: ByteSource> FilterStream<S> {
    /// Wraps `src` in `filter` with the default output safety limit.
    #[must_use]
    pub fn new(src: S, filter: Box<dyn StreamFilter>) -> Self {
        Self::new_with_limit(src, filter, DEFAULT_FILTER_OUTPUT_LIMIT)
    }

    /// Wraps `src` in `filter`, returning [`StreamError::OutputLimitExceeded`]
    /// if more than `limit` decoded bytes are produced.
    #[must_use]
    pub fn new_with_limit(src: S, filter: Box<dyn StreamFilter>, limit: u64) -> Self {
        Self {
            src,
            filter,
            buf: VecDeque::new(),
            scratch: Vec::new(),
            pushback: Vec::new(),
            produced: 0,
            delivered: 0,
            limit,
            eof: false,
        }
    }

    /// Consumes the filter stream and returns the underlying source stream at
    /// the exact byte position following whatever the filter read.
    #[must_use]
    pub fn into_inner(self) -> S {
        self.src
    }

    /// Pulls decoded chunks from the wrapped filter until at least one output
    /// byte is buffered or EOD is reached, enforcing `self.limit`.
    fn fill_buf(&mut self) -> Result<(), StreamError> {
        while self.buf.is_empty() && !self.eof {
            self.scratch.clear();
            let reported = self.filter.pull(&mut self.src, &mut self.scratch)?;
            let produced_now = self.scratch.len();
            if reported == 0 && produced_now == 0 {
                self.eof = true;
                break;
            }
            if produced_now == 0 {
                continue;
            }
            self.produced = self.produced.saturating_add(produced_now as u64);
            if self.produced > self.limit {
                self.eof = true;
                return Err(StreamError::OutputLimitExceeded { limit: self.limit });
            }
            self.buf.extend(self.scratch.iter().copied());
        }
        Ok(())
    }
}

impl<S: ByteSource> ByteSource for FilterStream<S> {
    fn next_byte(&mut self) -> Result<Option<u8>, StreamError> {
        if let Some(b) = self.pushback.pop() {
            self.delivered += 1;
            return Ok(Some(b));
        }
        self.fill_buf()?;
        if let Some(b) = self.buf.pop_front() {
            self.delivered += 1;
            Ok(Some(b))
        } else {
            Ok(None)
        }
    }

    fn peek_byte(&mut self) -> Result<Option<u8>, StreamError> {
        if let Some(&b) = self.pushback.last() {
            return Ok(Some(b));
        }
        self.fill_buf()?;
        Ok(self.buf.front().copied())
    }

    fn unread_byte(&mut self, byte: u8) {
        self.delivered = self.delivered.saturating_sub(1);
        self.pushback.push(byte);
    }

    fn offset(&self) -> u64 {
        self.delivered
    }
}
