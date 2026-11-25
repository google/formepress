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

//! Two-pass Adobe Document Structuring Conventions (DSC 3.0, Tech Note #5001)
//! comment parser.
//!
//! Extracts document-level and page-level bounding boxes, orientations, media
//! sizes, page counts, EPSF flags, and raw metadata byte strings (`%%Title`,
//! `%%Author`, `%%Creator`, `%%Subject`, `%%Keywords`, `%%CreationDate`,
//! `%%For`), resolving `(atend)` placeholders from `%%Trailer` and
//! `%%PageTrailer` sections while ignoring comments inside nested
//! `%%BeginDocument:`, `%%BeginResource:`, `%%BeginFile:`, `%%BeginData:`, and
//! `%%BeginBinary:` blocks.

/// Axis-aligned rectangle in default PostScript user-space points (1/72 inch).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Lower-left X coordinate in default user-space points.
    pub llx: f64,
    /// Lower-left Y coordinate in default user-space points.
    pub lly: f64,
    /// Upper-right X coordinate in default user-space points.
    pub urx: f64,
    /// Upper-right Y coordinate in default user-space points.
    pub ury: f64,
}

impl Rect {
    /// Returns a rectangle normalized so `llx <= urx` and `lly <= ury`.
    pub fn normalized(self) -> Self {
        Self {
            llx: self.llx.min(self.urx),
            lly: self.lly.min(self.ury),
            urx: self.llx.max(self.urx),
            ury: self.lly.max(self.ury),
        }
    }

    /// Width of the normalized rectangle in points.
    pub fn width(self) -> f64 {
        let r = self.normalized();
        r.urx - r.llx
    }

    /// Height of the normalized rectangle in points.
    pub fn height(self) -> f64 {
        let r = self.normalized();
        r.ury - r.lly
    }

    /// Returns true if all coordinates and computed dimensions are finite and
    /// enclose non-zero positive area.
    pub fn has_positive_area(self) -> bool {
        let w = self.width();
        let h = self.height();
        self.llx.is_finite()
            && self.lly.is_finite()
            && self.urx.is_finite()
            && self.ury.is_finite()
            && w.is_finite()
            && h.is_finite()
            && w > 0.0
            && h > 0.0
    }
}

/// DSC page or document viewing orientation (`%%Orientation` /
/// `%%PageOrientation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    /// Upright orientation (`0` degrees rotation).
    Portrait,
    /// Rotated 90 degrees clockwise when viewed upright.
    Landscape,
    /// Rotated 180 degrees (`Upside-Down`).
    UpsideDown,
    /// Rotated 270 degrees clockwise (`Seascape` / reverse landscape).
    Seascape,
}

impl Orientation {
    /// Clockwise PDF `/Rotate` angle corresponding to this DSC orientation.
    pub fn pdf_rotate_degrees(self) -> u16 {
        match self {
            Self::Portrait => 0,
            Self::Landscape => 90,
            Self::UpsideDown => 180,
            Self::Seascape => 270,
        }
    }
}

/// Named physical media entry declared via `%%DocumentMedia:`.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaSpec {
    /// Case-insensitive media tag referenced by `%%PageMedia:`.
    pub name: Vec<u8>,
    /// Media width in PostScript points (1/72 inch).
    pub width: f64,
    /// Media height in PostScript points (1/72 inch).
    pub height: f64,
}

/// Metadata parsed from a single top-level `%%Page:` section.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PageComments {
    /// Human-readable page label token from `%%Page: <label> <ordinal>`.
    pub label: Option<Vec<u8>>,
    /// 1-based physical page ordinal from `%%Page: <label> <ordinal>`.
    pub ordinal: Option<u32>,
    /// Page-specific integer bounding box from `%%PageBoundingBox:`.
    pub bounding_box: Option<Rect>,
    /// Page-specific fractional bounding box from `%%PageHiResBoundingBox:`.
    pub hi_res_bounding_box: Option<Rect>,
    /// Page-specific viewing orientation from `%%PageOrientation:`.
    pub orientation: Option<Orientation>,
    /// Named media reference from `%%PageMedia:` matching [`DscInfo::document_media`].
    pub media: Option<Vec<u8>>,
}

impl PageComments {
    /// Returns `hi_res_bounding_box` when present and non-empty, otherwise
    /// `bounding_box`.
    pub fn effective_bounding_box(&self) -> Option<Rect> {
        self.hi_res_bounding_box
            .filter(|r| r.has_positive_area())
            .or_else(|| self.bounding_box.filter(|r| r.has_positive_area()))
    }
}

/// Aggregated DSC 3.0 metadata for a PostScript or EPS document.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DscInfo {
    /// True if the input starts with `%!PS-Adobe-`.
    pub is_dsc: bool,
    /// True if the `%!PS-Adobe-` header declares an `EPSF-` token.
    pub is_epsf: bool,
    /// Header line token immediately starting `%!PS-Adobe-...`, if present.
    pub version: Option<Vec<u8>>,
    /// Raw byte string from `%%Title:` (frequently PDFDocEncoding/WinAnsi).
    pub title: Option<Vec<u8>>,
    /// Raw byte string from `%%Author:`.
    pub author: Option<Vec<u8>>,
    /// Raw byte string from `%%Creator:`.
    pub creator: Option<Vec<u8>>,
    /// Raw byte string from `%%CreationDate:`.
    pub creation_date: Option<Vec<u8>>,
    /// Raw byte string from `%%For:`.
    pub for_user: Option<Vec<u8>>,
    /// Raw byte string from `%%Subject:`.
    pub subject: Option<Vec<u8>>,
    /// Raw byte string from `%%Keywords:`.
    pub keywords: Option<Vec<u8>>,
    /// Declared total page count from `%%Pages:`.
    pub pages: Option<u32>,
    /// Document `%%BoundingBox:`.
    pub bounding_box: Option<Rect>,
    /// Document `%%HiResBoundingBox:`.
    pub hi_res_bounding_box: Option<Rect>,
    /// Document `%%Orientation:`.
    pub orientation: Option<Orientation>,
    /// Declared `%%DocumentMedia:` entries in appearance order.
    pub document_media: Vec<MediaSpec>,
    /// Top-level `%%Page:` descriptors in appearance order.
    pub page_comments: Vec<PageComments>,
}

impl DscInfo {
    /// Returns `hi_res_bounding_box` when present and non-empty, otherwise
    /// `bounding_box`.
    pub fn effective_bounding_box(&self) -> Option<Rect> {
        self.hi_res_bounding_box
            .filter(|r| r.has_positive_area())
            .or_else(|| self.bounding_box.filter(|r| r.has_positive_area()))
    }

    /// Resolves a media tag name against `document_media` (case-insensitively).
    pub fn find_media(&self, name: &[u8]) -> Option<&MediaSpec> {
        self.document_media
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
    }
}

/// Active structural region of a DSC 3.0 document during single-pass scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    /// Document header comments prior to `%%EndComments` or executable code.
    Header,
    /// `%%BeginDefaults` .. `%%EndDefaults` fallback settings block.
    Defaults,
    /// Prolog, setup, or non-page body outside header/page/trailer comments.
    Body,
    /// Inside a top-level `%%Page:` section before `%%PageTrailer`.
    Page,
    /// Inside `%%PageTrailer`, resolving page-level `(atend)` placeholders.
    PageTrailer,
    /// Inside document `%%Trailer`, resolving header `(atend)` placeholders.
    Trailer,
}

/// Tracks which document-header comments deferred their value with `(atend)`.
#[derive(Default)]
struct AtendFlags {
    pages: bool,
    bbox: bool,
    hires_bbox: bool,
    orientation: bool,
    document_media: bool,
}

/// Tracks which page-level comments deferred their value with `(atend)`.
#[derive(Default)]
struct PageAtendFlags {
    bbox: bool,
    hires_bbox: bool,
    orientation: bool,
}

/// Parses DSC 3.0 structural comments from `data`.
///
/// Safe to invoke on arbitrary binary or non-DSC inputs; malformed comments are
/// ignored without failing conversion. Resolves `(atend)` placeholders from
/// `%%PageTrailer` and `%%Trailer` while skipping nested `%%BeginDocument:`,
/// `%%BeginResource:` (including embedded Tech Note #5014 CMaps),
/// `%%BeginFile:`, and `%%BeginData:` / `%%BeginBinary:` blocks.
///
/// # Examples
///
/// ```
/// use formepress_ps::dsc::parse_dsc;
///
/// let ps = b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 200 100\n%%Title: (Demo)\n%%EndComments\n";
/// let info = parse_dsc(ps);
/// assert!(info.is_dsc && info.is_epsf);
/// assert_eq!(info.title.as_deref(), Some(b"Demo".as_slice()));
/// assert_eq!(info.effective_bounding_box().unwrap().width(), 200.0);
/// ```
pub fn parse_dsc(data: &[u8]) -> DscInfo {
    let mut info = DscInfo::default();
    let mut pos = 0usize;
    let mut section = Section::Header;
    let mut pre_defaults_section = Section::Body;
    let mut seen_non_empty = false;
    let mut doc_depth = 0usize;
    let mut resource_depth = 0usize;
    let mut file_depth = 0usize;
    let mut doc_atend = AtendFlags::default();
    let mut page_atend = PageAtendFlags::default();

    while pos < data.len() {
        let (line, next_pos) = next_line(data, pos);
        pos = next_pos;
        let trimmed_line = trim_hspace(line);
        if trimmed_line.is_empty() {
            continue;
        }

        let at_top_level = doc_depth == 0 && resource_depth == 0 && file_depth == 0;
        if !seen_non_empty {
            seen_non_empty = true;
            parse_magic_line(trimmed_line, &mut info);
        }

        if !trimmed_line.starts_with(b"%%") {
            if !at_top_level {
                decrement_glued_nesting(
                    trimmed_line,
                    &mut doc_depth,
                    &mut resource_depth,
                    &mut file_depth,
                );
            } else if section == Section::Header && !trimmed_line.starts_with(b"%") {
                section = Section::Body;
            }
            continue;
        }

        // Skip counted `%%BeginData:` / `%%BeginBinary:` payloads immediately
        // before attempting `%%+` continuation coalescing so binary payload
        // lines beginning with `%%+` or `%%EOF` are never misread as DSC lines.
        if let Some(after) = trimmed_line.strip_prefix(b"%%BeginData:") {
            pos = skip_data_block(data, after, b"%%EndData", true, pos);
            continue;
        }
        if let Some(after) = trimmed_line.strip_prefix(b"%%BeginBinary:") {
            pos = skip_data_block(data, after, b"%%EndBinary", false, pos);
            continue;
        }

        // Coalesce any immediately following `%%+` continuation comment lines.
        let mut combined: Option<Vec<u8>> = None;
        while pos < data.len() {
            let (peek_line, peek_next) = next_line(data, pos);
            if let Some(cont) = trim_hspace(peek_line).strip_prefix(b"%%+") {
                let buf = combined.get_or_insert_with(|| trimmed_line.to_vec());
                let cont_trimmed = trim_hspace(cont);
                if !cont_trimmed.is_empty() {
                    buf.push(b' ');
                    buf.extend_from_slice(cont_trimmed);
                }
                pos = peek_next;
            } else {
                break;
            }
        }
        let full_line: &[u8] = match &combined {
            Some(buf) => buf.as_slice(),
            None => trimmed_line,
        };

        // Track nested documents, embedded resources (e.g. CMaps ending with
        // `%%EOF`), and embedded files before examining top-level keywords.
        if starts_with_dsc_keyword(full_line, b"%%BeginDocument") {
            doc_depth = doc_depth.saturating_add(1);
            continue;
        }
        if starts_with_dsc_keyword(full_line, b"%%EndDocument") {
            doc_depth = doc_depth.saturating_sub(1);
            continue;
        }
        if starts_with_dsc_keyword(full_line, b"%%BeginResource") {
            resource_depth = resource_depth.saturating_add(1);
            continue;
        }
        if starts_with_dsc_keyword(full_line, b"%%EndResource") {
            resource_depth = resource_depth.saturating_sub(1);
            continue;
        }
        if starts_with_dsc_keyword(full_line, b"%%BeginFile") {
            file_depth = file_depth.saturating_add(1);
            continue;
        }
        if starts_with_dsc_keyword(full_line, b"%%EndFile") {
            file_depth = file_depth.saturating_sub(1);
            continue;
        }
        if !at_top_level {
            decrement_glued_nesting(
                full_line,
                &mut doc_depth,
                &mut resource_depth,
                &mut file_depth,
            );
            continue;
        }

        let Some((keyword, value)) = split_dsc_comment(&full_line[2..]) else {
            continue;
        };

        // Section transitions.
        match keyword {
            b"EndComments" => {
                if section == Section::Header {
                    section = Section::Body;
                }
                continue;
            }
            b"BeginDefaults" => {
                if section != Section::Defaults {
                    pre_defaults_section = section;
                }
                section = Section::Defaults;
                continue;
            }
            b"EndDefaults" => {
                if section == Section::Defaults {
                    section = pre_defaults_section;
                }
                continue;
            }
            b"BeginProlog" | b"BeginSetup" => {
                section = Section::Body;
                continue;
            }
            b"Page" => {
                let mut page = PageComments::default();
                let (label, rest) = parse_dsc_token_or_string(value);
                if !label.is_empty() {
                    page.label = Some(label);
                }
                let ord_tok = first_token(rest);
                if let Some(ord) = parse_u32_ascii(ord_tok) {
                    page.ordinal = Some(ord);
                }
                info.page_comments.push(page);
                page_atend = PageAtendFlags::default();
                section = Section::Page;
                continue;
            }
            b"PageTrailer" => {
                if section == Section::Page {
                    section = Section::PageTrailer;
                }
                continue;
            }
            b"Trailer" => {
                section = Section::Trailer;
                continue;
            }
            _ if is_eof_keyword(keyword) => break,
            _ => {}
        }

        match section {
            Section::Header => apply_doc_comment(keyword, value, &mut info, &mut doc_atend, false),
            Section::Defaults => apply_defaults_comment(keyword, value, &mut info),
            Section::Trailer => apply_doc_comment(keyword, value, &mut info, &mut doc_atend, true),
            Section::Page => {
                if let Some(page) = info.page_comments.last_mut() {
                    apply_page_comment(keyword, value, page, &mut page_atend, false);
                }
            }
            Section::PageTrailer => {
                if let Some(page) = info.page_comments.last_mut() {
                    apply_page_comment(keyword, value, page, &mut page_atend, true);
                }
            }
            Section::Body => {}
        }
    }

    info
}

/// Parses the leading `%!PS-Adobe-...` magic comment line (already trimmed of
/// horizontal whitespace) to populate [`DscInfo::is_dsc`],
/// [`DscInfo::version`], and [`DscInfo::is_epsf`].
fn parse_magic_line(trimmed: &[u8], info: &mut DscInfo) {
    if !trimmed.starts_with(b"%!PS-Adobe") {
        return;
    }
    info.is_dsc = true;
    let mut iter = trimmed
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|t| !t.is_empty());
    if let Some(first) = iter.next() {
        info.version = Some(first.to_vec());
    }
    for tok in iter {
        if tok.starts_with(b"EPSF-") || tok == b"EPSF" {
            info.is_epsf = true;
        }
    }
}

/// Applies a document-header or `%%Trailer` comment (`in_trailer == true`) to
/// `info`, honoring `(atend)` deferral flags recorded in `atend`.
fn apply_doc_comment(
    keyword: &[u8],
    value: &[u8],
    info: &mut DscInfo,
    atend: &mut AtendFlags,
    in_trailer: bool,
) {
    match keyword {
        b"Title" => set_text_field(&mut info.title, value, in_trailer),
        b"Author" => set_text_field(&mut info.author, value, in_trailer),
        b"Creator" => set_text_field(&mut info.creator, value, in_trailer),
        b"CreationDate" => set_text_field(&mut info.creation_date, value, in_trailer),
        b"For" => set_text_field(&mut info.for_user, value, in_trailer),
        b"Subject" => set_text_field(&mut info.subject, value, in_trailer),
        b"Keywords" => set_text_field(&mut info.keywords, value, in_trailer),
        b"Pages" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.pages = true;
                }
            } else if (!in_trailer || atend.pages || info.pages.is_none())
                && let Some(n) = parse_pages_count(value)
            {
                info.pages = Some(n);
            }
        }
        b"BoundingBox" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.bbox = true;
                }
            } else if (!in_trailer || atend.bbox || info.bounding_box.is_none())
                && let Some(rect) = parse_rect(value)
            {
                info.bounding_box = Some(rect);
            }
        }
        b"HiResBoundingBox" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.hires_bbox = true;
                }
            } else if (!in_trailer || atend.hires_bbox || info.hi_res_bounding_box.is_none())
                && let Some(rect) = parse_rect(value)
            {
                info.hi_res_bounding_box = Some(rect);
            }
        }
        b"Orientation" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.orientation = true;
                }
            } else if (!in_trailer || atend.orientation || info.orientation.is_none())
                && let Some(o) = parse_orientation(value)
            {
                info.orientation = Some(o);
            }
        }
        b"DocumentMedia" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.document_media = true;
                }
            } else if !in_trailer || atend.document_media || info.document_media.is_empty() {
                parse_document_media(value, &mut info.document_media);
            }
        }
        _ => {}
    }
}

/// Applies fallback page bounding-box and orientation defaults from a
/// `%%BeginDefaults` section when not already specified in the document header.
fn apply_defaults_comment(keyword: &[u8], value: &[u8], info: &mut DscInfo) {
    match keyword {
        b"PageBoundingBox" if info.bounding_box.is_none() => {
            info.bounding_box = parse_rect(value);
        }
        b"PageHiResBoundingBox" if info.hi_res_bounding_box.is_none() => {
            info.hi_res_bounding_box = parse_rect(value);
        }
        b"PageOrientation" if info.orientation.is_none() => {
            info.orientation = parse_orientation(value);
        }
        _ => {}
    }
}

/// Applies a comment inside `%%Page:` or `%%PageTrailer` to `page`, honoring
/// per-page `(atend)` placeholders recorded in `atend`. Explicit `%%Page*:`
/// keywords take precedence over bare fallback keywords (`%%BoundingBox:`,
/// `%%HiResBoundingBox:`, `%%Orientation:`), which only populate empty slots or
/// resolve `(atend)` placeholders so an inline unbracketed EPS figure cannot
/// clobber an explicit `%%PageBoundingBox:`.
fn apply_page_comment(
    keyword: &[u8],
    value: &[u8],
    page: &mut PageComments,
    atend: &mut PageAtendFlags,
    in_trailer: bool,
) {
    match keyword {
        b"PageBoundingBox" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.bbox = true;
                }
            } else if (!in_trailer || atend.bbox || page.bounding_box.is_none())
                && let Some(rect) = parse_rect(value)
            {
                page.bounding_box = Some(rect);
            }
        }
        b"BoundingBox" => {
            if is_atend(value) {
                if !in_trailer && page.bounding_box.is_none() {
                    atend.bbox = true;
                }
            } else if (page.bounding_box.is_none() || (in_trailer && atend.bbox))
                && let Some(rect) = parse_rect(value)
            {
                page.bounding_box = Some(rect);
            }
        }
        b"PageHiResBoundingBox" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.hires_bbox = true;
                }
            } else if (!in_trailer || atend.hires_bbox || page.hi_res_bounding_box.is_none())
                && let Some(rect) = parse_rect(value)
            {
                page.hi_res_bounding_box = Some(rect);
            }
        }
        b"HiResBoundingBox" => {
            if is_atend(value) {
                if !in_trailer && page.hi_res_bounding_box.is_none() {
                    atend.hires_bbox = true;
                }
            } else if (page.hi_res_bounding_box.is_none() || (in_trailer && atend.hires_bbox))
                && let Some(rect) = parse_rect(value)
            {
                page.hi_res_bounding_box = Some(rect);
            }
        }
        b"PageOrientation" => {
            if is_atend(value) {
                if !in_trailer {
                    atend.orientation = true;
                }
            } else if (!in_trailer || atend.orientation || page.orientation.is_none())
                && let Some(o) = parse_orientation(value)
            {
                page.orientation = Some(o);
            }
        }
        b"Orientation" => {
            if is_atend(value) {
                if !in_trailer && page.orientation.is_none() {
                    atend.orientation = true;
                }
            } else if (page.orientation.is_none() || (in_trailer && atend.orientation))
                && let Some(o) = parse_orientation(value)
            {
                page.orientation = Some(o);
            }
        }
        b"PageMedia" if !is_atend(value) && page.media.is_none() => {
            let (tag, _) = parse_dsc_token_or_string(value);
            if !tag.is_empty() {
                page.media = Some(tag);
            }
        }
        _ => {}
    }
}

/// Populates a metadata string field in `slot`, skipping `(atend)` markers and
/// preserving an existing header value when scanning `%%Trailer`.
fn set_text_field(slot: &mut Option<Vec<u8>>, raw_value: &[u8], in_trailer: bool) {
    if is_atend(raw_value) {
        return;
    }
    if in_trailer && slot.is_some() {
        return;
    }
    let decoded = decode_dsc_text(raw_value);
    if !decoded.is_empty() {
        *slot = Some(decoded);
    }
}

/// Splits the body after `%%` into `(keyword, value)` around the first `:`,
/// trimming horizontal whitespace from both sides.
fn split_dsc_comment(after_percent_percent: &[u8]) -> Option<(&[u8], &[u8])> {
    if let Some(colon_idx) = after_percent_percent.iter().position(|&b| b == b':') {
        let key = trim_hspace(&after_percent_percent[..colon_idx]);
        let val = trim_hspace(&after_percent_percent[colon_idx + 1..]);
        if key.is_empty() {
            None
        } else {
            Some((key, val))
        }
    } else {
        let key = trim_hspace(after_percent_percent);
        if key.is_empty() {
            None
        } else {
            Some((key, b""))
        }
    }
}

/// Returns `true` if the leading token of `value` is `(atend)` (case-insensitive).
fn is_atend(value: &[u8]) -> bool {
    first_token(value).eq_ignore_ascii_case(b"(atend)")
}

/// Parses the leading `<numpages>` integer from a `%%Pages:` value.
fn parse_pages_count(value: &[u8]) -> Option<u32> {
    // DSC allows `%%Pages: <numpages> [<pageorder>]` (e.g. `%%Pages: 12 1` or
    // `%%Pages: 12 Ascend`).
    parse_u32_ascii(first_token(value))
}

/// Parses four whitespace-separated finite numbers into a [`Rect`].
fn parse_rect(value: &[u8]) -> Option<Rect> {
    let mut nums = [0.0f64; 4];
    let mut count = 0usize;
    for tok in value
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|t| !t.is_empty())
    {
        if count == 4 {
            break;
        }
        nums[count] = parse_f64_ascii(tok)?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let rect = Rect {
        llx: nums[0],
        lly: nums[1],
        urx: nums[2],
        ury: nums[3],
    };
    if rect.llx.is_finite() && rect.lly.is_finite() && rect.urx.is_finite() && rect.ury.is_finite()
    {
        Some(rect)
    } else {
        None
    }
}

/// Parses a DSC orientation keyword (`Portrait`, `Landscape`, `UpsideDown` /
/// `Upside-Down`, or `Seascape`) case-insensitively.
fn parse_orientation(value: &[u8]) -> Option<Orientation> {
    let tok = first_token(value);
    if tok.eq_ignore_ascii_case(b"Portrait") {
        Some(Orientation::Portrait)
    } else if tok.eq_ignore_ascii_case(b"Landscape") {
        Some(Orientation::Landscape)
    } else if tok.eq_ignore_ascii_case(b"UpsideDown") || tok.eq_ignore_ascii_case(b"Upside-Down") {
        Some(Orientation::UpsideDown)
    } else if tok.eq_ignore_ascii_case(b"Seascape") {
        Some(Orientation::Seascape)
    } else {
        None
    }
}

/// Parses one or more `<tag> <width> <height> <weight> <color> <type>` records
/// from a `%%DocumentMedia:` comment (including `%%+` continuations coalesced
/// with spaces).
fn parse_document_media(mut rest: &[u8], out: &mut Vec<MediaSpec>) {
    loop {
        rest = trim_hspace(rest);
        if rest.is_empty() {
            break;
        }
        let (name, after_name) = parse_dsc_token_or_string(rest);
        let (w_tok, after_w) = parse_dsc_token_or_string(after_name);
        let (h_tok, after_h) = parse_dsc_token_or_string(after_w);
        let (_, after_weight) = parse_dsc_token_or_string(after_h);
        let (_, after_color) = parse_dsc_token_or_string(after_weight);
        let (_, after_type) = parse_dsc_token_or_string(after_color);
        if !name.is_empty()
            && let (Some(width), Some(height)) = (parse_f64_ascii(&w_tok), parse_f64_ascii(&h_tok))
            && width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0
        {
            out.push(MediaSpec {
                name,
                width,
                height,
            });
        }
        if after_type.len() == rest.len() {
            break;
        }
        rest = after_type;
    }
}

/// Decodes a DSC `<text>` value: if wrapped in one or more PostScript
/// parenthesized strings `(...)` (including multi-segment values joined across
/// `%%+` continuation lines per Adobe Tech Note #5001 §4.4 / §4.6), resolves
/// balanced parentheses and PLRM backslash/octal escapes across all segments;
/// otherwise returns the trimmed raw bytes directly.
fn decode_dsc_text(value: &[u8]) -> Vec<u8> {
    let trimmed = trim_hspace(value);
    if trimmed.first() == Some(&b'(') {
        let mut combined = Vec::new();
        let mut rest = trimmed;
        let mut all_closed = true;
        while rest.first() == Some(&b'(') {
            let (decoded, tail, closed) = parse_ps_paren_string(rest);
            if !closed {
                all_closed = false;
                break;
            }
            if combined.is_empty() {
                combined = decoded;
            } else {
                combined.extend_from_slice(&decoded);
            }
            rest = trim_hspace(tail);
        }
        if all_closed && rest.is_empty() {
            return combined;
        }
    }
    trimmed.to_vec()
}

/// Parses a single DSC argument token — either a parenthesized PostScript
/// string `(...)` or a whitespace-delimited token — returning the decoded token
/// bytes and the trimmed remainder of `input`.
fn parse_dsc_token_or_string(input: &[u8]) -> (Vec<u8>, &[u8]) {
    let trimmed = trim_hspace(input);
    if trimmed.is_empty() {
        return (Vec::new(), b"");
    }
    if trimmed[0] == b'(' {
        let (decoded, tail, _) = parse_ps_paren_string(trimmed);
        return (decoded, trim_hspace(tail));
    }
    let end = trimmed
        .iter()
        .position(|&b| b == b' ' || b == b'\t')
        .unwrap_or(trimmed.len());
    (trimmed[..end].to_vec(), trim_hspace(&trimmed[end..]))
}

/// Decodes a leading PostScript literal string `(...)`, returning the unescaped
/// byte contents, the unread suffix after the closing `)`, and whether a
/// matching closing `)` was found.
fn parse_ps_paren_string(input: &[u8]) -> (Vec<u8>, &[u8], bool) {
    debug_assert_eq!(input.first(), Some(&b'('));
    // Fast path: scan until closing `)`, escape `\`, or nested `(` so simple
    // tokens (including `()`) never over-allocate `input.len()` for a long tail.
    let mut i = 1usize;
    while i < input.len() {
        match input[i] {
            b')' => return (input[1..i].to_vec(), &input[i + 1..], true),
            b'(' | b'\\' => break,
            _ => i += 1,
        }
    }
    if i >= input.len() {
        return (input[1..].to_vec(), b"", false);
    }

    let mut out = Vec::new();
    out.extend_from_slice(&input[1..i]);
    let mut depth = 1usize;
    while i < input.len() {
        match input[i] {
            b'(' => {
                depth += 1;
                out.push(b'(');
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return (out, &input[i..], true);
                }
                out.push(b')');
            }
            b'\\' => {
                i += 1;
                if i >= input.len() {
                    break;
                }
                let esc = input[i];
                match esc {
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        i += 1;
                    }
                    b'f' => {
                        out.push(0x0C);
                        i += 1;
                    }
                    b'\r' => {
                        i += 1;
                        if input.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'\n' => {
                        i += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        out.push(esc);
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val = (esc - b'0') as u16;
                        i += 1;
                        for _ in 0..2 {
                            if let Some(&d @ b'0'..=b'7') = input.get(i) {
                                val = val * 8 + (d - b'0') as u16;
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    _ => {
                        out.push(esc);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    (out, &input[i..], false)
}

/// Returns the first space/tab-delimited token in `input`.
fn first_token(input: &[u8]) -> &[u8] {
    let trimmed = trim_hspace(input);
    let end = trimmed
        .iter()
        .position(|&b| b == b' ' || b == b'\t')
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

/// Advances past a DSC 3.0 `%%BeginData: <count> [<type> [Bytes|Lines]]` or
/// `%%BeginBinary: <bytecount>` payload and its closing `end_marker` line
/// (`%%EndData` / `%%EndBinary`).
///
/// Honors exact byte/line counts when `end_marker` immediately follows the
/// counted span, and falls back to scanning for `end_marker` (including markers
/// attached to the end of a non-newline-terminated line) when a producer emits
/// a missing or miscounted length.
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
    let count = toks.next().and_then(parse_usize_ascii);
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
                if trim_hspace(line).starts_with(end_marker) {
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
                if trim_hspace(line).starts_with(end_marker) {
                    return next_pos;
                }
            }
        }
    }

    let mut pos = start_pos;
    while pos < data.len() {
        let (line, next_pos) = next_line(data, pos);
        let trimmed = trim_hspace(line);
        if trimmed.starts_with(end_marker) || trimmed.ends_with(end_marker) {
            return next_pos;
        }
        pos = next_pos;
    }
    data.len()
}

/// Parses an ASCII decimal `u32` token.
fn parse_u32_ascii(tok: &[u8]) -> Option<u32> {
    std::str::from_utf8(tok).ok()?.parse::<u32>().ok()
}

/// Parses an ASCII decimal `usize` token.
fn parse_usize_ascii(tok: &[u8]) -> Option<usize> {
    std::str::from_utf8(tok).ok()?.parse::<usize>().ok()
}

/// Parses an ASCII floating-point `f64` token.
fn parse_f64_ascii(tok: &[u8]) -> Option<f64> {
    std::str::from_utf8(tok).ok()?.parse::<f64>().ok()
}

/// Trims leading and trailing spaces (`0x20`) and horizontal tabs (`0x09`).
fn trim_hspace(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first == b' ' || first == b'\t' {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last == b' ' || last == b'\t' {
            s = rest;
        } else {
            break;
        }
    }
    s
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

/// Returns `true` if `keyword` (the portion of a `%%` comment before `:`)
/// designates top-level `%%EOF`, including `%%EOF\x04...` where `Ctrl-D`
/// immediately follows `EOF` without a newline.
fn is_eof_keyword(keyword: &[u8]) -> bool {
    keyword == b"EOF"
        || keyword
            .strip_prefix(b"EOF")
            .is_some_and(|rest| trim_hspace(rest).starts_with(&[0x04]))
}
