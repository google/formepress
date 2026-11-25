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

//! Integration tests for [`formepress_ps::dsc`].

use formepress_ps::dsc::{self, MediaSpec, Orientation, Rect};

fn assert_rect_approx(actual: Option<Rect>, expected: (f64, f64, f64, f64)) {
    let r = actual.expect("expected Some(Rect)");
    assert!(
        (r.llx - expected.0).abs() < 1e-6,
        "llx: {} vs {}",
        r.llx,
        expected.0
    );
    assert!(
        (r.lly - expected.1).abs() < 1e-6,
        "lly: {} vs {}",
        r.lly,
        expected.1
    );
    assert!(
        (r.urx - expected.2).abs() < 1e-6,
        "urx: {} vs {}",
        r.urx,
        expected.2
    );
    assert!(
        (r.ury - expected.3).abs() < 1e-6,
        "ury: {} vs {}",
        r.ury,
        expected.3
    );
}

#[test]
fn parses_header_metadata_epsf_and_continuation_lines() {
    let ps = b"%!PS-Adobe-3.0 EPSF-3.0\n\
        %%Title: (Results \\(2026\\): )\n\
        %%+ (Caf\\351 Study)\n\
        %%Author: Jane Doe\n\
        %%Creator: dvips(k) 5.999\n\
        %%Subject: (Multiarch PostScript)\n\
        %%Keywords: postscript, pdf, html\n\
        %%DocumentMedia: Letter 612 792 0 () ()\n\
        %%+ A4 595.28 841.89 0 () ()\n\
        %%BoundingBox: 12 24 580 760\n\
        %%HiResBoundingBox: 12.5 24.25 579.75 759.5\n\
        %%EndComments\n\
        showpage\n\
        %%EOF\n";

    let info = dsc::parse_dsc(ps);
    assert!(info.is_dsc);
    assert!(info.is_epsf);
    assert_eq!(info.version.as_deref(), Some(b"%!PS-Adobe-3.0".as_slice()));
    assert_eq!(
        info.title.as_deref(),
        Some(b"Results (2026): Caf\xe9 Study".as_slice())
    );
    assert_eq!(info.author.as_deref(), Some(b"Jane Doe".as_slice()));
    assert_eq!(info.creator.as_deref(), Some(b"dvips(k) 5.999".as_slice()));
    assert_eq!(
        info.subject.as_deref(),
        Some(b"Multiarch PostScript".as_slice())
    );
    assert_eq!(
        info.keywords.as_deref(),
        Some(b"postscript, pdf, html".as_slice())
    );
    assert_rect_approx(info.bounding_box, (12.0, 24.0, 580.0, 760.0));
    assert_rect_approx(info.effective_bounding_box(), (12.5, 24.25, 579.75, 759.5));
    assert_eq!(
        info.document_media,
        vec![
            MediaSpec {
                name: b"Letter".to_vec(),
                width: 612.0,
                height: 792.0
            },
            MediaSpec {
                name: b"A4".to_vec(),
                width: 595.28,
                height: 841.89
            },
        ]
    );
    assert_eq!(
        info.find_media(b"a4"),
        Some(&MediaSpec {
            name: b"A4".to_vec(),
            width: 595.28,
            height: 841.89
        })
    );
}

#[test]
fn resolves_atend_from_trailer_and_page_trailer_while_ignoring_nested_docs() {
    let ps = b"%!PS-Adobe-2.0\r\n\
        %%Pages: (atend)\r\n\
        %%BoundingBox: (atend)\r\n\
        %%Orientation: (atend)\r\n\
        %%EndComments\r\n\
        %%Page: (i) 1\r\n\
        %%PageBoundingBox: (atend)\r\n\
        %%PageOrientation: Landscape\r\n\
        %%BeginDocument: embedded.eps\r\n\
        %!PS-Adobe-3.0 EPSF-3.0\r\n\
        %%Title: (Inner Graphic That Must Be Ignored)\r\n\
        %%Pages: 99\r\n\
        %%BoundingBox: 0 0 10 10\r\n\
        %%Page: 1 1\r\n\
        %%Trailer\r\n\
        %%BoundingBox: 0 0 20 20\r\n\
        %%EOF\r\n\
        %%EndDocument\r\n\
        showpage\r\n\
        %%PageTrailer\r\n\
        %%PageBoundingBox: 0 0 792 612\r\n\
        %%Page: 2 2\r\n\
        %%PageMedia: Letter\r\n\
        showpage\r\n\
        %%Trailer\r\n\
        %%Pages: 2 1\r\n\
        %%BoundingBox: 0 0 612 792\r\n\
        %%Orientation: Portrait\r\n\
        %%EOF\r\n";

    let info = dsc::parse_dsc(ps);
    assert!(info.is_dsc);
    assert!(!info.is_epsf);
    assert_eq!(info.title, None);
    assert_eq!(info.pages, Some(2));
    assert_eq!(info.orientation, Some(Orientation::Portrait));
    assert_rect_approx(info.bounding_box, (0.0, 0.0, 612.0, 792.0));

    assert_eq!(info.page_comments.len(), 2);
    assert_eq!(
        info.page_comments[0].label.as_deref(),
        Some(b"i".as_slice())
    );
    assert_eq!(info.page_comments[0].ordinal, Some(1));
    assert_eq!(
        info.page_comments[0].orientation,
        Some(Orientation::Landscape)
    );
    assert_rect_approx(info.page_comments[0].bounding_box, (0.0, 0.0, 792.0, 612.0));

    assert_eq!(
        info.page_comments[1].label.as_deref(),
        Some(b"2".as_slice())
    );
    assert_eq!(info.page_comments[1].ordinal, Some(2));
    assert_eq!(
        info.page_comments[1].media.as_deref(),
        Some(b"Letter".as_slice())
    );
    assert_eq!(Orientation::Landscape.pdf_rotate_degrees(), 90);
}

#[test]
fn handles_leading_blank_lines_indented_magic_and_headerless_dsc_comments() {
    // 1. Blank lines before `%!PS-Adobe-3.0 EPSF-3.0` still parse magic + header.
    let blank_first = b"   \n\t\r\n%!PS-Adobe-3.0 EPSF-3.0\n\
        %%Title: (After Blank Lines)\n\
        %%BoundingBox: 0 0 200 100\n\
        %%EndComments\n";
    let blank_info = dsc::parse_dsc(blank_first);
    assert!(blank_info.is_dsc);
    assert!(blank_info.is_epsf);
    assert_eq!(
        blank_info.version.as_deref(),
        Some(b"%!PS-Adobe-3.0".as_slice())
    );
    assert_eq!(
        blank_info.title.as_deref(),
        Some(b"After Blank Lines".as_slice())
    );
    assert_rect_approx(blank_info.bounding_box, (0.0, 0.0, 200.0, 100.0));

    // 2. Leading horizontal whitespace on `%!PS-Adobe-3.0` keeps `Section::Header`.
    let indented_magic = b"  \t%!PS-Adobe-3.0\n\
        %%Title: (Indented Magic)\n\
        %%Pages: 5\n\
        %%EndComments\n";
    let indented_info = dsc::parse_dsc(indented_magic);
    assert!(indented_info.is_dsc);
    assert_eq!(
        indented_info.version.as_deref(),
        Some(b"%!PS-Adobe-3.0".as_slice())
    );
    assert_eq!(
        indented_info.title.as_deref(),
        Some(b"Indented Magic".as_slice())
    );
    assert_eq!(indented_info.pages, Some(5));

    // 3. `%%...` on line 1 without a `%!` line is parsed rather than skipped.
    let no_magic = b"%%BoundingBox: 10 20 300 400\n%%Pages: 3\n%%EndComments\n";
    let no_magic_info = dsc::parse_dsc(no_magic);
    assert!(!no_magic_info.is_dsc);
    assert_eq!(no_magic_info.pages, Some(3));
    assert_rect_approx(no_magic_info.bounding_box, (10.0, 20.0, 300.0, 400.0));
}

#[test]
fn paren_string_tokens_do_not_overallocate_remaining_input_tail() {
    let mut ps = b"%!PS-Adobe-3.0\n\
        %%Title: (Short \\(Title\\))\n\
        %%DocumentMedia: (Letter) 612 792 0 () ()\n"
        .to_vec();
    for i in 0..32 {
        ps.extend_from_slice(format!("%%+ (Custom\\({i}\\)) 500 700 0 () ()\n").as_bytes());
    }
    ps.extend_from_slice(b"%%EndComments\n%%EOF\n");

    let info = dsc::parse_dsc(&ps);
    assert_eq!(info.title.as_deref(), Some(b"Short (Title)".as_slice()));
    assert_eq!(info.document_media.len(), 33);
    assert_eq!(info.document_media[0].name, b"Letter");
    assert!(info.document_media[0].name.capacity() <= 32);
    assert_eq!(info.document_media[1].name, b"Custom(0)");
    assert!(info.document_media[1].name.capacity() <= 32);
}

#[test]
fn ignores_malformed_and_binary_inputs_safely() {
    let junk = b"\x00\xff%!PS-Adobe-3.0\n%%BoundingBox: NaN 1 2\n%%Pages: nope\n";
    let info = dsc::parse_dsc(junk);
    assert!(!info.is_dsc);
    assert_eq!(info.bounding_box, None);
    assert_eq!(info.pages, None);

    // Finite endpoints whose difference overflows f64 to INFINITY must not pass
    // `has_positive_area`.
    let overflow_bbox =
        b"%!PS-Adobe-3.0\n%%BoundingBox: -1e308 -1e308 1e308 1e308\n%%EndComments\n";
    assert_eq!(dsc::parse_dsc(overflow_bbox).effective_bounding_box(), None);

    // Executable code on line 1 starts in `Section::Body` rather than `Section::Header`.
    let raw_ps = b"save /foo 1 def\n%%Title: (Not a header comment)\n%%BoundingBox: 0 0 50 50\n";
    let raw_info = dsc::parse_dsc(raw_ps);
    assert!(!raw_info.is_dsc);
    assert_eq!(raw_info.title, None);
    assert_eq!(raw_info.bounding_box, None);
}

#[test]
fn skips_cmap_resources_counted_data_and_preserves_page_bbox_precedence() {
    let ps = b"%!PS-Adobe-3.0\n\
        %%Pages: (atend)\n\
        %%Orientation: Upside-Down\n\
        %%EndComments\n\
        %%BeginProlog\n\
        %%BeginResource: CMap (Custom-UTF16)\n\
        %!PS-Adobe-3.0 Resource-CMap\n\
        %%Title: (Inner CMap Title)\n\
        %%EOF\n\
        %%EndResource\n\
        %%EndProlog\n\
        %%Page: 1 1\n\
        %%PageBoundingBox: 0 0 612 792\n\
        %%BeginData: 15 Binary Bytes\n\
        012\n%%EOF\n789AB%%EndData\n\
        %%BoundingBox: 10 10 50 50\n\
        showpage\n\
        %%Trailer\n\
        %%Pages: 1\n\
        %%EOF\n";

    let info = dsc::parse_dsc(ps);
    assert_eq!(info.title, None);
    assert_eq!(info.pages, Some(1));
    assert_eq!(info.orientation, Some(Orientation::UpsideDown));
    assert_eq!(info.page_comments.len(), 1);
    assert_rect_approx(info.page_comments[0].bounding_box, (0.0, 0.0, 612.0, 792.0));
}

#[test]
fn handles_glued_end_markers_two_token_lines_data_and_defaults_in_header() {
    let ps = b"%!PS-Adobe-3.0\n\
        %%BeginDefaults\n\
        %%PageBoundingBox: 0 0 500 700\n\
        %%EndDefaults\n\
        %%Title: (Draft 1 - unclosed paren\n\
        %%Author: (Single Segment)\n\
        %%DocumentMedia: Letter 612 792 0 () ()\n\
        %%EndComments\n\
        %%BeginProlog\n\
        %%BeginDocumentSetup\n\
        %%EndDocumentSetup\n\
        %%BeginResource: font Foo\n\
        %%Pages: 99\n\
        %%EndResource: font Foo\n\
        %%EndProlog\n\
        %%Page: 1 1\n\
        %%BeginDocument: glued.eps\n\
        %%Page: 99 99\n\
        %%EOF%%EndDocument\n\
        %%BeginData: 2 Lines\n\
        %%Page: 88 88\n\
        %%EOF\n\
        %%EndData\n\
        showpage\n\
        %%Page: 2 2\n\
        %%BeginFile: inline.ps\n\
        showpage%%EndFile\n\
        showpage\n\
        %%Trailer\n\
        %%DocumentMedia: Letter 612 792 0 () ()\n\
        %%EOF\x04\n\
        %%Page: 3 3\n";

    let info = dsc::parse_dsc(ps);
    assert!(info.is_dsc);
    assert_eq!(
        info.title.as_deref(),
        Some(b"(Draft 1 - unclosed paren".as_slice())
    );
    assert_eq!(info.author.as_ref().map(Vec::capacity), Some(14));
    assert_eq!(info.author.as_deref(), Some(b"Single Segment".as_slice()));
    assert_rect_approx(info.bounding_box, (0.0, 0.0, 500.0, 700.0));
    assert_eq!(
        info.document_media,
        vec![MediaSpec {
            name: b"Letter".to_vec(),
            width: 612.0,
            height: 792.0
        }]
    );
    assert_eq!(info.page_comments.len(), 2);
    assert_eq!(
        info.page_comments[0].label.as_deref(),
        Some(b"1".as_slice())
    );
    assert_eq!(info.page_comments[0].ordinal, Some(1));
    assert_eq!(
        info.page_comments[1].label.as_deref(),
        Some(b"2".as_slice())
    );
    assert_eq!(info.page_comments[1].ordinal, Some(2));

    // `(atend)` on `%%DocumentMedia:` defers media resolution to `%%Trailer`.
    let atend_media = b"%!PS-Adobe-3.0\n\
        %%DocumentMedia: (atend)\n\
        %%EndComments\n\
        %%Trailer\n\
        %%DocumentMedia: A4 595 842 0 () ()\n\
        %%EOF\n";
    let atend_info = dsc::parse_dsc(atend_media);
    assert_eq!(
        atend_info.document_media,
        vec![MediaSpec {
            name: b"A4".to_vec(),
            width: 595.0,
            height: 842.0
        }]
    );
}
