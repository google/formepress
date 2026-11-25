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

//! Integration tests for [`formepress_ps::container`].

use formepress_ps::container::{self, ContainerError, ExtractedPayload, PayloadKind};

fn build_dos_eps(ps: &[u8], tiff_preview: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; 30];
    buf[0..4].copy_from_slice(&[0xC5, 0xD0, 0xD3, 0xC6]);
    let ps_offset = 30u32;
    let ps_len = ps.len() as u32;
    let tiff_offset = ps_offset + ps_len;
    let tiff_len = tiff_preview.len() as u32;
    buf[4..8].copy_from_slice(&ps_offset.to_le_bytes());
    buf[8..12].copy_from_slice(&ps_len.to_le_bytes());
    buf[20..24].copy_from_slice(&tiff_offset.to_le_bytes());
    buf[24..28].copy_from_slice(&tiff_len.to_le_bytes());
    buf[28..30].copy_from_slice(&0xFFFFu16.to_le_bytes());
    buf.extend_from_slice(ps);
    buf.extend_from_slice(tiff_preview);
    buf
}

#[test]
fn plain_postscript_passes_through_unchanged() {
    let input = b"%!PS-Adobe-3.0\n%%Pages: 1\n(Hello) show showpage\n%%EOF\n";
    assert_eq!(
        container::extract_payload(input),
        Ok(ExtractedPayload {
            kind: PayloadKind::PostScript,
            data: input.as_slice(),
            stripped_dos_eps: false,
            stripped_pjl_bytes: 0,
            truncated_after_eof: false,
        })
    );
}

#[test]
fn unwraps_dos_binary_epsf_header_and_discards_tiff_preview() {
    let ps = b"%!PS-Adobe-3.0 EPSF-3.0\r\n%%BoundingBox: 0 0 100 50\r\nshowpage\r\n%%EOF\r\n";
    let tiff = b"II*\x00fake-tiff-preview-bytes-that-would-break-lexer";
    let raw = build_dos_eps(ps, tiff);

    assert_eq!(
        container::extract_payload(&raw),
        Ok(ExtractedPayload {
            kind: PayloadKind::PostScript,
            data: ps.as_slice(),
            stripped_dos_eps: true,
            stripped_pjl_bytes: 0,
            truncated_after_eof: false,
        })
    );
}

#[test]
fn rejects_truncated_and_out_of_bounds_dos_eps_headers() {
    let short = [0xC5, 0xD0, 0xD3, 0xC6, 30, 0, 0, 0];
    assert_eq!(
        container::extract_payload(&short),
        Err(ContainerError::TruncatedDosEpsHeader { input_len: 8 })
    );

    let mut bad = vec![0u8; 32];
    bad[0..4].copy_from_slice(&[0xC5, 0xD0, 0xD3, 0xC6]);
    bad[4..8].copy_from_slice(&30u32.to_le_bytes());
    bad[8..12].copy_from_slice(&100u32.to_le_bytes());
    assert_eq!(
        container::extract_payload(&bad),
        Err(ContainerError::OutOfBoundsDosEpsRange {
            offset: 30,
            len: 100,
            input_len: 32
        })
    );

    let mut overlap = vec![0u8; 64];
    overlap[0..4].copy_from_slice(&[0xC5, 0xD0, 0xD3, 0xC6]);
    overlap[4..8].copy_from_slice(&0u32.to_le_bytes());
    overlap[8..12].copy_from_slice(&30u32.to_le_bytes());
    assert_eq!(
        container::extract_payload(&overlap),
        Err(ContainerError::OutOfBoundsDosEpsRange {
            offset: 0,
            len: 30,
            input_len: 64
        })
    );

    let mut overflow = vec![0u8; 32];
    overflow[0..4].copy_from_slice(&[0xC5, 0xD0, 0xD3, 0xC6]);
    overflow[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    overflow[8..12].copy_from_slice(&10u32.to_le_bytes());
    assert!(matches!(
        container::extract_payload(&overflow),
        Err(ContainerError::OutOfBoundsDosEpsRange { .. })
    ));
}

#[test]
fn strips_ctrl_d_and_hp_pjl_wrappers() {
    let ps_body = b"%!PS-Adobe-3.0\n(In job) show showpage\n%%EOF\n";
    let mut spooled = Vec::new();
    spooled.extend_from_slice(
        b"\x04\x1b%-12345X@PJL JOB NAME=\"test\"\r\n\
          @PJL SET DUPLEX=OFF\r\n\
          @PJL ENTER LANGUAGE = POSTSCRIPT\r\n\x1b%-12345X",
    );
    spooled.extend_from_slice(ps_body);
    spooled.extend_from_slice(b"\x04\x1b%-12345X@PJL EOJ\r\n\x1b%-12345X\x04");

    let extracted = container::extract_payload(&spooled).unwrap();
    assert_eq!(extracted.kind, PayloadKind::PostScript);
    assert_eq!(extracted.data, ps_body.as_slice());
    assert!(!extracted.stripped_dos_eps);
    assert!(extracted.stripped_pjl_bytes > 0);
    assert!(!extracted.truncated_after_eof);
}

#[test]
fn strips_whitespace_around_leading_pjl_and_ctrl_d() {
    let ps_body = b"%!PS-Adobe-3.0\n(Hello) show showpage\n%%EOF\n";

    // ASCII whitespace before/after `Ctrl-D`, UEL (including lowercase `x`), and `@PJL` blocks.
    let framed_cases: &[&[u8]] = &[
        b"  \r\n\x04\r\n",
        b"\x04\r\n\x1b%-12345X@PJL JOB\r\n@PJL ENTER LANGUAGE=POSTSCRIPT\r\n\r\n",
        b"\x1b%-12345x@pjl enter language = postscript\r\n\x1b%-12345x\r\n",
        b" \t\r\n\x1b%-12345X\r\n  @PJL ENTER LANGUAGE=POSTSCRIPT\r\n\x04\x0c\n",
        b"\r\n  @PJL ENTER LANGUAGE=POSTSCRIPT\r\n",
    ];
    for &prefix in framed_cases {
        let mut input = prefix.to_vec();
        input.extend_from_slice(ps_body);
        let extracted = container::extract_payload(&input).unwrap();
        assert_eq!(extracted.kind, PayloadKind::PostScript);
        assert_eq!(extracted.data, ps_body.as_slice());
        assert_eq!(extracted.stripped_pjl_bytes, prefix.len());
        assert!(!extracted.truncated_after_eof);
    }

    // Unframed PostScript with leading whitespace stays untouched with 0 stripped bytes.
    let mut unframed = b"  \r\n".to_vec();
    unframed.extend_from_slice(ps_body);
    let extracted = container::extract_payload(&unframed).unwrap();
    assert_eq!(extracted.kind, PayloadKind::PostScript);
    assert_eq!(extracted.data, unframed.as_slice());
    assert_eq!(extracted.stripped_pjl_bytes, 0);
    assert!(!extracted.truncated_after_eof);
}

#[test]
fn strips_trailing_ctrl_d_newline_long_pjl_trailers_and_payload_with_inner_uel() {
    let ps_body = b"%!PS-Adobe-3.0\n(\x1b%-12345X literal) show showpage\n%%EOF\n";

    // Trailing `\x04\r\n` left by spoolers must not leave `0x04` inside payload.
    let mut with_ctrl_d_crlf = ps_body.to_vec();
    with_ctrl_d_crlf.extend_from_slice(b"\x04\r\n");
    let ex1 = container::extract_payload(&with_ctrl_d_crlf).unwrap();
    assert_eq!(ex1.data, ps_body.as_slice());
    assert!(!ex1.truncated_after_eof);

    // PJL trailers well beyond 256 bytes (plus an earlier UEL inside PS payload) strip cleanly.
    let mut long_pjl = ps_body.to_vec();
    long_pjl.extend_from_slice(b"\x04\n\x1b%-12345X@PJL USTATUS JOB = ON\r\n");
    for i in 0..20 {
        long_pjl.extend_from_slice(
            format!("@PJL COMMENT line-{i:02}-padding-0123456789\r\n").as_bytes(),
        );
    }
    long_pjl.extend_from_slice(
        b"@PJL EOJ NAME = \"very-long-spooled-print-job\"\r\n\x1b%-12345X\x04\n",
    );
    let ex2 = container::extract_payload(&long_pjl).unwrap();
    assert_eq!(ex2.data, ps_body.as_slice());
    assert!(!ex2.truncated_after_eof);

    // Trailing `@PJL` without UEL and lowercase `\x1b%-12345x` UEL trailers strip cleanly.
    for trailer in [
        b"@PJL EOJ\r\n".as_slice(),
        b"\x04@PJL USTATUS JOB = OFF\r\n@PJL EOJ\r\n\x04",
        b"\x1b%-12345x@pjl eoj\r\n\x1b%-12345x",
    ] {
        let mut with_trailer = ps_body.to_vec();
        with_trailer.extend_from_slice(trailer);
        let ex = container::extract_payload(&with_trailer).unwrap();
        assert_eq!(ex.data, ps_body.as_slice());
        assert!(!ex.truncated_after_eof);
    }

    // Same-line `%%EOF\x04@PJL EOJ\r\n` strips the PJL trailer without flagging garbage.
    let sameline_pjl = b"%!PS-Adobe-3.0\nshowpage\n%%EOF\x04@PJL EOJ\r\n";
    let ex_same = container::extract_payload(sameline_pjl).unwrap();
    assert_eq!(ex_same.data, b"%!PS-Adobe-3.0\nshowpage\n%%EOF".as_slice());
    assert!(!ex_same.truncated_after_eof);

    // `%%EOF\x04\ngarbage` and same-line `%%EOF\x04garbage` truncate post-EOF junk.
    for eof_garbage in [
        b"%!PS-Adobe-3.0\nshowpage\n%%EOF\x04\ngarbage".as_slice(),
        b"%!PS-Adobe-3.0\nshowpage\n%%EOF\x04garbage\nmore",
    ] {
        let ex = container::extract_payload(eof_garbage).unwrap();
        assert_eq!(ex.data, b"%!PS-Adobe-3.0\nshowpage\n%%EOF".as_slice());
        assert!(ex.truncated_after_eof);
    }
}

#[test]
fn preserves_eof_inside_cmap_resources_embedded_files_and_counted_data_blocks() {
    let ps_prefix = b"%!PS-Adobe-3.0\n\
        %%BeginProlog\n\
        %%BeginDocumentSetup\n\
        %%EndDocumentSetup\n\
        %%BeginResource: CMap (Identity-H)\n\
        %!PS-Adobe-3.0 Resource-CMap\n\
        begincmap endcmap\n\
        %%EOF\n\
        %%EndResource: CMap (Identity-H)\n\
        %%BeginFile: helper.ps\n\
        %%EOF%%EndFile\n\
        %%EndProlog\n\
        %%Page: 1 1\n\
        %%BeginDocument: glued.eps\n\
        showpage\n\
        %%EOF%%EndDocument\n\
        %%BeginData: 2 Lines\n\
        %%EOF\n\
        %%EndData_fake\n\
        %%EndData\n\
        %%BeginData: 18 Binary Bytes\n\
        abc\n%%EOF\n%%EndDat%%EndData\n\
        showpage\n\
          %%EOF\n";
    let mut input = ps_prefix.to_vec();
    input.extend_from_slice(b"trailing junk");
    let ex = container::extract_payload(&input).unwrap();
    assert_eq!(ex.kind, PayloadKind::PostScript);
    assert_eq!(ex.data, ps_prefix.as_slice());
    assert!(ex.truncated_after_eof);
}

#[test]
fn detects_pdf_passthrough_without_ps_eof_truncation() {
    // Incremental-update PDFs legitimately contain multiple %%EOF markers.
    let pdf = b"\x04\x1b%-12345X@PJL ENTER LANGUAGE=PDF\n\
        %PDF-1.5\n1 0 obj\n<<>>\nendobj\n%%EOF\n2 0 obj\n<<>>\nendobj\n%%EOF\n";
    let ex = container::extract_payload(pdf).unwrap();
    assert_eq!(ex.kind, PayloadKind::Pdf);
    assert_eq!(
        ex.data,
        b"%PDF-1.5\n1 0 obj\n<<>>\nendobj\n%%EOF\n2 0 obj\n<<>>\nendobj\n%%EOF\n".as_slice()
    );
    assert!(!ex.truncated_after_eof);
}

#[test]
fn truncates_bogus_suffix_after_toplevel_eof_ignoring_nested_documents() {
    let ps_prefix = b"%!PS-Adobe-3.0\n\
        %%Page: 1 1\n\
        %%BeginDocument: figure1.eps\n\
        %!PS-Adobe-2.0 EPSF-2.0\n\
        %%BeginDocument: inner.eps\n\
        %%EOF\n\
        %%EndDocument\n\
        showpage\n\
        %%EOF\n\
        %%EndDocument\n\
        showpage\n\
        %%Trailer\n\
        %%EOF\r\n";
    let mut input = ps_prefix.to_vec();
    input.extend_from_slice(b"HTTP/1.1 trailing garbage %%EndDocument \x00\xff");

    let ex = container::extract_payload(&input).unwrap();
    assert_eq!(ex.kind, PayloadKind::PostScript);
    assert_eq!(ex.data, ps_prefix.as_slice());
    assert!(ex.truncated_after_eof);
}

#[test]
fn handles_cr_only_line_endings_and_bogus_extra_end_document() {
    let ps_prefix = b"%!PS-Adobe-3.0\r%%EndDocument\rshowpage\r%%EOF\r";
    let mut input = ps_prefix.to_vec();
    input.extend_from_slice(b"junk after mac CR eof");

    let ex = container::extract_payload(&input).unwrap();
    assert_eq!(ex.kind, PayloadKind::PostScript);
    assert_eq!(ex.data, ps_prefix.as_slice());
    assert!(ex.truncated_after_eof);
}
