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

//! PostScript-to-PDF input inspection, page-box resolution, and distillation
//! built on [`formepress_ps`].

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use formepress_ps::container::{ContainerError, PayloadKind, extract_payload};
use formepress_ps::dsc::{DscInfo, Rect, parse_dsc};

/// Default US Letter page width in PostScript points (8.5 inches * 72 pt/in).
pub const DEFAULT_LETTER_WIDTH_PT: f64 = 612.0;

/// Default US Letter page height in PostScript points (11 inches * 72 pt/in).
pub const DEFAULT_LETTER_HEIGHT_PT: f64 = 792.0;

/// Result of unwrapping an input print stream and inspecting its header prior
/// to PostScript-to-PDF conversion.
#[derive(Debug, Clone, PartialEq)]
pub enum PreparedInput<'a> {
    /// Input was already a raw `%PDF-` document (after stripping any outer PJL
    /// or `Ctrl-D` spool framing) and can be passed through directly.
    PdfPassthrough(&'a [u8]),
    /// Unwrapped PostScript or EPS payload paired with its parsed DSC 3.0
    /// structural metadata.
    PostScript {
        /// Unwrapped PostScript/EPS source slice.
        data: &'a [u8],
        /// Parsed DSC 3.0 document and per-page metadata.
        dsc: Box<DscInfo>,
    },
}

/// Unwraps outer spooler/EPSF container framing from `input` and classifies it
/// for PDF passthrough or PostScript distillation.
///
/// # Errors
///
/// Propagates any [`ContainerError`] encountered when unwrapping a malformed
/// DOS Binary EPSF header.
///
/// # Examples
///
/// ```
/// use formepress_ps2pdf::{PreparedInput, inspect_input, resolve_page_media_box};
///
/// let eps = b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 300 200\n%%EndComments\nshowpage\n%%EOF\n";
/// match inspect_input(eps).unwrap() {
///     PreparedInput::PostScript { dsc, .. } => {
///         let bbox = resolve_page_media_box(&dsc, 0);
///         assert_eq!((bbox.width(), bbox.height()), (300.0, 200.0));
///     }
///     PreparedInput::PdfPassthrough(_) => panic!("expected PostScript"),
/// }
/// ```
pub fn inspect_input(input: &[u8]) -> Result<PreparedInput<'_>, ContainerError> {
    let extracted = extract_payload(input)?;
    match extracted.kind {
        PayloadKind::Pdf => Ok(PreparedInput::PdfPassthrough(extracted.data)),
        PayloadKind::PostScript => {
            let dsc = Box::new(parse_dsc(extracted.data));
            Ok(PreparedInput::PostScript {
                data: extracted.data,
                dsc,
            })
        }
    }
}

/// Resolves the effective PDF `/MediaBox` rectangle for 0-based `page_index`
/// from `dsc`, checking page-level bounding boxes, named `%%PageMedia:`
/// references, document-level bounding boxes, `%%DocumentMedia:` defaults, and
/// falling back to US Letter (`612 x 792` pt).
#[must_use]
pub fn resolve_page_media_box(dsc: &DscInfo, page_index: usize) -> Rect {
    if let Some(page) = dsc.page_comments.get(page_index) {
        if let Some(bbox) = page.effective_bounding_box() {
            return bbox.normalized();
        }
        if let Some(media_name) = page.media.as_deref()
            && let Some(media) = dsc.find_media(media_name)
        {
            return Rect {
                llx: 0.0,
                lly: 0.0,
                urx: media.width,
                ury: media.height,
            };
        }
    }
    if let Some(bbox) = dsc.effective_bounding_box() {
        return bbox.normalized();
    }
    if let Some(first_media) = dsc.document_media.first() {
        return Rect {
            llx: 0.0,
            lly: 0.0,
            urx: first_media.width,
            ury: first_media.height,
        };
    }
    Rect {
        llx: 0.0,
        lly: 0.0,
        urx: DEFAULT_LETTER_WIDTH_PT,
        ury: DEFAULT_LETTER_HEIGHT_PT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_through_pjl_wrapped_pdf_without_ps_parsing() {
        let spooled = b"\x04\x1b%-12345X@PJL ENTER LANGUAGE=PDF\r\n%PDF-1.7\n1 0 obj\n<<>>\nendobj\n%%EOF\n\x04";
        assert_eq!(
            inspect_input(spooled).unwrap(),
            PreparedInput::PdfPassthrough(b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n%%EOF\n")
        );
    }

    #[test]
    fn resolves_page_media_precedence_and_letter_fallback() {
        let ps = b"%!PS-Adobe-3.0\n\
            %%DocumentMedia: A4 595 842 0 () ()\n\
            %%EndComments\n\
            %%Page: 1 1\n\
            %%PageMedia: A4\n\
            showpage\n\
            %%Page: 2 2\n\
            %%PageBoundingBox: 10 20 310 220\n\
            showpage\n\
            %%EOF\n";
        let PreparedInput::PostScript { dsc, .. } = inspect_input(ps).unwrap() else {
            panic!("expected PostScript payload");
        };
        assert_eq!(
            resolve_page_media_box(&dsc, 0),
            Rect {
                llx: 0.0,
                lly: 0.0,
                urx: 595.0,
                ury: 842.0
            }
        );
        assert_eq!(
            resolve_page_media_box(&dsc, 1),
            Rect {
                llx: 10.0,
                lly: 20.0,
                urx: 310.0,
                ury: 220.0
            }
        );

        let bare_ps = b"%!PS-Adobe-3.0\nshowpage\n%%EOF\n";
        let PreparedInput::PostScript { dsc: bare_dsc, .. } = inspect_input(bare_ps).unwrap()
        else {
            panic!("expected PostScript payload");
        };
        assert_eq!(
            resolve_page_media_box(&bare_dsc, 0),
            Rect {
                llx: 0.0,
                lly: 0.0,
                urx: 612.0,
                ury: 792.0
            }
        );
    }
}
