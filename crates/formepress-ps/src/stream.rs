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

//! Arena-indexed PostScript stream table and unified stream/filter facade.
//!
//! Pairs generation-checked [`StreamId`] handles with [`StreamTable`] slot
//! recycling and live-byte budgets so `currentfile ... filter` chains and
//! `/ReusableStreamDecode` seekable buffers avoid `Rc<RefCell<...>>` cycles,
//! while re-exporting [`crate::stream_cursor`] and [`crate::filters_builtin`]
//! primitives.

pub use crate::filters_builtin::{
    Ascii85DecodeFilter, AsciiHexDecodeFilter, EexecDecodeFilter, RunLengthDecodeFilter,
    SubFileDecodeFilter,
};
pub use crate::stream_cursor::{
    ByteSource, DEFAULT_FILTER_OUTPUT_LIMIT, FilterStream, MAX_FILTER_CHAIN_DEPTH,
    MAX_STREAM_TABLE_ENTRIES, SliceStream, StreamError, StreamFilter, hex_nibble, is_ps_whitespace,
};

/// Handle identifying a stream entry inside [`StreamTable`].
///
/// Pairs an arena slot index with a monotonically increasing generation counter
/// so recycling closed slots never aliases older PostScript `file` handles still
/// retained on stacks or in dictionaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[must_use]
pub struct StreamId {
    index: u32,
    generation: u32,
}

/// Generation-tracked arena slot inside [`StreamTable`].
#[derive(Debug)]
struct StreamSlot {
    generation: u32,
    /// `Some` while open; `None` once closed (releasing heap buffers immediately
    /// and distinguishing closed handles from unallocated future generations).
    entry: Option<StreamEntry>,
}

/// Result of resolving a [`StreamId`] against [`StreamTable::entries`].
enum SlotLookup<'table> {
    /// Handle matches the slot's current generation and the stream is open.
    Current(&'table StreamEntry),
    /// Handle belonged to an open stream that has since been closed (and
    /// possibly recycled). Behaves as a closed PostScript file.
    StaleClosed,
    /// Handle index or generation never existed in this table.
    Invalid,
}

/// Internal storage backing an open [`StreamId`] slot inside [`StreamTable`].
#[derive(Debug)]
enum StreamEntry {
    /// Owned byte vector with optional seekability (`/ReusableStreamDecode`).
    Memory {
        data: Vec<u8>,
        pos: usize,
        pushback: Vec<u8>,
        pushback_overflow: bool,
        reusable: bool,
        accounted_bytes: usize,
    },
    /// Incremental decoding filter chained onto another [`StreamId`].
    Filtered {
        source: StreamId,
        /// `None` temporarily while a pull is executing on this slot, catching
        /// accidental re-entrant cycles without `RefCell` panics.
        filter: Option<Box<dyn StreamFilter>>,
        buf: Vec<u8>,
        buf_pos: usize,
        pushback: Vec<u8>,
        pushback_overflow: bool,
        produced: u64,
        delivered: u64,
        limit: u64,
        eof: bool,
        close_target: bool,
        accounted_bytes: usize,
    },
}

/// Arena storing open memory and filter streams referenced by PostScript
/// `file` objects (`currentfile`, `filter`, `ReusableStreamDecode`).
///
/// # Examples
///
/// ```
/// use formepress_ps::stream::{
///     AsciiHexDecodeFilter, ByteSource, DEFAULT_FILTER_OUTPUT_LIMIT, StreamTable,
/// };
///
/// let mut table = StreamTable::new();
/// let raw = table.try_open_memory(b"4869>rest".to_vec(), false).unwrap();
/// let hex = table
///     .try_open_filter(raw, Box::new(AsciiHexDecodeFilter::new()), false, DEFAULT_FILTER_OUTPUT_LIMIT)
///     .unwrap();
/// assert_eq!(table.cursor(hex).drain_to_vec(16).unwrap(), b"Hi");
/// assert_eq!(table.cursor(raw).drain_to_vec(16).unwrap(), b"rest");
/// ```
#[derive(Debug, Default)]
pub struct StreamTable {
    live_bytes: usize,
    open_count: usize,
    max_live_bytes_override: Option<usize>,
    entries: Vec<StreamSlot>,
    free_slots: Vec<u32>,
}

impl StreamTable {
    /// Creates an empty stream table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the maximum cumulative memory-stream bytes retained across open
    /// streams (defaults to [`DEFAULT_FILTER_OUTPUT_LIMIT`]).
    pub fn set_max_live_bytes(&mut self, max_bytes: usize) {
        self.max_live_bytes_override = Some(max_bytes);
    }

    /// Returns the active cumulative memory-stream byte cap.
    fn effective_max_live_bytes(&self) -> usize {
        self.max_live_bytes_override
            .unwrap_or_else(|| usize::try_from(DEFAULT_FILTER_OUTPUT_LIMIT).unwrap_or(usize::MAX))
    }

    /// Currently retained in-memory stream buffer bytes across open entries.
    #[must_use]
    pub fn live_bytes(&self) -> usize {
        self.live_bytes
    }

    /// Computes the updated `live_bytes` after adding `cost`, failing with
    /// [`StreamError::TableLimitExceeded`] on arithmetic overflow or cap excess.
    fn checked_live_bytes_add(&self, cost: usize) -> Result<usize, StreamError> {
        let next = self
            .live_bytes
            .checked_add(cost)
            .ok_or(StreamError::TableLimitExceeded)?;
        if next > self.effective_max_live_bytes() {
            return Err(StreamError::TableLimitExceeded);
        }
        Ok(next)
    }

    /// Resolves `id` against `self.entries`, distinguishing live/open slots,
    /// closed/recycled handles (`StaleClosed`), and bogus handles (`Invalid`).
    fn lookup(&self, id: StreamId) -> SlotLookup<'_> {
        let Some(slot) = self.entries.get(id.index as usize) else {
            return SlotLookup::Invalid;
        };
        if id.generation > slot.generation {
            return SlotLookup::Invalid;
        }
        if id.generation == slot.generation {
            match &slot.entry {
                Some(entry) => SlotLookup::Current(entry),
                None => SlotLookup::StaleClosed,
            }
        } else {
            SlotLookup::StaleClosed
        }
    }

    /// Allocates or recycles a slot for `entry` after caller has verified
    /// [`MAX_STREAM_TABLE_ENTRIES`] and byte-budget limits.
    fn insert_entry(&mut self, entry: StreamEntry) -> Result<StreamId, StreamError> {
        if let Some(index) = self.free_slots.pop() {
            let slot = &mut self.entries[index as usize];
            debug_assert!(slot.entry.is_none());
            debug_assert!(slot.generation < u32::MAX);
            slot.generation += 1;
            let generation = slot.generation;
            slot.entry = Some(entry);
            self.open_count += 1;
            return Ok(StreamId { index, generation });
        }
        let Ok(index) = u32::try_from(self.entries.len()) else {
            return Err(StreamError::TableLimitExceeded);
        };
        self.entries.push(StreamSlot {
            generation: 0,
            entry: Some(entry),
        });
        self.open_count += 1;
        Ok(StreamId {
            index,
            generation: 0,
        })
    }

    /// Registers an in-memory input stream, enforcing cumulative open-slot and
    /// live-byte safety caps. Set `reusable = true` to permit `fileposition`,
    /// `setfileposition`, and `resetfile`.
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::TableLimitExceeded`] if the concurrent open stream
    /// cap or live retained byte budget would be exceeded.
    pub fn try_open_memory(
        &mut self,
        data: Vec<u8>,
        reusable: bool,
    ) -> Result<StreamId, StreamError> {
        if self.open_count >= MAX_STREAM_TABLE_ENTRIES {
            return Err(StreamError::TableLimitExceeded);
        }
        let cost = data.len();
        let next_live = self.checked_live_bytes_add(cost)?;
        let id = self.insert_entry(StreamEntry::Memory {
            data,
            pos: 0,
            pushback: Vec::new(),
            pushback_overflow: false,
            reusable,
            accounted_bytes: cost,
        })?;
        self.live_bytes = next_live;
        Ok(id)
    }

    /// Verifies `source` is a valid table handle and that layering one
    /// additional filter over `source` will not exceed
    /// [`MAX_FILTER_CHAIN_DEPTH`].
    fn validate_filter_source(&self, mut id: StreamId) -> Result<(), StreamError> {
        let mut existing_filters = 0usize;
        loop {
            match self.lookup(id) {
                SlotLookup::Current(StreamEntry::Filtered { source, .. }) => {
                    existing_filters += 1;
                    if existing_filters >= MAX_FILTER_CHAIN_DEPTH {
                        return Err(StreamError::FilterChainTooDeep);
                    }
                    id = *source;
                }
                SlotLookup::Current(_) | SlotLookup::StaleClosed => return Ok(()),
                SlotLookup::Invalid => return Err(StreamError::InvalidHandle),
            }
        }
    }

    /// Layers `filter` over `source`, enforcing [`MAX_FILTER_CHAIN_DEPTH`],
    /// [`MAX_STREAM_TABLE_ENTRIES`], and charging any internal filter state
    /// against the cumulative live-byte cap. Reads from the returned [`StreamId`]
    /// advance `source` cleanly by the exact encoded bytes consumed.
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::InvalidHandle`] if `source` is not a valid table
    /// handle, [`StreamError::FilterChainTooDeep`] if layering `filter` over
    /// `source` would exceed [`MAX_FILTER_CHAIN_DEPTH`], or
    /// [`StreamError::TableLimitExceeded`] if [`MAX_STREAM_TABLE_ENTRIES`]
    /// streams are already open or if the filter's retained state exceeds the
    /// live-byte budget. Closed handles remain valid immediate-EOF sources per
    /// PLRM §3.8.1.
    pub fn try_open_filter(
        &mut self,
        source: StreamId,
        filter: Box<dyn StreamFilter>,
        close_target: bool,
        limit: u64,
    ) -> Result<StreamId, StreamError> {
        self.validate_filter_source(source)?;
        if self.open_count >= MAX_STREAM_TABLE_ENTRIES {
            return Err(StreamError::TableLimitExceeded);
        }
        let cost = filter.retained_bytes();
        let next_live = self.checked_live_bytes_add(cost)?;
        let close_target = close_target && self.is_open(source);
        let id = self.insert_entry(StreamEntry::Filtered {
            source,
            filter: Some(filter),
            buf: Vec::new(),
            buf_pos: 0,
            pushback: Vec::new(),
            pushback_overflow: false,
            produced: 0,
            delivered: 0,
            limit,
            eof: false,
            close_target,
            accounted_bytes: cost,
        })?;
        self.live_bytes = next_live;
        Ok(id)
    }

    /// Implements PostScript `/ReusableStreamDecode`: drains `source` up to
    /// `limit` bytes (and within remaining cumulative live-byte capacity) into a
    /// seekable memory stream, closing `source` when `close_target` is true.
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::InvalidHandle`] if `source` is not a valid table
    /// handle, propagates read/close errors from `source`, or returns
    /// [`StreamError::OutputLimitExceeded`] / [`StreamError::TableLimitExceeded`]
    /// if safety bounds are reached.
    pub fn open_reusable_from(
        &mut self,
        source: StreamId,
        close_target: bool,
        limit: u64,
    ) -> Result<StreamId, StreamError> {
        if matches!(self.lookup(source), SlotLookup::Invalid) {
            return Err(StreamError::InvalidHandle);
        }
        if self.open_count >= MAX_STREAM_TABLE_ENTRIES {
            return Err(StreamError::TableLimitExceeded);
        }
        let max_live = self.effective_max_live_bytes();
        let mut bytes = Vec::new();
        {
            let mut cur = self.cursor(source);
            while let Some(b) = cur.next_byte()? {
                if (bytes.len() as u64) >= limit {
                    return Err(StreamError::OutputLimitExceeded { limit });
                }
                let avail = max_live.saturating_sub(cur.table.live_bytes) as u64;
                if (bytes.len() as u64) >= avail {
                    return Err(StreamError::TableLimitExceeded);
                }
                bytes.push(b);
            }
        }
        if close_target {
            self.close(source)?;
        }
        bytes.shrink_to_fit();
        self.try_open_memory(bytes, true)
    }

    /// Returns a [`ByteSource`] view operating on `id`.
    #[must_use]
    pub fn cursor(&mut self, id: StreamId) -> TableCursor<'_> {
        TableCursor {
            table: self,
            id,
            depth: 0,
        }
    }

    /// Returns true if `id` refers to an open (non-closed) stream.
    #[must_use]
    pub fn is_open(&self, id: StreamId) -> bool {
        matches!(self.lookup(id), SlotLookup::Current(_))
    }

    /// Closes `id`, releasing all retained heap buffers and recycling its slot
    /// for subsequent streams. If `id` is an open filter configured with
    /// `/CloseTarget true`, cascades closure across its upstream target chain.
    /// Closing an already-closed handle is a no-op per PLRM §8.2 (`closefile`).
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::InvalidHandle`] for unknown handles.
    pub fn close(&mut self, mut id: StreamId) -> Result<(), StreamError> {
        for _ in 0..=self.entries.len() {
            let Some(slot) = self.entries.get_mut(id.index as usize) else {
                return Err(StreamError::InvalidHandle);
            };
            if id.generation > slot.generation {
                return Err(StreamError::InvalidHandle);
            }
            if id.generation < slot.generation {
                return Ok(());
            }
            let Some(entry) = slot.entry.take() else {
                return Ok(());
            };
            let next_target = match entry {
                StreamEntry::Memory {
                    accounted_bytes, ..
                } => {
                    self.live_bytes = self.live_bytes.saturating_sub(accounted_bytes);
                    None
                }
                StreamEntry::Filtered {
                    source,
                    close_target,
                    accounted_bytes,
                    ..
                } => {
                    self.live_bytes = self.live_bytes.saturating_sub(accounted_bytes);
                    if close_target { Some(source) } else { None }
                }
            };
            self.open_count = self.open_count.saturating_sub(1);
            if slot.generation < u32::MAX {
                self.free_slots.push(id.index);
            }
            if let Some(target) = next_target {
                id = target;
                continue;
            }
            return Ok(());
        }
        Err(StreamError::FilterChainTooDeep)
    }

    /// Returns the current byte position of `id` (`fileposition`).
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::NotSeekable`] for closed, non-reusable, or filtered
    /// streams, or [`StreamError::InvalidHandle`] if `id` is out of bounds.
    pub fn position(&self, id: StreamId) -> Result<u64, StreamError> {
        match self.lookup(id) {
            SlotLookup::Current(StreamEntry::Memory {
                pos,
                pushback,
                reusable,
                ..
            }) => {
                if !*reusable {
                    return Err(StreamError::NotSeekable);
                }
                Ok((*pos as u64).saturating_sub(pushback.len() as u64))
            }
            SlotLookup::Current(StreamEntry::Filtered { .. }) | SlotLookup::StaleClosed => {
                Err(StreamError::NotSeekable)
            }
            SlotLookup::Invalid => Err(StreamError::InvalidHandle),
        }
    }

    /// Repositions a reusable memory stream (`setfileposition`). Positions past
    /// EOF clamp to `data.len()` and clear EOF on earlier positions.
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::NotSeekable`] for closed, non-reusable, or filtered
    /// streams, or [`StreamError::InvalidHandle`] if `id` is out of bounds.
    pub fn seek(&mut self, id: StreamId, pos: u64) -> Result<(), StreamError> {
        let Some(slot) = self.entries.get_mut(id.index as usize) else {
            return Err(StreamError::InvalidHandle);
        };
        if id.generation > slot.generation {
            return Err(StreamError::InvalidHandle);
        }
        if id.generation < slot.generation {
            return Err(StreamError::NotSeekable);
        }
        let Some(entry) = &mut slot.entry else {
            return Err(StreamError::NotSeekable);
        };
        match entry {
            StreamEntry::Memory {
                data,
                pos: cur_pos,
                pushback,
                pushback_overflow,
                reusable,
                accounted_bytes,
            } => {
                if !*reusable {
                    return Err(StreamError::NotSeekable);
                }
                let pb_len = pushback.len();
                *pushback = Vec::new();
                *pushback_overflow = false;
                *accounted_bytes = accounted_bytes.saturating_sub(pb_len);
                self.live_bytes = self.live_bytes.saturating_sub(pb_len);
                *cur_pos = usize::try_from(pos).unwrap_or(usize::MAX).min(data.len());
                Ok(())
            }
            StreamEntry::Filtered { .. } => Err(StreamError::NotSeekable),
        }
    }

    /// Returns the number of unread bytes known to be immediately available, or
    /// `None` when indeterminate, closed, or past EOF (`-1` in PostScript
    /// `bytesavailable`, PLRM §8.2).
    ///
    /// # Errors
    ///
    /// Returns [`StreamError::InvalidHandle`] if `id` does not exist.
    pub fn bytes_available(&self, id: StreamId) -> Result<Option<usize>, StreamError> {
        match self.lookup(id) {
            SlotLookup::Current(StreamEntry::Memory {
                data,
                pos,
                pushback,
                ..
            }) => Ok(Some(
                data.len()
                    .saturating_sub(*pos)
                    .saturating_add(pushback.len()),
            )),
            SlotLookup::Current(StreamEntry::Filtered { .. }) | SlotLookup::StaleClosed => Ok(None),
            SlotLookup::Invalid => Err(StreamError::InvalidHandle),
        }
    }

    /// Consumes the next byte from `id` at recursive filter-chain `depth`.
    fn next_byte_depth(&mut self, id: StreamId, depth: usize) -> Result<Option<u8>, StreamError> {
        if depth > MAX_FILTER_CHAIN_DEPTH {
            return Err(StreamError::FilterChainTooDeep);
        }
        self.ensure_buffered(id, depth)?;
        let Some(slot) = self.entries.get_mut(id.index as usize) else {
            return Err(StreamError::InvalidHandle);
        };
        if id.generation > slot.generation {
            return Err(StreamError::InvalidHandle);
        }
        if id.generation < slot.generation {
            return Ok(None);
        }
        let Some(entry) = &mut slot.entry else {
            return Ok(None);
        };
        let mut auto_close_self = false;
        let mut live_refund = 0usize;
        let result = match entry {
            StreamEntry::Memory {
                data,
                pos,
                pushback,
                pushback_overflow,
                reusable,
                accounted_bytes,
            } => {
                if *pushback_overflow {
                    return Err(StreamError::TableLimitExceeded);
                }
                if let Some(b) = pushback.pop() {
                    if pushback.is_empty() && pushback.capacity() > 64 {
                        *pushback = Vec::new();
                    }
                    *accounted_bytes = accounted_bytes.saturating_sub(1);
                    live_refund = 1;
                    Ok(Some(b))
                } else if let Some(&b) = data.get(*pos) {
                    *pos += 1;
                    Ok(Some(b))
                } else {
                    if !*reusable {
                        auto_close_self = true;
                    }
                    Ok(None)
                }
            }
            StreamEntry::Filtered {
                buf,
                buf_pos,
                pushback,
                pushback_overflow,
                delivered,
                accounted_bytes,
                ..
            } => {
                if *pushback_overflow {
                    return Err(StreamError::TableLimitExceeded);
                }
                if let Some(b) = pushback.pop() {
                    if pushback.is_empty() && pushback.capacity() > 64 {
                        *pushback = Vec::new();
                    }
                    *accounted_bytes = accounted_bytes.saturating_sub(1);
                    live_refund = 1;
                    *delivered = delivered.saturating_add(1);
                    Ok(Some(b))
                } else if let Some(&b) = buf.get(*buf_pos) {
                    *buf_pos += 1;
                    *delivered = delivered.saturating_add(1);
                    if *buf_pos == buf.len() {
                        let released = buf.len();
                        *buf = Vec::new();
                        *buf_pos = 0;
                        *accounted_bytes = accounted_bytes.saturating_sub(released);
                        live_refund = released;
                    }
                    Ok(Some(b))
                } else {
                    // Per PLRM §3.8.2 / §3.13.1, hitting EOF on a reading
                    // filter automatically closes it (cascading `/CloseTarget`).
                    auto_close_self = true;
                    Ok(None)
                }
            }
        };
        if live_refund > 0 {
            self.live_bytes = self.live_bytes.saturating_sub(live_refund);
        }
        if auto_close_self {
            self.close(id)?;
        }
        result
    }

    /// Peeks the next byte from `id` at recursive filter-chain `depth`.
    fn peek_byte_depth(&mut self, id: StreamId, depth: usize) -> Result<Option<u8>, StreamError> {
        if depth > MAX_FILTER_CHAIN_DEPTH {
            return Err(StreamError::FilterChainTooDeep);
        }
        self.ensure_buffered(id, depth)?;
        match self.lookup(id) {
            SlotLookup::Current(StreamEntry::Memory {
                data,
                pos,
                pushback,
                pushback_overflow,
                ..
            }) => {
                if *pushback_overflow {
                    return Err(StreamError::TableLimitExceeded);
                }
                if let Some(&b) = pushback.last() {
                    return Ok(Some(b));
                }
                Ok(data.get(*pos).copied())
            }
            SlotLookup::Current(StreamEntry::Filtered {
                buf,
                buf_pos,
                pushback,
                pushback_overflow,
                ..
            }) => {
                if *pushback_overflow {
                    return Err(StreamError::TableLimitExceeded);
                }
                if let Some(&b) = pushback.last() {
                    return Ok(Some(b));
                }
                Ok(buf.get(*buf_pos).copied())
            }
            SlotLookup::StaleClosed => Ok(None),
            SlotLookup::Invalid => Err(StreamError::InvalidHandle),
        }
    }

    /// Ensures a `StreamEntry::Filtered` slot has at least one decoded byte ready
    /// (or has reached EOF) by temporarily taking its `filter` out of the slot to
    /// pull from its upstream source without interior mutability (`RefCell`).
    fn ensure_buffered(&mut self, id: StreamId, depth: usize) -> Result<(), StreamError> {
        let max_live = self.effective_max_live_bytes();
        let (source, mut filter, limit) = {
            let Some(slot) = self.entries.get_mut(id.index as usize) else {
                return Err(StreamError::InvalidHandle);
            };
            if id.generation > slot.generation {
                return Err(StreamError::InvalidHandle);
            }
            if id.generation < slot.generation {
                return Ok(());
            }
            let Some(entry) = &mut slot.entry else {
                return Ok(());
            };
            match entry {
                StreamEntry::Memory {
                    pushback_overflow, ..
                } => {
                    if *pushback_overflow {
                        return Err(StreamError::TableLimitExceeded);
                    }
                    return Ok(());
                }
                StreamEntry::Filtered {
                    source,
                    filter,
                    buf,
                    buf_pos,
                    pushback,
                    pushback_overflow,
                    limit,
                    eof,
                    ..
                } => {
                    if *pushback_overflow {
                        return Err(StreamError::TableLimitExceeded);
                    }
                    if *eof || !pushback.is_empty() || *buf_pos < buf.len() {
                        return Ok(());
                    }
                    let taken = filter.take().ok_or(StreamError::FilterChainTooDeep)?;
                    (*source, taken, *limit)
                }
            }
        };

        let mut chunk = Vec::new();
        let pull_res = {
            let mut src_cursor = TableCursor {
                table: self,
                id: source,
                depth: depth + 1,
            };
            filter.pull(&mut src_cursor, &mut chunk)
        };

        let Some(slot) = self.entries.get_mut(id.index as usize) else {
            return Err(StreamError::InvalidHandle);
        };
        if id.generation != slot.generation {
            // Slot was closed and recycled re-entrantly during pull; discard filter cleanly.
            return Ok(());
        }
        let Some(StreamEntry::Filtered {
            filter: slot_filter,
            buf,
            buf_pos,
            pushback,
            produced,
            eof,
            accounted_bytes,
            ..
        }) = &mut slot.entry
        else {
            // Slot was closed re-entrantly during pull; discard filter cleanly.
            return Ok(());
        };

        let prev_accounted = *accounted_bytes;
        let filter_retained = filter.retained_bytes();
        let pb_len = pushback.len();
        *slot_filter = Some(filter);

        // Helper to reconcile `self.live_bytes` and `*accounted_bytes` deterministically.
        let reconcile = |live_bytes: &mut usize,
                         slot_acc: &mut usize,
                         new_acc: usize|
         -> Result<(), StreamError> {
            let base_live = live_bytes.saturating_sub(*slot_acc);
            let next_live = base_live
                .checked_add(new_acc)
                .ok_or(StreamError::TableLimitExceeded)?;
            if next_live > max_live {
                return Err(StreamError::TableLimitExceeded);
            }
            *live_bytes = next_live;
            *slot_acc = new_acc;
            Ok(())
        };

        let reported = match pull_res {
            Ok(n) => n,
            Err(e) => {
                *buf = Vec::new();
                *buf_pos = 0;
                let base_acc = filter_retained.saturating_add(pb_len);
                let base_live = self.live_bytes.saturating_sub(prev_accounted);
                self.live_bytes = base_live.saturating_add(base_acc);
                *accounted_bytes = base_acc;
                return Err(e);
            }
        };
        let produced_now = chunk.len();
        if reported == 0 && produced_now == 0 {
            *buf = Vec::new();
            *buf_pos = 0;
            *eof = true;
            let base_acc = filter_retained.saturating_add(pb_len);
            let base_live = self.live_bytes.saturating_sub(prev_accounted);
            self.live_bytes = base_live.saturating_add(base_acc);
            *accounted_bytes = base_acc;
            return Ok(());
        }
        if produced_now == 0 {
            *buf = Vec::new();
            *buf_pos = 0;
            *eof = true;
            return Err(StreamError::SyntaxError(
                "filter reported bytes without producing output",
            ));
        }
        let new_produced = produced.saturating_add(produced_now as u64);
        *produced = new_produced;
        if new_produced > limit {
            *buf = Vec::new();
            *buf_pos = 0;
            *eof = true;
            let base_acc = filter_retained.saturating_add(pb_len);
            let base_live = self.live_bytes.saturating_sub(prev_accounted);
            self.live_bytes = base_live.saturating_add(base_acc);
            *accounted_bytes = base_acc;
            return Err(StreamError::OutputLimitExceeded { limit });
        }

        let new_acc = filter_retained
            .checked_add(pb_len)
            .and_then(|v| v.checked_add(produced_now))
            .ok_or(StreamError::TableLimitExceeded)?;
        if let Err(err) = reconcile(&mut self.live_bytes, accounted_bytes, new_acc) {
            *buf = Vec::new();
            *buf_pos = 0;
            *eof = true;
            return Err(err);
        }
        *buf = chunk;
        *buf_pos = 0;
        Ok(())
    }

    /// Pushes `byte` back onto an open stream's pushback stack, charging the
    /// byte against the table's live-byte cap.
    fn unread_into(&mut self, id: StreamId, byte: u8) {
        let max_live = self.effective_max_live_bytes();
        let can_charge = self
            .live_bytes
            .checked_add(1)
            .is_some_and(|next| next <= max_live);
        let Some(slot) = self.entries.get_mut(id.index as usize) else {
            return;
        };
        if slot.generation != id.generation {
            return;
        }
        let Some(entry) = &mut slot.entry else {
            return;
        };
        match entry {
            StreamEntry::Memory {
                pushback,
                pushback_overflow,
                accounted_bytes,
                ..
            } => {
                if !can_charge {
                    *pushback_overflow = true;
                    return;
                }
                pushback.push(byte);
                *accounted_bytes = accounted_bytes.saturating_add(1);
                self.live_bytes += 1;
            }
            StreamEntry::Filtered {
                pushback,
                pushback_overflow,
                delivered,
                accounted_bytes,
                ..
            } => {
                if !can_charge {
                    *pushback_overflow = true;
                    return;
                }
                *delivered = delivered.saturating_sub(1);
                pushback.push(byte);
                *accounted_bytes = accounted_bytes.saturating_add(1);
                self.live_bytes += 1;
            }
        }
    }

    /// Returns the logical consumed byte offset of `id`.
    fn offset_of(&self, id: StreamId) -> u64 {
        match self.lookup(id) {
            SlotLookup::Current(StreamEntry::Memory { pos, pushback, .. }) => {
                (*pos as u64).saturating_sub(pushback.len() as u64)
            }
            SlotLookup::Current(StreamEntry::Filtered { delivered, .. }) => *delivered,
            SlotLookup::StaleClosed | SlotLookup::Invalid => 0,
        }
    }
}

/// Borrowed [`ByteSource`] targeting a single [`StreamId`] inside a
/// [`StreamTable`].
#[derive(Debug)]
pub struct TableCursor<'table> {
    table: &'table mut StreamTable,
    id: StreamId,
    depth: usize,
}

impl TableCursor<'_> {
    /// Returns the [`StreamId`] being read.
    pub fn id(&self) -> StreamId {
        self.id
    }
}

impl ByteSource for TableCursor<'_> {
    fn next_byte(&mut self) -> Result<Option<u8>, StreamError> {
        self.table.next_byte_depth(self.id, self.depth)
    }

    fn peek_byte(&mut self) -> Result<Option<u8>, StreamError> {
        self.table.peek_byte_depth(self.id, self.depth)
    }

    fn unread_byte(&mut self, byte: u8) {
        self.table.unread_into(self.id, byte);
    }

    fn offset(&self) -> u64 {
        self.table.offset_of(self.id)
    }
}
