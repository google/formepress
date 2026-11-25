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

//! Integration tests for [`formepress_ps::stream_cursor`].

use formepress_ps::stream_cursor::{
    ByteSource, FilterStream, SliceStream, StreamError, StreamFilter, hex_nibble, is_ps_whitespace,
};

#[derive(Debug)]
struct StopAtBangFilter {
    done: bool,
}

impl StreamFilter for StopAtBangFilter {
    fn pull(&mut self, src: &mut dyn ByteSource, out: &mut Vec<u8>) -> Result<usize, StreamError> {
        if self.done {
            return Ok(0);
        }
        let Some(b) = src.next_byte()? else {
            self.done = true;
            return Ok(0);
        };
        if b == b'!' {
            self.done = true;
            return Ok(0);
        }
        out.push(b);
        Ok(1)
    }
}

#[test]
fn slice_stream_supports_interleaved_readline_readstring_and_unread() {
    let mut s = SliceStream::new(b"line1\r\nline2\rrawABCD48 65 6c>after");
    let mut buf = [0u8; 16];

    let (n1, nl1) = s.read_line_into(&mut buf).expect("line1");
    assert_eq!((&buf[..n1], nl1), (b"line1".as_slice(), true));

    let (n2, nl2) = s.read_line_into(&mut buf).expect("line2");
    assert_eq!((&buf[..n2], nl2), (b"line2".as_slice(), true));

    let mut raw = [0u8; 7];
    let (nr, full) = s.read_exact_into(&mut raw).expect("raw readstring");
    assert_eq!((nr, full, raw.as_slice()), (7, true, b"rawABCD".as_slice()));

    // Push back a byte and verify offset rewinds and peek sees it.
    let pos_before = s.offset();
    s.unread_byte(b'X');
    assert_eq!(s.offset(), pos_before - 1);
    assert_eq!(s.raw_position() as u64, pos_before - 1);
    assert_eq!(s.peek_byte(), Ok(Some(b'X')));
    assert_eq!(s.next_byte(), Ok(Some(b'X')));

    let mut hex_out = [0u8; 3];
    let (nh, hfull) = s.read_hex_into(&mut hex_out).expect("readhexstring");
    // '48', '65', '6c' -> "Hel"
    assert_eq!(
        (nh, hfull, hex_out.as_slice()),
        (3, true, b"Hel".as_slice())
    );

    let rest = s.drain_to_vec(1024).expect("tail");
    assert_eq!(rest, b">after");
}

#[test]
fn readline_overflow_and_empty_buffer_follow_plrm_contract() {
    let mut s = SliceStream::new(b"toolong\n");
    let mut tiny = [0u8; 4];
    assert_eq!(s.read_line_into(&mut tiny), Err(StreamError::RangeCheck));
    assert_eq!(&tiny, b"tool");

    // Catching `rangecheck` in PostScript `stopped` can resume reading the
    // remainder starting right at `'o'`, with zero dropped bytes.
    let (n, nl) = s.read_line_into(&mut tiny).expect("tail fits in 4 bytes");
    assert_eq!((&tiny[..n], nl), (b"ong".as_slice(), true));

    // Empty buffer `()` on an empty line consumes the EOL and returns `(0, true)`.
    let mut empty_line = SliceStream::new(b"\nX");
    assert_eq!(empty_line.read_line_into(&mut []), Ok((0usize, true)));
    assert_eq!(empty_line.next_byte(), Ok(Some(b'X')));

    // Empty buffer `()` at EOF returns `(0, false)`.
    let mut eof_stream = SliceStream::new(b"");
    assert_eq!(eof_stream.read_line_into(&mut []), Ok((0usize, false)));

    // Empty buffer `()` on a non-empty line raises `RangeCheck` and leaves the
    // first byte unread.
    let mut non_empty = SliceStream::new(b"abc\n");
    assert_eq!(
        non_empty.read_line_into(&mut []),
        Err(StreamError::RangeCheck)
    );
    assert_eq!(non_empty.next_byte(), Ok(Some(b'a')));
}

#[test]
fn readstring_and_readhexstring_enforce_plrm_empty_buffer_and_odd_nibble_eof() {
    let mut s = SliceStream::new(b"AB");
    assert_eq!(s.read_exact_into(&mut []), Err(StreamError::RangeCheck));
    assert_eq!(s.read_hex_into(&mut []), Err(StreamError::RangeCheck));

    // Odd final nibble hitting EOF on the final byte of `buf` MUST return
    // `(bytes_written, false)` rather than reporting the buffer as full before EOF.
    let mut one = [0u8; 1];
    assert_eq!(
        SliceStream::new(b"5").read_hex_into(&mut one),
        Ok((1usize, false))
    );
    assert_eq!(one, [0x50]);

    let mut two = [0u8; 2];
    assert_eq!(
        SliceStream::new(b"41 5").read_hex_into(&mut two),
        Ok((2usize, false))
    );
    assert_eq!(two, [0x41, 0x50]);

    assert_eq!(hex_nibble(b'f'), Some(15u8));
    assert_eq!(hex_nibble(b'G'), None);
    assert!(is_ps_whitespace(0x00));
    assert!(!is_ps_whitespace(0x0B));
}

#[test]
fn filter_stream_preserves_trailing_source_cursor_and_enforces_output_limit() {
    let mut f = FilterStream::new(
        SliceStream::new(b"abcd!trailing"),
        Box::new(StopAtBangFilter { done: false }),
    );
    assert_eq!(f.peek_byte(), Ok(Some(b'a')));
    assert_eq!(f.next_byte(), Ok(Some(b'a')));
    f.unread_byte(b'Z');
    assert_eq!(f.offset(), 0);
    assert_eq!(f.drain_to_vec(64).expect("filtered"), b"Zbcd");
    assert_eq!(f.into_inner().drain_to_vec(64).expect("tail"), b"trailing");

    let mut capped = FilterStream::new_with_limit(
        SliceStream::new(b"abcdef!"),
        Box::new(StopAtBangFilter { done: false }),
        3,
    );
    assert_eq!(
        capped.drain_to_vec(64),
        Err(StreamError::OutputLimitExceeded { limit: 3 })
    );
    assert_eq!(capped.next_byte(), Ok(None));
}
