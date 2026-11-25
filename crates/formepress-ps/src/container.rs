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

//! Pre-processing for raw PostScript, EPS, DOS Binary EPSF, and print-stream
//! containers prior to tokenization.
//!
//! Handles:
//! - Leading/trailing `Ctrl-D` (`0x04`) end-of-transmission markers.
//! - HP Printer Job Language (`@PJL`) and Universal Exit Language (`ESC %-12345X`) wrappers around
//!   PostScript or PDF jobs.
//! - DOS Binary EPSF headers (Adobe Tech Note #5002, section 5, magic `0xC5 0xD0 0xD3 0xC6`),
//!   slicing out the embedded PostScript byte range.
//! - Mislabelled raw `%PDF-` document detection for direct pass-through.
//! - Trailing garbage truncation after a top-level `%%EOF` DSC comment while preserving `%%EOF`
//!   lines inside nested `%%BeginDocument:`, `%%BeginResource:`, `%%BeginFile:`, `%%BeginData:`,
//!   and `%%BeginBinary:` blocks.

use std::fmt;

/// Magic signature of a DOS Binary EPSF header (Adobe Tech Note #5002 §5).
const DOS_EPS_MAGIC: [u8; 4] = [0xC5, 0xD0, 0xD3, 0xC6];

/// Minimum header size specified by Adobe Tech Note #5002 §5 (30 bytes).
const DOS_EPS_HEADER_LEN: usize = 30;

/// Universal Exit Language (UEL) escape prefix used by HP PJL spools.
const PJL_UEL: &[u8] = b"\x1b%-12345X";

/// ASCII EOT (`Ctrl-D`), frequently framing spooled PostScript jobs.
const CTRL_D: u8 = 0x04;

/// Format classification of an unwrapped input payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    /// PostScript or EPS source ready for DSC inspection and VM execution.
    PostScript,
    /// Raw PDF payload (`%PDF-...`) that should bypass PostScript conversion.
    Pdf,
}

/// Unwrapped byte slice extracted from an input container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedPayload<'a> {
    /// Detected payload format.
    pub kind: PayloadKind,
    /// Borrowed payload bytes with outer container framing removed.
    pub data: &'a [u8],
    /// Whether a DOS Binary EPSF header was unwrapped.
    pub stripped_dos_eps: bool,
    /// Number of leading `Ctrl-D` / PJL preamble bytes skipped.
    pub stripped_pjl_bytes: usize,
    /// Whether trailing non-empty bytes after a top-level `%%EOF` were removed.
    pub truncated_after_eof: bool,
}

/// Error returned when a binary container header is structurally invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerError {
    /// Input begins with the DOS Binary EPSF magic bytes but is shorter than
    /// the mandatory 30-byte header.
    TruncatedDosEpsHeader {
        /// Total byte length of the candidate DOS Binary EPSF buffer.
        input_len: usize,
    },
    /// The PostScript `(offset, len)` fields inside a DOS Binary EPSF header
    /// overlap the 30-byte header itself or point outside the input buffer.
    OutOfBoundsDosEpsRange {
        /// Byte offset of the PostScript section declared by the header.
        offset: u32,
        /// Byte length of the PostScript section declared by the header.
        len: u32,
        /// Total byte length available in the enclosing container slice.
        input_len: usize,
    },
}

impl fmt::Display for ContainerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedDosEpsHeader { input_len } => write!(
                f,
                "truncated DOS Binary EPSF header: got {input_len} bytes, need at least {DOS_EPS_HEADER_LEN}"
            ),
            Self::OutOfBoundsDosEpsRange {
                offset,
                len,
                input_len,
            } => write!(
                f,
                "DOS Binary EPSF PostScript slice (offset={offset}, len={len}) exceeds input length {input_len}"
            ),
        }
    }
}

impl std::error::Error for ContainerError {}

/// Unwraps container headers/trailers and classifies the inner document.
///
/// Strips framing markers (`Ctrl-D`, HP `@PJL` / UEL blocks, DOS Binary EPSF
/// headers, and trailing non-DSC garbage after top-level `%%EOF`) and detects
/// whether the inner payload is PostScript/EPS or a raw `%PDF-` file. The
/// returned slice always borrows directly from `input` without allocating.
///
/// # Errors
///
/// Returns [`ContainerError::TruncatedDosEpsHeader`] if a DOS Binary EPSF magic
/// signature is present without a complete 30-byte header, or
/// [`ContainerError::OutOfBoundsDosEpsRange`] if the header's PostScript slice
/// overlaps the 30-byte header or exceeds `input`.
///
/// # Examples
///
/// ```
/// use formepress_ps::container::{PayloadKind, extract_payload};
///
/// let job = b"\x04\x1b%-12345X@PJL ENTER LANGUAGE=POSTSCRIPT\r\n%!PS-Adobe-3.0\nshowpage\n%%EOF\n\x04";
/// let extracted = extract_payload(job).unwrap();
/// assert_eq!(extracted.kind, PayloadKind::PostScript);
/// assert!(extracted.data.starts_with(b"%!PS-Adobe-3.0"));
/// ```
pub fn extract_payload(input: &[u8]) -> Result<ExtractedPayload<'_>, ContainerError> {
    let mut stripped_pjl_bytes = 0usize;
    let mut stripped_dos_eps = false;

    let (after_ctrl_d, skipped) = strip_leading_ctrl_d(input);
    stripped_pjl_bytes += skipped;
    let mut slice = after_ctrl_d;

    if slice.starts_with(&DOS_EPS_MAGIC) {
        slice = unwrap_dos_eps(slice)?;
        stripped_dos_eps = true;
    }

    let (after_preamble, preamble_skipped) = strip_leading_pjl_and_ctrl_d(slice);
    stripped_pjl_bytes += preamble_skipped;
    slice = after_preamble;

    if !stripped_dos_eps && slice.starts_with(&DOS_EPS_MAGIC) {
        slice = unwrap_dos_eps(slice)?;
        stripped_dos_eps = true;
        let (after_inner, inner_skipped) = strip_leading_pjl_and_ctrl_d(slice);
        stripped_pjl_bytes += inner_skipped;
        slice = after_inner;
    }

    if let Some(pdf_slice) = detect_pdf_payload(slice) {
        let trimmed = strip_trailing_pjl_and_ctrl_d(pdf_slice);
        return Ok(ExtractedPayload {
            kind: PayloadKind::Pdf,
            data: trimmed,
            stripped_dos_eps,
            stripped_pjl_bytes,
            truncated_after_eof: false,
        });
    }

    // Peel legitimate trailing print-job framing (`@PJL EOJ` / UEL / `Ctrl-D`)
    // before checking for post-`%%EOF` garbage so normal PJL-wrapped jobs do
    // not report `truncated_after_eof = true`, then peel again in case `Ctrl-D`
    // immediately preceded truncated trailing garbage on or after `%%EOF`.
    let without_trailer = strip_trailing_pjl_and_ctrl_d(slice);
    let (ps_slice, truncated_after_eof) = truncate_after_toplevel_eof(without_trailer);
    let ps_slice = strip_trailing_pjl_and_ctrl_d(ps_slice);

    Ok(ExtractedPayload {
        kind: PayloadKind::PostScript,
        data: ps_slice,
        stripped_dos_eps,
        stripped_pjl_bytes,
        truncated_after_eof,
    })
}

/// Extracts the embedded PostScript byte slice declared by a 30-byte DOS Binary
/// EPSF header (Adobe Tech Note #5002 §5, little-endian offset at `4..8` and
/// length at `8..12`).
fn unwrap_dos_eps(slice: &[u8]) -> Result<&[u8], ContainerError> {
    if slice.len() < DOS_EPS_HEADER_LEN {
        return Err(ContainerError::TruncatedDosEpsHeader {
            input_len: slice.len(),
        });
    }
    let offset = u32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]);
    let len = u32::from_le_bytes([slice[8], slice[9], slice[10], slice[11]]);
    let start = offset as usize;
    if start < DOS_EPS_HEADER_LEN {
        return Err(ContainerError::OutOfBoundsDosEpsRange {
            offset,
            len,
            input_len: slice.len(),
        });
    }
    let end = start
        .checked_add(len as usize)
        .filter(|&end| end <= slice.len())
        .ok_or(ContainerError::OutOfBoundsDosEpsRange {
            offset,
            len,
            input_len: slice.len(),
        })?;
    Ok(&slice[start..end])
}

/// Strips leading `Ctrl-D` (`0x04`) job-framing bytes (along with any ASCII
/// whitespace immediately surrounding those `Ctrl-D` bytes) while leaving an
/// unframed file's leading whitespace intact when no `Ctrl-D` is present.
fn strip_leading_ctrl_d(mut slice: &[u8]) -> (&[u8], usize) {
    let orig_len = slice.len();
    let mut stripped_any = false;
    loop {
        let candidate = slice.trim_ascii_start();
        if let Some(rest) = candidate.strip_prefix(&[CTRL_D]) {
            slice = rest;
            stripped_any = true;
        } else {
            if stripped_any {
                slice = candidate;
            }
            break;
        }
    }
    (slice, orig_len - slice.len())
}

/// Repeatedly strips leading `Ctrl-D` bytes, UEL escapes (`ESC %-12345X`), and
/// `@PJL` command preambles (along with any ASCII whitespace adjacent to those
/// framing markers), returning the remaining payload and skipped count.
fn strip_leading_pjl_and_ctrl_d(mut slice: &[u8]) -> (&[u8], usize) {
    let orig_len = slice.len();
    let mut stripped_any = false;
    loop {
        let candidate = slice.trim_ascii_start();
        if let Some(rest) = candidate.strip_prefix(&[CTRL_D]) {
            slice = rest;
            stripped_any = true;
            continue;
        }
        if let Some(rest) = strip_prefix_ascii_case_insensitive(candidate, PJL_UEL) {
            slice = skip_pjl_block(rest);
            stripped_any = true;
            continue;
        }
        if is_pjl_command(candidate) {
            slice = skip_pjl_block(candidate);
            stripped_any = true;
            continue;
        }
        if stripped_any {
            slice = candidate;
        }
        break;
    }
    (slice, orig_len - slice.len())
}

/// Skips `@PJL` command lines following a UEL or initial `@PJL` header until
/// reaching the embedded language payload (`%!`, `%PDF-`, DOS EPS, or first
/// non-PJL line).
fn skip_pjl_block(mut slice: &[u8]) -> &[u8] {
    loop {
        while let Some((&b, rest)) = slice.split_first() {
            if b.is_ascii_whitespace() || b == CTRL_D {
                slice = rest;
            } else {
                break;
            }
        }
        if slice.is_empty() {
            return slice;
        }
        if let Some(rest) = strip_prefix_ascii_case_insensitive(slice, PJL_UEL) {
            slice = rest;
            continue;
        }
        if slice.starts_with(b"%!")
            || slice.starts_with(b"%PDF-")
            || slice.starts_with(&DOS_EPS_MAGIC)
        {
            return slice;
        }
        if is_pjl_command(slice) {
            let (_, next_idx) = next_line(slice, 0);
            slice = &slice[next_idx..];
            continue;
        }
        return slice;
    }
}

/// Strips trailing `Ctrl-D` (`0x04`) job-end markers (along with any ASCII
/// whitespace immediately following those `Ctrl-D` bytes) while leaving a
/// normal file's own trailing newline intact when no `Ctrl-D` is present.
fn strip_trailing_ctrl_d(mut slice: &[u8]) -> &[u8] {
    loop {
        let trimmed_ws = slice.trim_ascii_end();
        if let Some(rest) = trimmed_ws.strip_suffix(&[CTRL_D]) {
            slice = rest;
        } else {
            return slice;
        }
    }
}

/// Strips trailing `Ctrl-D` markers and HP PJL end-of-job (`@PJL EOJ` / UEL)
/// reset trailers from the end of `slice` in a single backward scan over the
/// trailer lines.
fn strip_trailing_pjl_and_ctrl_d(slice: &[u8]) -> &[u8] {
    let slice = strip_trailing_ctrl_d(slice);
    let mut cursor = slice.len();
    let mut earliest_cut = None;

    while cursor > 0 {
        while cursor > 0 && (slice[cursor - 1].is_ascii_whitespace() || slice[cursor - 1] == CTRL_D)
        {
            cursor -= 1;
        }
        if cursor == 0 {
            break;
        }
        if let Some(before_uel) = strip_suffix_ascii_case_insensitive(&slice[..cursor], PJL_UEL) {
            cursor = before_uel.len();
            earliest_cut = Some(cursor);
            continue;
        }
        let line_start = slice[..cursor]
            .iter()
            .rposition(|&b| b == b'\n' || b == b'\r')
            .map_or(0, |idx| idx + 1);
        let line = &slice[line_start..cursor];
        if let Some(rel) = rfind_subslice_ascii_case_insensitive(line, PJL_UEL) {
            let after = trim_ascii_whitespace(&line[rel + PJL_UEL.len()..]);
            if after.is_empty() || is_pjl_command(after) {
                cursor = line_start + rel;
                earliest_cut = Some(cursor);
                continue;
            }
            break;
        }
        let trimmed = trim_ascii_whitespace(line);
        if is_pjl_command(trimmed) {
            cursor = line_start;
            earliest_cut = Some(cursor);
            continue;
        }
        if let Some(ctrl_d_rel) = line.iter().rposition(|&b| b == CTRL_D) {
            let after_ctrl_d = trim_ascii_whitespace(&line[ctrl_d_rel + 1..]);
            if is_pjl_command(after_ctrl_d) {
                cursor = line_start + ctrl_d_rel;
                earliest_cut = Some(cursor);
                continue;
            }
        }
        break;
    }

    if let Some(cut) = earliest_cut {
        strip_trailing_ctrl_d(&slice[..cut])
    } else {
        slice
    }
}

/// Skips leading ASCII whitespace/`Ctrl-D` and returns `Some(pdf_slice)` when
/// the payload starts with a `%PDF-` header magic.
fn detect_pdf_payload(slice: &[u8]) -> Option<&[u8]> {
    let mut trimmed = slice;
    while let Some((&b, rest)) = trimmed.split_first() {
        if b.is_ascii_whitespace() || b == CTRL_D {
            trimmed = rest;
        } else {
            break;
        }
    }
    if trimmed.starts_with(b"%PDF-") {
        Some(trimmed)
    } else {
        None
    }
}

/// Truncates `data` immediately after the line terminator of the first
/// top-level `%%EOF` comment line, preserving `%%EOF` lines that appear inside
/// nested `%%BeginDocument:` / `%%EndDocument`, `%%BeginResource:` /
/// `%%EndResource` (e.g. Tech Note #5014 CMaps), `%%BeginFile:` / `%%EndFile`,
/// and `%%BeginData:` / `%%BeginBinary:` sections.
///
/// Returns `(result_slice, was_truncated)`, where `was_truncated` is `true`
/// only when non-whitespace, non-`Ctrl-D` bytes followed the top-level `%%EOF`.
pub fn truncate_after_toplevel_eof(data: &[u8]) -> (&[u8], bool) {
    let mut doc_depth = 0usize;
    let mut resource_depth = 0usize;
    let mut file_depth = 0usize;
    let mut pos = 0usize;

    while pos < data.len() {
        let (line, next_pos) = next_line(data, pos);
        let at_top_level = doc_depth == 0 && resource_depth == 0 && file_depth == 0;
        let lead_trimmed = trim_leading_hspace(line);
        let trimmed = trim_trailing_hspace_and_ctrl_d(lead_trimmed);

        if lead_trimmed.starts_with(b"%%") {
            if let Some(after) = trimmed.strip_prefix(b"%%BeginData:") {
                pos = skip_data_block(data, after, b"%%EndData", true, next_pos);
                continue;
            } else if let Some(after) = trimmed.strip_prefix(b"%%BeginBinary:") {
                pos = skip_data_block(data, after, b"%%EndBinary", false, next_pos);
                continue;
            } else if starts_with_dsc_keyword(trimmed, b"%%BeginDocument") {
                doc_depth = doc_depth.saturating_add(1);
            } else if starts_with_dsc_keyword(trimmed, b"%%EndDocument") {
                doc_depth = doc_depth.saturating_sub(1);
            } else if starts_with_dsc_keyword(trimmed, b"%%BeginResource") {
                resource_depth = resource_depth.saturating_add(1);
            } else if starts_with_dsc_keyword(trimmed, b"%%EndResource") {
                resource_depth = resource_depth.saturating_sub(1);
            } else if starts_with_dsc_keyword(trimmed, b"%%BeginFile") {
                file_depth = file_depth.saturating_add(1);
            } else if starts_with_dsc_keyword(trimmed, b"%%EndFile") {
                file_depth = file_depth.saturating_sub(1);
            } else if !at_top_level {
                decrement_glued_nesting(
                    trimmed,
                    &mut doc_depth,
                    &mut resource_depth,
                    &mut file_depth,
                );
            } else if let Some(after_eof) = lead_trimmed.strip_prefix(b"%%EOF") {
                let after_hspace = trim_leading_hspace(after_eof);
                if trim_trailing_hspace_and_ctrl_d(after_hspace).is_empty() {
                    let remainder = &data[next_pos..];
                    let has_trailing_junk = remainder
                        .iter()
                        .any(|&b| !b.is_ascii_whitespace() && b != CTRL_D);
                    if has_trailing_junk {
                        return (&data[..next_pos], true);
                    }
                    return (data, false);
                }
                if after_hspace.starts_with(&[CTRL_D]) {
                    let eof_end = pos + (line.len() - lead_trimmed.len()) + b"%%EOF".len();
                    return (&data[..eof_end], true);
                }
            }
        } else if !at_top_level {
            decrement_glued_nesting(
                trimmed,
                &mut doc_depth,
                &mut resource_depth,
                &mut file_depth,
            );
        }
        pos = next_pos;
    }

    (data, false)
}

/// Advances past a DSC 3.0 `%%BeginData: <count> [<type> [Bytes|Lines]]` or
/// `%%BeginBinary: <bytecount>` payload and its closing `end_marker` line
/// (`%%EndData` / `%%EndBinary`).
///
/// Honors exact byte/line counts when the closing marker immediately follows
/// the counted span (so embedded binary or EPS payloads containing `\n%%EOF\n`
/// or `\n%%EndData\n` never terminate early), and falls back to scanning for
/// `end_marker` (including markers glued onto the final payload line without a
/// preceding newline) when a producer emits a missing or miscounted length.
fn skip_data_block(
    data: &[u8],
    args: &[u8],
    end_marker: &[u8],
    allow_lines_unit: bool,
    start_pos: usize,
) -> usize {
    let mut toks = args
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|t| !t.is_empty());
    let count = toks
        .next()
        .and_then(|t| std::str::from_utf8(t).ok()?.parse::<usize>().ok());
    let tok2 = toks.next();
    let tok3 = toks.next();
    let is_lines = allow_lines_unit
        && tok3
            .or(tok2)
            .is_some_and(|u| u.eq_ignore_ascii_case(b"Lines"));

    if let Some(n) = count {
        if is_lines {
            let mut pos = start_pos;
            for _ in 0..n {
                if pos >= data.len() {
                    return data.len();
                }
                let (_, next_pos) = next_line(data, pos);
                pos = next_pos;
            }
            if pos < data.len() {
                let (line, next_pos) = next_line(data, pos);
                if trim_leading_hspace(trim_trailing_hspace_and_ctrl_d(line))
                    .starts_with(end_marker)
                {
                    return next_pos;
                }
            }
        } else if let Some(after_bytes) = start_pos.checked_add(n)
            && after_bytes <= data.len()
        {
            let mut probe = after_bytes;
            if data.get(probe) == Some(&b'\r') {
                probe += 1;
            }
            if data.get(probe) == Some(&b'\n') {
                probe += 1;
            }
            if probe < data.len() {
                let (line, next_pos) = next_line(data, probe);
                if trim_leading_hspace(trim_trailing_hspace_and_ctrl_d(line))
                    .starts_with(end_marker)
                {
                    return next_pos;
                }
            }
        }
    }

    let mut pos = start_pos;
    while pos < data.len() {
        let (line, next_pos) = next_line(data, pos);
        let trimmed = trim_leading_hspace(trim_trailing_hspace_and_ctrl_d(line));
        if trimmed.starts_with(end_marker) || trimmed.ends_with(end_marker) {
            return next_pos;
        }
        pos = next_pos;
    }
    data.len()
}

/// Returns `(line_without_terminator, index_after_terminator)` treating `\r\n`,
/// `\n`, and `\r` as line terminators per PLRM §3.2.
fn next_line(data: &[u8], start: usize) -> (&[u8], usize) {
    let bytes = &data[start..];
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            return (&bytes[..i], start + i + 1);
        }
        if b == b'\r' {
            let after = if bytes.get(i + 1) == Some(&b'\n') {
                start + i + 2
            } else {
                start + i + 1
            };
            return (&bytes[..i], after);
        }
    }
    (bytes, data.len())
}

/// Strips leading spaces (`0x20`) and horizontal tabs (`0x09`) from `line`.
fn trim_leading_hspace(mut line: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = line.split_first() {
        if first == b' ' || first == b'\t' {
            line = rest;
        } else {
            break;
        }
    }
    line
}

/// Strips trailing spaces (`0x20`), horizontal tabs (`0x09`), and `Ctrl-D`
/// (`0x04`) markers from `line`.
fn trim_trailing_hspace_and_ctrl_d(mut line: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = line.split_last() {
        if last == b' ' || last == b'\t' || last == CTRL_D {
            line = rest;
        } else {
            break;
        }
    }
    line
}

/// Strips leading and trailing ASCII whitespace and `Ctrl-D` bytes from `s`.
fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() || first == CTRL_D {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() || last == CTRL_D {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// Returns `true` if `line` starts with `keyword` followed by end-of-slice,
/// `:`, space, or horizontal tab (preventing prefix collisions such as
/// `%%BeginDocumentSetup` matching `%%BeginDocument`).
fn starts_with_dsc_keyword(line: &[u8], keyword: &[u8]) -> bool {
    line.strip_prefix(keyword).is_some_and(|rest| {
        rest.first()
            .is_none_or(|&b| b == b':' || b == b' ' || b == b'\t')
    })
}

/// Returns `true` if `keyword` appears glued after non-empty payload bytes on
/// `line` (e.g. `%%EOF%%EndDocument` when an embedded EPS lacks a final newline).
fn has_glued_dsc_end(line: &[u8], keyword: &[u8]) -> bool {
    line.windows(keyword.len())
        .rposition(|w| w == keyword)
        .is_some_and(|idx| idx > 0 && starts_with_dsc_keyword(&line[idx..], keyword))
}

/// Decrements active nesting counters when a closing `%%End*` marker is glued
/// onto the end of a non-newline-terminated embedded payload line.
fn decrement_glued_nesting(
    line: &[u8],
    doc_depth: &mut usize,
    resource_depth: &mut usize,
    file_depth: &mut usize,
) {
    if *doc_depth > 0 && has_glued_dsc_end(line, b"%%EndDocument") {
        *doc_depth -= 1;
    } else if *resource_depth > 0 && has_glued_dsc_end(line, b"%%EndResource") {
        *resource_depth -= 1;
    } else if *file_depth > 0 && has_glued_dsc_end(line, b"%%EndFile") {
        *file_depth -= 1;
    }
}

/// Returns `true` if `s` starts with `@PJL` (ASCII case-insensitive) followed
/// by end-of-slice or ASCII whitespace.
fn is_pjl_command(s: &[u8]) -> bool {
    strip_prefix_ascii_case_insensitive(s, b"@PJL")
        .is_some_and(|rest| rest.first().is_none_or(|&b| b.is_ascii_whitespace()))
}

/// Strips `prefix` from `haystack` ignoring ASCII letter case.
fn strip_prefix_ascii_case_insensitive<'a>(haystack: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let head = haystack.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &haystack[prefix.len()..])
}

/// Strips `suffix` from `haystack` ignoring ASCII letter case.
fn strip_suffix_ascii_case_insensitive<'a>(haystack: &'a [u8], suffix: &[u8]) -> Option<&'a [u8]> {
    let split = haystack.len().checked_sub(suffix.len())?;
    haystack[split..]
        .eq_ignore_ascii_case(suffix)
        .then(|| &haystack[..split])
}

/// Returns the last byte offset in `haystack` where `needle` occurs ignoring
/// ASCII letter case.
fn rfind_subslice_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    haystack
        .windows(needle.len())
        .rposition(|w| w.eq_ignore_ascii_case(needle))
}
