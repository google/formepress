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

//! Built-in PostScript Level 2/3 decoding filters over [`ByteSource`].
//!
//! Implements pure-Rust PLRM §3.13.3 stream filters (`/ASCIIHexDecode`,
//! `/ASCII85Decode`, `/RunLengthDecode`, `/SubFileDecode`) and Adobe Type 1
//! Font Format §7.2 `eexec` decryption (`55665` rolling cipher), stopping
//! immediately at each filter's end-of-data (EOD) marker without reading ahead
//! into trailing PostScript tokens.

use std::collections::VecDeque;
use std::mem;

use crate::stream_cursor::{ByteSource, StreamError, StreamFilter, hex_nibble, is_ps_whitespace};

/// PLRM §3.13.3 `/ASCIIHexDecode` filter.
///
/// Decodes pairs of hexadecimal digits while skipping PostScript whitespace.
/// Stops immediately upon consuming the `>` EOD delimiter; an odd final nibble
/// is padded with `0` in its low 4 bits. By design, raw source EOF without a
/// trailing `>` is also accepted cleanly as EOD to tolerate bounded string and
/// subfile filter sources produced by real-world PostScript writers.
///
/// # Examples
///
/// ```
/// use formepress_ps::filters_builtin::AsciiHexDecodeFilter;
/// use formepress_ps::stream_cursor::{ByteSource, FilterStream, SliceStream};
///
/// let mut f = FilterStream::new(SliceStream::new(b"48 69>rest"), Box::new(AsciiHexDecodeFilter::new()));
/// assert_eq!(f.drain_to_vec(16).unwrap(), b"Hi");
/// assert_eq!(f.into_inner().drain_to_vec(16).unwrap(), b"rest");
/// ```
#[derive(Debug, Clone, Default)]
pub struct AsciiHexDecodeFilter {
    done: bool,
}

impl AsciiHexDecodeFilter {
    /// Creates a new `/ASCIIHexDecode` stream filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the next valid hexadecimal nibble or returns `Ok(None)` at EOF / `>`.
    fn next_hex_or_eod(&mut self, src: &mut dyn ByteSource) -> Result<Option<u8>, StreamError> {
        loop {
            let Some(b) = src.next_byte()? else {
                self.done = true;
                return Ok(None);
            };
            if b == b'>' {
                self.done = true;
                return Ok(None);
            }
            if is_ps_whitespace(b) {
                continue;
            }
            if let Some(n) = hex_nibble(b) {
                return Ok(Some(n));
            }
            self.done = true;
            return Err(StreamError::SyntaxError(
                "invalid digit in ASCIIHexDecode stream",
            ));
        }
    }
}

impl StreamFilter for AsciiHexDecodeFilter {
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        let Some(hi) = self.next_hex_or_eod(src)? else {
            return Ok(0);
        };
        let lo = self.next_hex_or_eod(src)?.unwrap_or(0);
        out.push((hi << 4) | lo);
        Ok(1)
    }
}

/// PLRM §3.13.3 `/ASCII85Decode` filter.
///
/// Decodes base-85 tuples (`'!'..='u'`, plus `'z'` shorthand for four zero
/// bytes on group boundaries) and stops immediately upon consuming the two-byte
/// `~>` EOD sequence without reading past `>`. Invalid characters, malformed
/// `~` markers, solitary trailing digits, `'z'` mid-group, and `u32` overflows
/// raise [`StreamError::SyntaxError`]; raw source EOF on a valid tuple boundary
/// is accepted leniently as EOD for compatibility with truncated streams.
#[derive(Debug, Clone, Default)]
pub struct Ascii85DecodeFilter {
    done: bool,
}

impl Ascii85DecodeFilter {
    /// Creates a new `/ASCII85Decode` stream filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl StreamFilter for Ascii85DecodeFilter {
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        let mut tuple = [0u8; 5];
        let mut count = 0usize;

        while count < 5 {
            let Some(b) = src.next_byte()? else {
                self.done = true;
                break;
            };
            if is_ps_whitespace(b) {
                continue;
            }
            if b == b'~' {
                // Consume the terminating `>` (allowing optional intervening PS
                // whitespace injected by line-wrapped mailers/spoolers).
                loop {
                    match src.next_byte()? {
                        Some(b'>') => break,
                        Some(ws) if is_ps_whitespace(ws) => continue,
                        _ => {
                            self.done = true;
                            return Err(StreamError::SyntaxError(
                                "malformed ~> EOD marker in ASCII85Decode stream",
                            ));
                        }
                    }
                }
                self.done = true;
                break;
            }
            if b == b'z' {
                if count != 0 {
                    self.done = true;
                    return Err(StreamError::SyntaxError(
                        "'z' inside partial group in ASCII85Decode stream",
                    ));
                }
                out.extend_from_slice(&[0, 0, 0, 0]);
                return Ok(4);
            }
            if !(b'!'..=b'u').contains(&b) {
                self.done = true;
                return Err(StreamError::SyntaxError(
                    "out-of-range digit in ASCII85Decode stream",
                ));
            }
            tuple[count] = b - b'!';
            count += 1;
        }

        if count == 0 {
            return Ok(0);
        }
        if count == 1 {
            self.done = true;
            return Err(StreamError::SyntaxError(
                "single trailing digit in ASCII85Decode stream",
            ));
        }
        for slot in &mut tuple[count..5] {
            *slot = 84; // Pad partial tuple with 'u' (84) per PLRM §3.13.3.
        }

        let mut acc = 0u64;
        for &d in &tuple {
            acc = acc * 85 + u64::from(d);
        }
        if acc > u64::from(u32::MAX) {
            self.done = true;
            return Err(StreamError::SyntaxError(
                "ASCII85Decode 5-tuple overflows 32-bit unsigned integer",
            ));
        }
        let bytes = (acc as u32).to_be_bytes();
        let emit = count - 1;
        out.extend_from_slice(&bytes[..emit]);
        Ok(emit)
    }
}

/// PLRM §3.13.3 `/RunLengthDecode` (PackBits) filter.
///
/// Control byte `b`:
/// - `0..=127`: copy the next `b + 1` literal bytes.
/// - `129..=255`: repeat the single following byte `257 - b` times.
/// - `128`: EOD (stops immediately without reading any trailing bytes).
///
/// Raw source EOF without a trailing `128` byte (including truncated final
/// packets) yields whatever literal bytes were available and terminates cleanly
/// at EOD for best-effort recovery on truncated inline image streams.
#[derive(Debug, Clone, Default)]
pub struct RunLengthDecodeFilter {
    done: bool,
}

impl RunLengthDecodeFilter {
    /// Creates a new `/RunLengthDecode` (PackBits) stream filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl StreamFilter for RunLengthDecodeFilter {
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        let Some(ctrl) = src.next_byte()? else {
            self.done = true;
            return Ok(0);
        };
        match ctrl {
            128 => {
                self.done = true;
                Ok(0)
            }
            0..=127 => {
                let len = usize::from(ctrl) + 1;
                let start_len = out.len();
                out.reserve(len);
                for _ in 0..len {
                    match src.next_byte()? {
                        Some(b) => out.push(b),
                        None => {
                            self.done = true;
                            break;
                        }
                    }
                }
                Ok(out.len() - start_len)
            }
            129..=255 => {
                let repeat = 257usize - usize::from(ctrl);
                let Some(val) = src.next_byte()? else {
                    self.done = true;
                    return Ok(0);
                };
                out.resize(out.len() + repeat, val);
                Ok(repeat)
            }
        }
    }
}

/// PLRM §3.13.3 `/SubFileDecode` filter.
///
/// Behaviour parameterized by `(eod_count, eod_string)` per PLRM 3rd Edition
/// Table 3.23 (p. 152):
/// - `eod_string` empty and `eod_count == 0`: passes all bytes until source EOF.
/// - `eod_string` empty and `eod_count > 0`: passes exactly `eod_count` bytes and stops without
///   consuming byte `eod_count + 1`.
/// - `eod_string` non-empty and `eod_count == 0`: consumes through the first occurrence of
///   `eod_string`, omitting that marker from the output.
/// - `eod_string` non-empty and `eod_count > 0`: passes all data up to and **including** the
///   `eod_count`-th occurrence of `eod_string`, then stops immediately without reading past it.
///
/// Pattern matching uses a precomputed Knuth-Morris-Pratt (KMP) prefix table so
/// adversarial 65,535-byte `EODString` patterns run in strict `O(N + M)` time
/// while maintaining zero lookahead beyond the closing byte of `eod_string`.
#[derive(Debug, Clone)]
pub struct SubFileDecodeFilter {
    eod_count: u64,
    eod_string: Vec<u8>,
    lps: Vec<usize>,
    matched: usize,
    bytes_passed: u64,
    markers_seen: u64,
    done: bool,
}

impl SubFileDecodeFilter {
    /// Creates a new `/SubFileDecode` filter configured with `eod_count` and
    /// `eod_string`.
    #[must_use]
    pub fn new(eod_count: u64, eod_string: Vec<u8>) -> Self {
        let lps = build_kmp_lps(&eod_string);
        Self {
            eod_count,
            eod_string,
            lps,
            matched: 0,
            bytes_passed: 0,
            markers_seen: 0,
            done: false,
        }
    }
}

/// Computes the KMP longest-proper-prefix-suffix failure table for `pat` in
/// `O(pat.len())` time.
fn build_kmp_lps(pat: &[u8]) -> Vec<usize> {
    let mut lps = vec![0usize; pat.len()];
    let mut len = 0usize;
    for i in 1..pat.len() {
        while len > 0 && pat[len] != pat[i] {
            len = lps[len - 1];
        }
        if pat[len] == pat[i] {
            len += 1;
        }
        lps[i] = len;
    }
    lps
}

impl StreamFilter for SubFileDecodeFilter {
    fn retained_bytes(&self) -> usize {
        self.eod_string
            .len()
            .saturating_add(self.lps.len().saturating_mul(mem::size_of::<u64>()))
    }

    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        if self.eod_string.is_empty() {
            if self.eod_count > 0 && self.bytes_passed >= self.eod_count {
                self.done = true;
                return Ok(0);
            }
            let Some(b) = src.next_byte()? else {
                self.done = true;
                return Ok(0);
            };
            self.bytes_passed += 1;
            if self.eod_count > 0 && self.bytes_passed >= self.eod_count {
                self.done = true;
            }
            out.push(b);
            return Ok(1);
        }

        let pat_len = self.eod_string.len();
        loop {
            let m = self.matched;
            let Some(b) = src.next_byte()? else {
                // Flush any held-back partial prefix of `eod_string` at EOF.
                if m > 0 {
                    out.extend_from_slice(&self.eod_string[..m]);
                }
                self.matched = 0;
                self.done = true;
                return Ok(m);
            };

            let mut next_m = m;
            while next_m > 0 && self.eod_string[next_m] != b {
                next_m = self.lps[next_m - 1];
            }
            if self.eod_string[next_m] == b {
                next_m += 1;
            }

            if next_m == pat_len {
                self.matched = 0;
                if self.eod_count == 0 {
                    self.done = true;
                    return Ok(0);
                }
                self.markers_seen += 1;
                out.extend_from_slice(&self.eod_string);
                if self.markers_seen >= self.eod_count {
                    self.done = true;
                }
                return Ok(pat_len);
            }

            self.matched = next_m;
            let emit_len = (m + 1) - next_m;
            if emit_len > 0 {
                if next_m == 0 {
                    out.extend_from_slice(&self.eod_string[..m]);
                    out.push(b);
                } else {
                    out.extend_from_slice(&self.eod_string[..emit_len]);
                }
                return Ok(emit_len);
            }
        }
    }
}

/// Adobe Type 1 Font Format §7.2 `eexec` decryption filter.
///
/// Automatically distinguishes ASCII hexadecimal vs. raw binary `eexec`
/// streams without leaking leading binary bytes, maintains the `R = 55665`
/// rolling cipher state (`C1 = 52845`, `C2 = 22719`), and discards the 4 random
/// seed bytes before yielding decrypted PostScript text.
#[derive(Debug, Clone)]
pub struct EexecDecodeFilter {
    mode: EexecMode,
    r: u16,
    seed_discard_remaining: u8,
    pending_binary: VecDeque<u8>,
    done: bool,
}

/// Input encoding detected from the leading bytes of an `eexec` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EexecMode {
    Undecided,
    Hex,
    Binary,
}

impl Default for EexecDecodeFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl EexecDecodeFilter {
    const INITIAL_KEY: u16 = 55665;
    const C1: u16 = 52845;
    const C2: u16 = 22719;

    /// Creates a new Type 1 `eexec` decryption filter initialized to key `55665`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mode: EexecMode::Undecided,
            r: Self::INITIAL_KEY,
            seed_discard_remaining: 4,
            pending_binary: VecDeque::new(),
            done: false,
        }
    }

    /// Decrypts a single `eexec` cipher byte and advances the rolling key `r`.
    #[inline]
    fn decrypt_byte(&mut self, cipher: u8) -> u8 {
        let plain = cipher ^ ((self.r >> 8) as u8);
        self.r = self
            .r
            .wrapping_add(u16::from(cipher))
            .wrapping_mul(Self::C1)
            .wrapping_add(Self::C2);
        plain
    }

    /// Skips any leading `' '`, `'\t'`, `'\r'`, or `'\n'` bytes and inspects
    /// the next 4 raw bytes of `src` to distinguish ASCII hexadecimal vs. raw
    /// binary `eexec` input per PLRM §8.2 (`eexec`, p. 580) and Adobe Type 1
    /// Font Format §7.2 Rules 1 & 2.
    fn detect_mode(&mut self, src: &mut dyn ByteSource) -> Result<(), StreamError> {
        let mut head = [0u8; 4];
        let mut head_len = 0usize;
        while let Some(b) = src.next_byte()? {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                continue;
            }
            head[0] = b;
            head_len = 1;
            break;
        }
        while head_len > 0 && head_len < 4 {
            let Some(b) = src.next_byte()? else {
                break;
            };
            head[head_len] = b;
            head_len += 1;
        }

        if head_len == 4 && head.iter().all(u8::is_ascii_hexdigit) {
            for chunk in head.as_chunks::<2>().0 {
                let hi = hex_nibble(chunk[0]).unwrap_or(0);
                let lo = hex_nibble(chunk[1]).unwrap_or(0);
                self.pending_binary.push_back((hi << 4) | lo);
            }
            self.mode = EexecMode::Hex;
        } else {
            self.pending_binary.extend(head[..head_len].iter().copied());
            self.mode = EexecMode::Binary;
        }
        Ok(())
    }

    /// Reads the next raw encrypted byte according to the detected [`EexecMode`],
    /// leaving any trailing non-hexadecimal outer tokens unconsumed in `Hex` mode.
    fn next_cipher_byte(&mut self, src: &mut dyn ByteSource) -> Result<Option<u8>, StreamError> {
        if let Some(b) = self.pending_binary.pop_front() {
            return Ok(Some(b));
        }
        match self.mode {
            EexecMode::Undecided => Ok(None),
            EexecMode::Binary => src.next_byte(),
            EexecMode::Hex => {
                let (hi, hi_raw) = loop {
                    let Some(b) = src.next_byte()? else {
                        self.done = true;
                        return Ok(None);
                    };
                    if is_ps_whitespace(b) {
                        continue;
                    }
                    if let Some(n) = hex_nibble(b) {
                        break (n, b);
                    }
                    // Hit the start of a trailing outer token: push the non-hex
                    // byte back so the outer scanner sees the full token intact.
                    src.unread_byte(b);
                    self.done = true;
                    return Ok(None);
                };
                let mut saw_ws = false;
                let lo = loop {
                    let Some(b) = src.next_byte()? else {
                        self.done = true;
                        break 0;
                    };
                    if is_ps_whitespace(b) {
                        saw_ws = true;
                        continue;
                    }
                    if let Some(n) = hex_nibble(b) {
                        break n;
                    }
                    // If whitespace separated `hi_raw` from `b`, `hi_raw` was a
                    // trailing odd hex nibble rather than the start of an outer
                    // operator; push back only `b` and zero-pad the low nibble.
                    if saw_ws {
                        src.unread_byte(b);
                        self.done = true;
                        break 0;
                    }
                    // `hi_raw` was actually the leading hex-looking letter of an
                    // outer PostScript operator such as `cleartomark` (`'c'`).
                    // Push both bytes back in reverse order.
                    src.unread_byte(b);
                    src.unread_byte(hi_raw);
                    self.done = true;
                    return Ok(None);
                };
                Ok(Some((hi << 4) | lo))
            }
        }
    }
}

impl StreamFilter for EexecDecodeFilter {
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        if self.mode == EexecMode::Undecided {
            self.detect_mode(src)?;
        }
        loop {
            let Some(cipher) = self.next_cipher_byte(src)? else {
                self.done = true;
                return Ok(0);
            };
            let plain = self.decrypt_byte(cipher);
            if self.seed_discard_remaining > 0 {
                self.seed_discard_remaining -= 1;
                continue;
            }
            out.push(plain);
            return Ok(1);
        }
    }
}
