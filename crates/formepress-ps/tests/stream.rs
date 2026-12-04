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

//! Integration tests for [`formepress_ps::stream`].

use formepress_ps::stream::{
    Ascii85DecodeFilter, AsciiHexDecodeFilter, ByteSource, MAX_FILTER_CHAIN_DEPTH,
    MAX_STREAM_TABLE_ENTRIES, RunLengthDecodeFilter, StreamError, StreamTable, SubFileDecodeFilter,
};

#[test]
fn stream_table_shares_live_currentfile_across_filters_and_reusable_streams() {
    let mut table = StreamTable::new();
    let main_id = table
        .try_open_memory(b"9jqo^~>NEXT_TOKEN".to_vec(), false)
        .expect("open main");

    // Layer ASCII85 over main_id (`currentfile /ASCII85Decode filter`), drain it,
    // close the filter (`close_target = false`), and verify `main_id` sits right
    // at `NEXT_TOKEN`.
    let a85_id = table
        .try_open_filter(main_id, Box::new(Ascii85DecodeFilter::new()), false, 1024)
        .expect("open filter");
    assert_eq!(table.cursor(a85_id).id(), a85_id);
    assert_eq!(table.cursor(a85_id).drain_to_vec(64).expect("a85"), b"Man ");
    assert_eq!(table.bytes_available(a85_id), Ok(None));
    table.close(a85_id).expect("close filter");
    assert!(table.is_open(main_id));

    // Wrap the remaining bytes of `main_id` in a ReusableStreamDecode stream and
    // verify seek/reset and PLRM `bytesavailable` semantics.
    let reusable_id = table
        .open_reusable_from(main_id, false, 1024)
        .expect("reusable");
    assert!(!table.is_open(main_id)); // non-reusable memory auto-closed at EOF
    assert_eq!(table.bytes_available(main_id), Ok(None));

    let mut first4 = [0u8; 4];
    table
        .cursor(reusable_id)
        .read_exact_into(&mut first4)
        .expect("read 4");
    assert_eq!(&first4, b"NEXT");
    assert_eq!(table.position(reusable_id), Ok(4u64));
    assert_eq!(table.bytes_available(reusable_id), Ok(Some(6usize)));

    table.seek(reusable_id, 0).expect("rewind");
    assert_eq!(
        table.cursor(reusable_id).drain_to_vec(64).expect("reread"),
        b"NEXT_TOKEN"
    );
    // Open ReusableStreamDecode at EOF returns 0 available (distinct from closed `-1` / `None`).
    assert_eq!(table.bytes_available(reusable_id), Ok(Some(0usize)));
}

#[test]
fn stream_table_enforces_live_memory_cap_recycles_slots_and_blocks_stale_handles() {
    let mut table = StreamTable::new();
    table.set_max_live_bytes(100);

    let s1 = table
        .try_open_memory(vec![b'A'; 60], true)
        .expect("first 60 bytes");
    assert_eq!(table.live_bytes(), 60);

    assert_eq!(
        table.try_open_memory(vec![b'B'; 50], true),
        Err(StreamError::TableLimitExceeded)
    );
    let src = table
        .try_open_memory(b"\x9dA\x80".to_vec(), false)
        .expect("3-byte rle");
    let filt = table
        .try_open_filter(src, Box::new(RunLengthDecodeFilter::new()), true, 1024)
        .expect("filter");
    assert_eq!(
        table.open_reusable_from(filt, true, 1024),
        Err(StreamError::TableLimitExceeded)
    );

    table.close(s1).expect("close s1");
    table.close(filt).expect("close filt + src");
    assert_eq!(table.live_bytes(), 0);

    let s2 = table
        .try_open_memory(vec![b'B'; 50], true)
        .expect("fits after close");
    // `s1` is now a stale generation handle: PLRM closed-file operations remain
    // benign no-ops / EOF / `-1` without touching `s2` in the recycled slot!
    assert!(!table.is_open(s1));
    assert_eq!(table.bytes_available(s1), Ok(None));
    assert_eq!(table.cursor(s1).next_byte(), Ok(None));
    assert!(table.close(s1).is_ok());

    // Opening a filter or ReusableStreamDecode on a closed handle (`s1`) succeeds
    // and reads as immediate EOF, without disturbing `s2`.
    let closed_filt = table
        .try_open_filter(s1, Box::new(AsciiHexDecodeFilter::new()), true, 1024)
        .expect("filter on closed source");
    assert_eq!(table.cursor(closed_filt).next_byte(), Ok(None));
    table.close(closed_filt).expect("close closed_filt");

    let closed_reusable = table
        .open_reusable_from(s1, true, 1024)
        .expect("reusable on closed source");
    assert_eq!(table.cursor(closed_reusable).next_byte(), Ok(None));
    table.close(closed_reusable).expect("close closed_reusable");

    assert!(table.is_open(s2));
    assert_eq!(table.bytes_available(s2), Ok(Some(50usize)));
    table.close(s2).expect("close s2");

    // Bogus handles (out-of-bounds index or future generation) fail upfront with
    // `InvalidHandle` without charging `live_bytes` or leaking open slots.
    let mut other = StreamTable::new();
    let gen0 = other
        .try_open_memory(b"x".to_vec(), false)
        .expect("other gen0");
    other.close(gen0).expect("close gen0");
    let gen1 = other
        .try_open_memory(b"y".to_vec(), false)
        .expect("other gen1");

    let mut fresh = StreamTable::new();
    assert_eq!(
        fresh.try_open_filter(
            gen0,
            Box::new(SubFileDecodeFilter::new(0, b"EOD".to_vec())),
            false,
            1024,
        ),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(
        fresh.open_reusable_from(gen0, false, 1024),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(fresh.live_bytes(), 0);

    let fresh_gen0 = fresh
        .try_open_memory(b"z".to_vec(), false)
        .expect("fresh gen0");
    assert_eq!(
        fresh.try_open_filter(
            gen1,
            Box::new(SubFileDecodeFilter::new(0, b"EOD".to_vec())),
            false,
            1024,
        ),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(fresh.live_bytes(), 1);
    fresh.close(fresh_gen0).expect("close fresh_gen0");

    // Sequential open/close past `MAX_STREAM_TABLE_ENTRIES` succeeds via slot recycling.
    for _ in 0..(MAX_STREAM_TABLE_ENTRIES + 64) {
        let id = table
            .try_open_memory(b"ok".to_vec(), false)
            .expect("recycled open");
        table.close(id).expect("recycled close");
    }
    assert_eq!(table.live_bytes(), 0);
}

#[test]
fn stream_table_rejects_excessive_filter_chain_depth_without_leaking_upstream() {
    let mut table = StreamTable::new();
    let base = table.try_open_memory(b"41>".to_vec(), false).expect("base");
    let mut head = table
        .try_open_filter(base, Box::new(AsciiHexDecodeFilter::new()), true, 64)
        .expect("depth 1");
    for _ in 1..MAX_FILTER_CHAIN_DEPTH {
        head = table
            .try_open_filter(
                head,
                Box::new(SubFileDecodeFilter::new(0, Vec::new())),
                true,
                64,
            )
            .expect("chain link within MAX_FILTER_CHAIN_DEPTH");
    }

    // Layering one filter past `MAX_FILTER_CHAIN_DEPTH` fails upfront without
    // orphaning `head` or `base`.
    assert_eq!(
        table.try_open_filter(
            head,
            Box::new(SubFileDecodeFilter::new(0, Vec::new())),
            true,
            64,
        ),
        Err(StreamError::FilterChainTooDeep)
    );

    // The valid `MAX_FILTER_CHAIN_DEPTH`-deep chain still reads and cascades
    // `/CloseTarget` closure all the way back to `base`, reclaiming `live_bytes`.
    assert_eq!(
        table.cursor(head).drain_to_vec(64).expect("max depth read"),
        b"A"
    );
    assert!(!table.is_open(base));
    assert_eq!(table.live_bytes(), 0);
    table.close(head).expect("close outer head");

    // Explicit `close` on a full `MAX_FILTER_CHAIN_DEPTH` chain before EOF also
    // cascades cleanly back to `base` with zero leaked `live_bytes`.
    let base2 = table
        .try_open_memory(b"4243>".to_vec(), true)
        .expect("base2");
    let mut head2 = base2;
    for _ in 0..MAX_FILTER_CHAIN_DEPTH {
        head2 = table
            .try_open_filter(
                head2,
                Box::new(SubFileDecodeFilter::new(0, Vec::new())),
                true,
                64,
            )
            .expect("chain2 link");
    }
    assert_eq!(table.live_bytes(), 5);
    table.close(head2).expect("cascade close across full depth");
    assert!(!table.is_open(base2));
    assert_eq!(table.live_bytes(), 0);
}

#[derive(Debug)]
struct BogusProgressFilter;

impl formepress_ps::stream::StreamFilter for BogusProgressFilter {
    fn pull(
        &mut self,
        _src: &mut dyn ByteSource,
        _out: &mut Vec<u8>,
    ) -> Result<usize, StreamError> {
        Ok(1)
    }
}

#[derive(Debug)]
struct HugeRetainedFilter(usize);

impl formepress_ps::stream::StreamFilter for HugeRetainedFilter {
    fn retained_bytes(&self) -> usize {
        self.0
    }

    fn pull(
        &mut self,
        _src: &mut dyn ByteSource,
        _out: &mut Vec<u8>,
    ) -> Result<usize, StreamError> {
        Ok(0)
    }
}

#[test]
fn vacant_slot_rejects_future_generation_handle_and_prevents_cycles() {
    let mut other = StreamTable::new();
    let g0 = other.try_open_memory(b"a".to_vec(), false).expect("g0");
    other.close(g0).expect("close g0");
    let g1 = other.try_open_memory(b"b".to_vec(), false).expect("g1");

    let mut fresh = StreamTable::new();
    let f0 = fresh.try_open_memory(b"x".to_vec(), false).expect("f0");
    fresh
        .close(f0)
        .expect("close f0 leaves slot 0 vacant at gen 0");

    // `g1` has `{index: 0, generation: 1}` while slot 0 is vacant at generation 0.
    // Every operation must reject it with `InvalidHandle` and never create a self-cycle.
    assert_eq!(
        fresh.try_open_filter(g1, Box::new(AsciiHexDecodeFilter::new()), false, 64),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(
        fresh.open_reusable_from(g1, false, 64),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(fresh.close(g1), Err(StreamError::InvalidHandle));
    assert_eq!(fresh.bytes_available(g1), Err(StreamError::InvalidHandle));
    assert_eq!(fresh.position(g1), Err(StreamError::InvalidHandle));
    assert_eq!(fresh.seek(g1, 0), Err(StreamError::InvalidHandle));
    assert_eq!(
        fresh.cursor(g1).next_byte(),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(
        fresh.cursor(g1).peek_byte(),
        Err(StreamError::InvalidHandle)
    );
    assert_eq!(fresh.live_bytes(), 0);
}

#[test]
fn pushback_and_filtered_buffers_are_bounded_by_live_bytes() {
    // 1. Pushback overflow on Memory stream surfaces TableLimitExceeded cleanly.
    let mut table = StreamTable::new();
    table.set_max_live_bytes(16);
    let m = table.try_open_memory(b"hello".to_vec(), true).expect("mem");
    assert_eq!(table.live_bytes(), 5);
    for _ in 0..12 {
        table.cursor(m).unread_byte(b'X');
    }
    assert_eq!(table.live_bytes(), 16);
    assert_eq!(
        table.cursor(m).peek_byte(),
        Err(StreamError::TableLimitExceeded)
    );
    assert_eq!(
        table.cursor(m).next_byte(),
        Err(StreamError::TableLimitExceeded)
    );
    // `seek` clears pushback and restores live_bytes cleanly.
    table.seek(m, 0).expect("seek clears pushback");
    assert_eq!(table.live_bytes(), 5);
    assert_eq!(table.cursor(m).next_byte(), Ok(Some(b'h')));

    // 2. Filtered decode buffers are charged against `max_live_bytes`.
    let mut t2 = StreamTable::new();
    t2.set_max_live_bytes(200);
    // `\x81A\x80` -> RLE repeat of 128 `'A'` bytes (3 raw bytes).
    let src = t2
        .try_open_memory(b"\x81A\x80".to_vec(), true)
        .expect("reusable rle");
    let f1 = t2
        .try_open_filter(src, Box::new(RunLengthDecodeFilter::new()), false, 1024)
        .expect("f1");
    assert_eq!(t2.cursor(f1).peek_byte(), Ok(Some(b'A')));
    assert_eq!(t2.live_bytes(), 3 + 128);

    t2.seek(src, 0).expect("rewind src");
    let f2 = t2
        .try_open_filter(src, Box::new(RunLengthDecodeFilter::new()), false, 1024)
        .expect("f2");
    assert_eq!(
        t2.cursor(f2).peek_byte(),
        Err(StreamError::TableLimitExceeded)
    );
}

#[test]
fn exhausted_filters_auto_close_reclaiming_slots_and_retained_bytes() {
    let mut table = StreamTable::new();
    table.set_max_live_bytes(4096);
    let base = table.try_open_memory(b"ab".to_vec(), true).expect("base");
    for _ in 0..(MAX_STREAM_TABLE_ENTRIES + 16) {
        table.seek(base, 0).expect("rewind");
        let f = table
            .try_open_filter(
                base,
                Box::new(SubFileDecodeFilter::new(0, b"MARKER_123456789".to_vec())),
                false,
                64,
            )
            .expect("open stateful filter");
        assert_eq!(table.cursor(f).drain_to_vec(64).expect("drain"), b"ab");
        assert!(!table.is_open(f));
        assert_eq!(table.live_bytes(), 2);
    }
    table.close(base).expect("close base");
    assert_eq!(table.live_bytes(), 0);
}

#[test]
fn defends_against_live_bytes_overflow_and_stalled_custom_filters() {
    let mut table = StreamTable::new();
    table.set_max_live_bytes(usize::MAX);
    let src = table.try_open_memory(b"a".to_vec(), true).expect("src");
    let _big = table
        .try_open_filter(src, Box::new(HugeRetainedFilter(usize::MAX - 1)), false, 64)
        .expect("fits exactly");
    assert_eq!(
        table.try_open_memory(b"bc".to_vec(), false),
        Err(StreamError::TableLimitExceeded)
    );

    // Custom filter reporting `Ok(1)` without appending bytes fails instead of looping forever.
    let mut t2 = StreamTable::new();
    let s2 = t2.try_open_memory(b"hi".to_vec(), false).expect("s2");
    let bogus = t2
        .try_open_filter(s2, Box::new(BogusProgressFilter), false, 64)
        .expect("open bogus");
    assert!(matches!(
        t2.cursor(bogus).next_byte(),
        Err(StreamError::SyntaxError(_))
    ));

    // `open_reusable_from` shrinks capacity and preserves exact content/accounting.
    let mut t3 = StreamTable::new();
    let s3 = t3.try_open_memory(vec![b'Q'; 1025], false).expect("1025");
    let r3 = t3
        .open_reusable_from(s3, true, 2048)
        .expect("reusable 1025");
    assert_eq!(t3.live_bytes(), 1025);
    assert_eq!(t3.cursor(r3).drain_to_vec(2048).expect("read").len(), 1025);
}
