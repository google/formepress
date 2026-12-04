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

//! Integration tests for [`formepress_ps::filters_compress`].

use std::io::Write;

use flate2::Compression;
use flate2::write::{DeflateEncoder, ZlibEncoder};
use formepress_ps::filters_compress::{
    CcittFaxDecodeFilter, CcittParams, DctDecodeFilter, FlateDecodeFilter, LzwDecodeFilter,
    PredictorParams, read_raw_jpeg_frame, wrap_with_predictor,
};
use formepress_ps::stream::{ByteSource, FilterStream, SliceStream, StreamError, StreamTable};
use weezl::BitOrder;
use weezl::encode::Encoder as LzwEncoder;

#[test]
fn flate_decode_preserves_trailing_stream_after_zlib_eod() {
    let payload = b"PostScript Level 3 FlateDecode stream payload repeated repeated!";
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(payload).expect("zlib write");
    let mut wire = enc.finish().expect("zlib finish");
    wire.extend_from_slice(b" restore showpage");

    let mut f = FilterStream::new(SliceStream::new(&wire), Box::new(FlateDecodeFilter::new()));
    let decoded = f.drain_to_vec(4096).expect("flate decode");
    assert_eq!(decoded, payload.as_slice());

    let tail = f.into_inner().drain_to_vec(128).expect("tail");
    assert_eq!(tail, b" restore showpage");
}

#[test]
fn flate_decode_supports_raw_deflate_fallback() {
    let payload = b"Headerless raw deflate fallback test payload 1234567890";
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(payload).expect("deflate write");
    let wire = enc.finish().expect("deflate finish");

    let mut f = FilterStream::new(SliceStream::new(&wire), Box::new(FlateDecodeFilter::new()));
    assert_eq!(
        f.drain_to_vec(4096).expect("raw deflate"),
        payload.as_slice()
    );
}

#[test]
fn lzw_decode_supports_both_early_change_modes_and_exact_tail() {
    let payload = b"ABABABABABABABAB postscript lzw decode test vector";

    // EarlyChange = 1 (TIFF size switch, PostScript default).
    let mut tiff_wire = LzwEncoder::with_tiff_size_switch(BitOrder::Msb, 8)
        .encode(payload)
        .expect("lzw tiff encode");
    tiff_wire.extend_from_slice(b"NEXT");

    let mut f_ec1 = FilterStream::new(
        SliceStream::new(&tiff_wire),
        Box::new(LzwDecodeFilter::new(true)),
    );
    assert_eq!(f_ec1.drain_to_vec(4096).expect("ec=1"), payload.as_slice());
    assert_eq!(f_ec1.into_inner().drain_to_vec(64).expect("tail1"), b"NEXT");

    // EarlyChange = 0 (standard LZW size switch).
    let mut std_wire = LzwEncoder::new(BitOrder::Msb, 8)
        .encode(payload)
        .expect("lzw std encode");
    std_wire.extend_from_slice(b"AFTER");

    let mut f_ec0 = FilterStream::new(
        SliceStream::new(&std_wire),
        Box::new(LzwDecodeFilter::new(false)),
    );
    assert_eq!(f_ec0.drain_to_vec(4096).expect("ec=0"), payload.as_slice());
    assert_eq!(
        f_ec0.into_inner().drain_to_vec(64).expect("tail0"),
        b"AFTER"
    );
}

#[test]
fn ccitt_group4_decode_unpacks_rows_and_unreads_trailing_postscript() {
    let mut wire = vec![0x80, 0x08, 0x00, 0x80];
    wire.extend_from_slice(b" grestore showpage");

    let params = CcittParams {
        k: -1,
        columns: 8,
        rows: 1,
        end_of_block: true,
        black_is_1: false,
        ..CcittParams::default()
    };
    let mut f = FilterStream::new(
        SliceStream::new(&wire),
        Box::new(CcittFaxDecodeFilter::new(params)),
    );
    let pixels = f.drain_to_vec(64).expect("ccitt g4");
    assert_eq!(pixels, vec![0xFF]);
    assert_eq!(
        f.into_inner().drain_to_vec(64).expect("tail"),
        b" grestore showpage"
    );
}

#[test]
fn dct_decode_frames_jpeg_with_exif_thumbnail_and_stuffed_entropy_bytes() {
    let mut jpeg = Vec::new();
    jpeg.extend_from_slice(&[0xFF, 0xD8]);
    let app1_payload = [0x45, 0x78, 0xFF, 0xD8, 0x11, 0xFF, 0xD9, 0x22];
    let app1_len = (app1_payload.len() + 2) as u16;
    jpeg.extend_from_slice(&[0xFF, 0xE1]);
    jpeg.extend_from_slice(&app1_len.to_be_bytes());
    jpeg.extend_from_slice(&app1_payload);
    jpeg.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 17, 8, 0, 2, 0, 3, 3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1,
    ]);
    jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 12, 3, 1, 0, 2, 0x11, 3, 0x11, 0, 63, 0]);
    jpeg.extend_from_slice(&[0x12, 0xFF, 0x00, 0xD9, 0xFF, 0xD0, 0x34, 0xFF, 0xFF, 0xD9]);

    let mut wire = jpeg.clone();
    wire.extend_from_slice(b"\nshowpage\n");

    let mut f = FilterStream::new(SliceStream::new(&wire), Box::new(DctDecodeFilter::new()));
    let samples = f.drain_to_vec(1024).expect("dct frame");
    assert_eq!(samples.len(), 2 * 3 * 3);
    assert_eq!(
        f.into_inner().drain_to_vec(64).expect("tail"),
        b"\nshowpage\n"
    );

    let mut raw_cursor = SliceStream::new(&wire);
    let raw = read_raw_jpeg_frame(&mut raw_cursor).expect("raw jpeg");
    assert_eq!(raw, jpeg);
    assert_eq!(raw_cursor.drain_to_vec(64).expect("tail2"), b"\nshowpage\n");
}

#[test]
fn predictor_reconstructs_png_paeth_and_tiff_differencing() {
    let png_filtered: Vec<u8> = vec![
        1, 10, 20, 30, 1, 2, 3, 4, 5, 6, // row 0 (Sub)
        2, 1, 1, 1, 2, 2, 2, 3, 3, 3, // row 1 (Up)
        4, 2, 3, 4, 5, 6, 7, 1, 2, 3, // row 2 (Paeth)
    ];
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&png_filtered).expect("zlib");
    let compressed = enc.finish().expect("finish");

    let pred = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 15,
            colors: 3,
            bits_per_component: 8,
            columns: 3,
        },
    )
    .expect("predictor wrap");
    let mut f = FilterStream::new(SliceStream::new(&compressed), pred);
    assert_eq!(
        f.drain_to_vec(256).expect("png decode"),
        vec![
            10, 20, 30, 11, 22, 33, 15, 27, 39, // row 0
            11, 21, 31, 13, 24, 35, 18, 30, 42, // row 1
            13, 24, 35, 18, 30, 42, 19, 32, 45, // row 2
        ]
    );

    let tiff8_raw = [10u8, 20, 5, 6, 250, 10];
    let mut enc8 = ZlibEncoder::new(Vec::new(), Compression::default());
    enc8.write_all(&tiff8_raw).expect("tiff8 write");
    let tiff8_wire = enc8.finish().expect("tiff8 finish");
    let tiff8_pred = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 2,
            colors: 2,
            bits_per_component: 8,
            columns: 3,
        },
    )
    .expect("tiff8 wrap");
    let mut f_tiff8 = FilterStream::new(SliceStream::new(&tiff8_wire), tiff8_pred);
    assert_eq!(
        f_tiff8.drain_to_vec(64).expect("tiff8 decode"),
        vec![10, 20, 15, 26, 9, 36]
    );

    let tiff16_raw = [0x01u8, 0x00, 0x00, 0x50, 0xFF, 0xFE];
    let mut enc16 = ZlibEncoder::new(Vec::new(), Compression::default());
    enc16.write_all(&tiff16_raw).expect("tiff16 write");
    let tiff16_wire = enc16.finish().expect("tiff16 finish");
    let tiff16_pred = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 2,
            colors: 1,
            bits_per_component: 16,
            columns: 3,
        },
    )
    .expect("tiff16 wrap");
    let mut f_tiff16 = FilterStream::new(SliceStream::new(&tiff16_wire), tiff16_pred);
    assert_eq!(
        f_tiff16.drain_to_vec(64).expect("tiff16 decode"),
        vec![0x01, 0x00, 0x01, 0x50, 0x01, 0x4E]
    );

    let mut enc1 = ZlibEncoder::new(Vec::new(), Compression::default());
    enc1.write_all(&[0xD3]).expect("tiff1 write");
    let tiff1_wire = enc1.finish().expect("tiff1 finish");
    let tiff1_pred = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 2,
            colors: 1,
            bits_per_component: 1,
            columns: 8,
        },
    )
    .expect("tiff1 wrap");
    let mut f_tiff1 = FilterStream::new(SliceStream::new(&tiff1_wire), tiff1_pred);
    assert_eq!(f_tiff1.drain_to_vec(64).expect("tiff1 decode"), vec![0x9D]);
}

#[test]
fn predictor_handles_truncated_subbyte_tiff_rows_and_tracks_retained_bytes() {
    let mut enc4 = ZlibEncoder::new(Vec::new(), Compression::default());
    enc4.write_all(&[0x23, 0x14]).expect("tiff4 write");
    let wire4 = enc4.finish().expect("tiff4 finish");
    let pred4 = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 2,
            colors: 1,
            bits_per_component: 4,
            columns: 6,
        },
    )
    .expect("tiff4 wrap");
    let mut f4 = FilterStream::new(SliceStream::new(&wire4), pred4);
    assert_eq!(
        f4.drain_to_vec(64).expect("partial 4-bpc"),
        vec![0x25, 0x6A]
    );

    let mut enc1 = ZlibEncoder::new(Vec::new(), Compression::default());
    enc1.write_all(&[0xD3]).expect("tiff1 partial write");
    let wire1 = enc1.finish().expect("tiff1 partial finish");
    let pred1 = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 2,
            colors: 1,
            bits_per_component: 1,
            columns: 16,
        },
    )
    .expect("tiff1 partial wrap");
    let mut f1 = FilterStream::new(SliceStream::new(&wire1), pred1);
    assert_eq!(f1.drain_to_vec(64).expect("partial 1-bpc"), vec![0x9D]);

    let mut table = StreamTable::new();
    table.set_max_live_bytes(1024);
    let src = table.try_open_memory(Vec::new(), false).expect("src");
    let big_pred = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 15,
            colors: 4,
            bits_per_component: 8,
            columns: 512,
        },
    )
    .expect("big predictor");
    assert_eq!(
        table.try_open_filter(src, big_pred, true, 4096),
        Err(StreamError::TableLimitExceeded)
    );
}

#[test]
fn decompression_bomb_is_aborted_at_output_limit() {
    let zeros = vec![0u8; 256 * 1024];
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&zeros).expect("write zeros");
    let bomb = enc.finish().expect("finish bomb");

    let mut f = FilterStream::new_with_limit(
        SliceStream::new(&bomb),
        Box::new(FlateDecodeFilter::new()),
        16 * 1024,
    );
    assert_eq!(
        f.drain_to_vec(1024 * 1024),
        Err(StreamError::OutputLimitExceeded { limit: 16 * 1024 })
    );
}

#[derive(Debug)]
struct RepeatingSource {
    prefix: Vec<u8>,
    prefix_pos: usize,
    repeat_byte: u8,
    remaining_repeats: usize,
    pos: u64,
}

impl ByteSource for RepeatingSource {
    fn next_byte(&mut self) -> Result<Option<u8>, StreamError> {
        if self.prefix_pos < self.prefix.len() {
            let b = self.prefix[self.prefix_pos];
            self.prefix_pos += 1;
            self.pos += 1;
            return Ok(Some(b));
        }
        if self.remaining_repeats > 0 {
            self.remaining_repeats -= 1;
            self.pos += 1;
            return Ok(Some(self.repeat_byte));
        }
        Ok(None)
    }

    fn peek_byte(&mut self) -> Result<Option<u8>, StreamError> {
        if self.prefix_pos < self.prefix.len() {
            Ok(Some(self.prefix[self.prefix_pos]))
        } else if self.remaining_repeats > 0 {
            Ok(Some(self.repeat_byte))
        } else {
            Ok(None)
        }
    }

    fn unread_byte(&mut self, _byte: u8) {}

    fn offset(&self) -> u64 {
        self.pos
    }
}

#[test]
fn dct_rejects_unbounded_ff_fill_loop_invalid_components_and_sample_bomb() {
    // 1. Unbounded 0xFF fill bytes after SOI must trip MAX_ENCODED_FILTER_INPUT without OOM.
    let ff_src = RepeatingSource {
        prefix: vec![0xFF, 0xD8],
        prefix_pos: 0,
        repeat_byte: 0xFF,
        remaining_repeats: 64 * 1024 * 1024 + 16,
        pos: 0,
    };
    let mut dct = FilterStream::new(ff_src, Box::new(DctDecodeFilter::new()));
    assert!(matches!(
        dct.drain_to_vec(1024),
        Err(StreamError::OutputLimitExceeded { .. })
    ));

    let mut raw_ff = RepeatingSource {
        prefix: vec![0xFF, 0xD8],
        prefix_pos: 0,
        repeat_byte: 0xFF,
        remaining_repeats: 64 * 1024 * 1024 + 16,
        pos: 0,
    };
    assert!(matches!(
        read_raw_jpeg_frame(&mut raw_ff),
        Err(StreamError::OutputLimitExceeded { .. })
    ));

    // 2. SOF with components == 0 is rejected.
    let bad_comp = [
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x08, 8, 0, 1, 0, 1, 0, 0xFF, 0xD9,
    ];
    let mut f_comp = FilterStream::new(
        SliceStream::new(&bad_comp),
        Box::new(DctDecodeFilter::new()),
    );
    assert!(matches!(
        f_comp.drain_to_vec(64),
        Err(StreamError::SyntaxError(_))
    ));

    // 3. 25-byte SOF declaring 65535 x 65535 x 255 samples (~1 TiB) is rejected upfront.
    let bomb_sof = [
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x08, 8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xD9,
    ];
    let mut f_bomb = FilterStream::new(
        SliceStream::new(&bomb_sof),
        Box::new(DctDecodeFilter::new()),
    );
    assert!(matches!(
        f_bomb.drain_to_vec(64),
        Err(StreamError::OutputLimitExceeded { .. })
    ));
}

#[test]
fn ccitt_rejects_excessive_columns_and_enforces_configured_limit() {
    let huge_cols = CcittParams {
        k: -1,
        columns: u32::MAX,
        rows: 1,
        ..CcittParams::default()
    };
    let mut f = FilterStream::new(
        SliceStream::new(&[0x80, 0x08, 0x00, 0x80]),
        Box::new(CcittFaxDecodeFilter::new(huge_cols)),
    );
    assert!(matches!(
        f.drain_to_vec(64),
        Err(StreamError::SyntaxError(_))
    ));

    // Explicit output cap stops a large all-white Group 4 expansion cleanly.
    let mut bomb = vec![0xFF; 512]; // 4096 Vertical(0) white lines!
    bomb.extend_from_slice(&[0x00, 0x10, 0x01]);
    let params = CcittParams {
        k: -1,
        columns: 1728,
        rows: 0,
        ..CcittParams::default()
    };
    let mut capped = FilterStream::new(
        SliceStream::new(&bomb),
        Box::new(CcittFaxDecodeFilter::new_with_limit(params, 1024)),
    );
    assert!(matches!(
        capped.drain_to_vec(4096),
        Err(StreamError::OutputLimitExceeded { limit: 1024 })
    ));
}

#[test]
fn lzw_large_payload_preserves_trailing_stream_and_flate_lzw_charge_live_bytes() {
    // >4096-byte payload tests multi-chunk draining across `weezl`'s 4096-byte scratch.
    let payload: Vec<u8> = (0..12_000usize).map(|i| ((i * 31) & 0xFF) as u8).collect();
    let mut wire = LzwEncoder::with_tiff_size_switch(BitOrder::Msb, 8)
        .encode(&payload)
        .expect("encode large lzw");
    wire.extend_from_slice(b"TRAILING_PS");

    let mut f = FilterStream::new(
        SliceStream::new(&wire),
        Box::new(LzwDecodeFilter::new(true)),
    );
    assert_eq!(f.drain_to_vec(65_536).expect("decode large lzw"), payload);
    assert_eq!(
        f.into_inner().drain_to_vec(64).expect("tail"),
        b"TRAILING_PS"
    );

    // Flate and LZW filters charge deterministic internal state against StreamTable live_bytes.
    let mut table = StreamTable::new();
    table.set_max_live_bytes(16 * 1024);
    let src = table.try_open_memory(b"x".to_vec(), true).expect("src");
    assert_eq!(
        table.try_open_filter(src, Box::new(FlateDecodeFilter::new()), false, 1024),
        Err(StreamError::TableLimitExceeded)
    );
    assert_eq!(
        table.try_open_filter(src, Box::new(LzwDecodeFilter::new(true)), false, 1024),
        Err(StreamError::TableLimitExceeded)
    );
}

#[test]
fn predictor_truncated_huge_row_does_not_overallocate_and_releases_on_eof() {
    // 1-byte truncated PNG & TIFF streams with huge declared row width (4 MiB).
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&[0, 42]).expect("1-byte png row");
    let wire_png = enc.finish().expect("finish png");
    let pred_png = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 15,
            colors: 4,
            bits_per_component: 8,
            columns: 1_000_000,
        },
    )
    .expect("png wrap");
    let mut f_png = FilterStream::new(SliceStream::new(&wire_png), pred_png);
    assert_eq!(f_png.drain_to_vec(64).expect("partial png"), vec![42]);

    let mut enc2 = ZlibEncoder::new(Vec::new(), Compression::default());
    enc2.write_all(&[99]).expect("1-byte tiff row");
    let wire_tiff = enc2.finish().expect("finish tiff");
    let pred_tiff = wrap_with_predictor(
        Box::new(FlateDecodeFilter::new()),
        PredictorParams {
            predictor: 2,
            colors: 4,
            bits_per_component: 8,
            columns: 1_000_000,
        },
    )
    .expect("tiff wrap");
    let mut f_tiff = FilterStream::new(SliceStream::new(&wire_tiff), pred_tiff);
    assert_eq!(f_tiff.drain_to_vec(64).expect("partial tiff"), vec![99]);
}
