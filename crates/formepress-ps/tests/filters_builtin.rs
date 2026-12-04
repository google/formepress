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

//! Integration tests for [`formepress_ps::filters_builtin`].

use formepress_ps::filters_builtin::{
    Ascii85DecodeFilter, AsciiHexDecodeFilter, EexecDecodeFilter, RunLengthDecodeFilter,
    SubFileDecodeFilter,
};
use formepress_ps::stream_cursor::{
    ByteSource, FilterStream, SliceStream, StreamError, is_ps_whitespace,
};

fn encrypt_eexec(seed: [u8; 4], plaintext: &[u8]) -> Vec<u8> {
    let mut r: u16 = 55665;
    let c1: u16 = 52845;
    let c2: u16 = 22719;
    let mut out = Vec::with_capacity(4 + plaintext.len());
    for &p in seed.iter().chain(plaintext.iter()) {
        let cipher = p ^ ((r >> 8) as u8);
        r = r
            .wrapping_add(u16::from(cipher))
            .wrapping_mul(c1)
            .wrapping_add(c2);
        out.push(cipher);
    }
    out
}

/// Computes the 4-byte random seed whose `eexec` encryption yields `prefix` as
/// its first 4 ciphertext bytes.
fn seed_for_cipher_prefix(prefix: [u8; 4]) -> [u8; 4] {
    let mut r: u16 = 55665;
    let c1: u16 = 52845;
    let c2: u16 = 22719;
    let mut seed = [0u8; 4];
    for (dst, &cipher) in seed.iter_mut().zip(prefix.iter()) {
        *dst = cipher ^ ((r >> 8) as u8);
        r = r
            .wrapping_add(u16::from(cipher))
            .wrapping_mul(c1)
            .wrapping_add(c2);
    }
    seed
}

#[test]
fn ascii_hex_decode_handles_odd_nibble_and_preserves_trailing_stream() {
    let src = SliceStream::new(b"48 65\n6C 6c 6F 5>showpage");
    let mut f = FilterStream::new(src, Box::new(AsciiHexDecodeFilter::new()));
    let decoded = f.drain_to_vec(1024).expect("hex decode");
    assert_eq!(decoded, b"Hello\x50");

    let mut inner = f.into_inner();
    let tail = inner.drain_to_vec(1024).expect("tail after >");
    assert_eq!(tail, b"showpage");
}

#[test]
fn ascii85_decode_handles_rfc_vector_z_shorthand_and_tail_cursor() {
    // Classic Adobe/RFC test vector: "Man is distinguished" -> 9jqo^BlbD-BleB1DJ+*+F(f,q
    let input = b"9jqo^BlbD-BleB1DJ+*+F(f,q~>restore";
    let mut f = FilterStream::new(
        SliceStream::new(input),
        Box::new(Ascii85DecodeFilter::new()),
    );
    let out = f.drain_to_vec(1024).expect("ascii85 decode");
    assert_eq!(out, b"Man is distinguished");
    assert_eq!(f.into_inner().drain_to_vec(64).expect("tail"), b"restore");

    // 'z' shorthand + 2-char partial tail ("A" -> "5l").
    let mut f2 = FilterStream::new(
        SliceStream::new(b"z 5l ~>X"),
        Box::new(Ascii85DecodeFilter::new()),
    );
    assert_eq!(f2.drain_to_vec(64).expect("z + partial"), b"\0\0\0\0A");
    assert_eq!(f2.into_inner().drain_to_vec(64).expect("tail2"), b"X");

    // 'z' inside a partial tuple is invalid per PLRM.
    let mut bad = FilterStream::new(
        SliceStream::new(b"9z~>"),
        Box::new(Ascii85DecodeFilter::new()),
    );
    assert!(matches!(
        bad.drain_to_vec(64),
        Err(StreamError::SyntaxError(_))
    ));
}

#[test]
fn run_length_decode_expands_literals_repeats_stops_at_eod_and_enforces_quota() {
    // [2, 'A', 'B', 'C'] -> "ABC", [253, 'Z'] -> 257-253 = 4 'Z's, [128] -> EOD, then "TAIL".
    let encoded = b"\x02ABC\xfdZ\x80TAIL";
    let mut f = FilterStream::new(
        SliceStream::new(encoded),
        Box::new(RunLengthDecodeFilter::new()),
    );
    assert_eq!(f.drain_to_vec(64).expect("rle"), b"ABCZZZZ");
    assert_eq!(f.into_inner().drain_to_vec(64).expect("tail"), b"TAIL");

    // 100 'A's via RunLength repeat byte 157 (257 - 157 = 100).
    let bomb = b"\x9dA\x80";
    let mut capped = FilterStream::new_with_limit(
        SliceStream::new(bomb),
        Box::new(RunLengthDecodeFilter::new()),
        32,
    );
    assert_eq!(
        capped.drain_to_vec(1024),
        Err(StreamError::OutputLimitExceeded { limit: 32 })
    );
    assert_eq!(capped.next_byte(), Ok(None));
}

#[test]
fn subfile_decode_supports_byte_count_counted_eod_and_kmp_linear_matching() {
    // Byte-count mode (empty EODString, EODCount = 5).
    let mut counted = FilterStream::new(
        SliceStream::new(b"12345rest"),
        Box::new(SubFileDecodeFilter::new(5, Vec::new())),
    );
    assert_eq!(counted.drain_to_vec(64).expect("5 bytes"), b"12345");
    assert_eq!(
        counted.into_inner().drain_to_vec(64).expect("tail"),
        b"rest"
    );

    // EODCount = 0: consume 1st `*EOD*`, omit it from output, stop immediately.
    let mut zero = FilterStream::new(
        SliceStream::new(b"chunk1*EOD*after"),
        Box::new(SubFileDecodeFilter::new(0, b"*EOD*".to_vec())),
    );
    assert_eq!(zero.drain_to_vec(64).expect("eod_count 0"), b"chunk1");
    assert_eq!(zero.into_inner().drain_to_vec(64).expect("tail0"), b"after");

    // EODCount = 1 (PLRM Table 3.23): pass up to AND INCLUDING the 1st `%%EOF`,
    // stopping before trailing outer PostScript tokens.
    let mut eps = FilterStream::new(
        SliceStream::new(b"%!PS-Adobe-3.0 EPSF-3.0\nshowpage\n%%EOF\nrestore"),
        Box::new(SubFileDecodeFilter::new(1, b"%%EOF".to_vec())),
    );
    assert_eq!(
        eps.drain_to_vec(128).expect("eod_count 1"),
        b"%!PS-Adobe-3.0 EPSF-3.0\nshowpage\n%%EOF"
    );
    assert_eq!(
        eps.into_inner().drain_to_vec(64).expect("tail1"),
        b"\nrestore"
    );

    // EODCount = 2: pass up to and including the 2nd `*EOD*`.
    let mut two = FilterStream::new(
        SliceStream::new(b"a*EOD*b*EOD*after"),
        Box::new(SubFileDecodeFilter::new(2, b"*EOD*".to_vec())),
    );
    assert_eq!(two.drain_to_vec(64).expect("eod_count 2"), b"a*EOD*b*EOD*");
    assert_eq!(two.into_inner().drain_to_vec(64).expect("tail2"), b"after");

    // Overlapping KMP prefix patterns (`"AAAB"` on `"AAAAAB"`, `"ABAC"` on `"ABABAC"`).
    let mut overlap1 = FilterStream::new(
        SliceStream::new(b"AAAAAB!"),
        Box::new(SubFileDecodeFilter::new(0, b"AAAB".to_vec())),
    );
    assert_eq!(overlap1.drain_to_vec(64).expect("kmp AAAB"), b"AA");
    assert_eq!(
        overlap1.into_inner().drain_to_vec(64).expect("kmp tail1"),
        b"!"
    );

    let mut overlap2 = FilterStream::new(
        SliceStream::new(b"ABABAC!"),
        Box::new(SubFileDecodeFilter::new(0, b"ABAC".to_vec())),
    );
    assert_eq!(overlap2.drain_to_vec(64).expect("kmp ABAC"), b"AB");
    assert_eq!(
        overlap2.into_inner().drain_to_vec(64).expect("kmp tail2"),
        b"!"
    );

    // Adversarial worst-case input: 65,535-byte `"AAA...AAB"` pattern against
    // 200,000 `'A'` bytes finishes instantaneously in O(N + M) time.
    let mut adv_pat = vec![b'A'; 65_534];
    adv_pat.push(b'B');
    let mut adv_src = vec![b'A'; 200_000];
    adv_src.push(b'B');
    adv_src.extend_from_slice(b"OK");
    let mut adv = FilterStream::new(
        SliceStream::new(&adv_src),
        Box::new(SubFileDecodeFilter::new(0, adv_pat)),
    );
    let adv_out = adv.drain_to_vec(300_000).expect("adversarial KMP");
    assert_eq!(adv_out.len(), 200_000 - 65_534);
    assert_eq!(adv.into_inner().drain_to_vec(16).expect("adv tail"), b"OK");
}

#[test]
fn eexec_decode_decrypts_both_hex_and_binary_type1_streams() {
    let secret_ps = b"dup /Private 8 dict dup begin\n/RD {string currentfile exch readstring pop} def\nmark currentfile closefile\n";
    let cipher = encrypt_eexec([0x11, 0x22, 0x33, 0x44], secret_ps);
    assert!(
        cipher[..4]
            .iter()
            .any(|b| !b.is_ascii_hexdigit() && !is_ps_whitespace(*b))
    );

    // 1. Binary eexec mode.
    let mut bin_filter = FilterStream::new(
        SliceStream::new(&cipher),
        Box::new(EexecDecodeFilter::new()),
    );
    let plain_bin = bin_filter.drain_to_vec(4096).expect("binary eexec");
    assert_eq!(plain_bin, secret_ps.as_slice());

    // 2. ASCII hex eexec mode with leading newline + trailing `cleartomark`.
    let mut hex_stream = Vec::from(b"\n  ".as_slice());
    for (i, &b) in cipher.iter().enumerate() {
        hex_stream.extend_from_slice(format!("{b:02X}").as_bytes());
        if i % 16 == 15 {
            hex_stream.push(b'\n');
        }
    }
    hex_stream.extend_from_slice(b"\ncleartomark\n");

    let mut hex_filter = FilterStream::new(
        SliceStream::new(&hex_stream),
        Box::new(EexecDecodeFilter::new()),
    );
    let plain_hex = hex_filter.drain_to_vec(4096).expect("hex eexec");
    assert_eq!(plain_hex, secret_ps.as_slice());
    let remaining = hex_filter
        .into_inner()
        .drain_to_vec(64)
        .expect("outer tail");
    assert_eq!(remaining, b"cleartomark\n");

    // 3. Binary eexec preceded by leading whitespace (` \t\r\n`) whose first cipher byte is NUL
    //    (`0x00`) followed by hex letters (Type 1 §7.2 Rule 1 only forbids `' '`, `'\t'`, `'\r'`,
    //    `'\n'` at byte 0, NOT `0x00`).
    let nul_seed = seed_for_cipher_prefix(*b"\0ABC");
    let mut nul_bin = b" \t\r\n".to_vec();
    nul_bin.extend_from_slice(&encrypt_eexec(nul_seed, secret_ps));
    let mut nul_filter = FilterStream::new(
        SliceStream::new(&nul_bin),
        Box::new(EexecDecodeFilter::new()),
    );
    assert_eq!(
        nul_filter.drain_to_vec(4096).expect("nul binary eexec"),
        secret_ps.as_slice()
    );

    // 4. Binary eexec preceded by `\r\n` where byte 0 is hex (`'A'`) and byte 1 is raw space
    //    (`0x20`) — must preserve `0x20` as ciphertext byte 1.
    let sp_seed = seed_for_cipher_prefix(*b"A BC");
    let mut sp_bin = b"\r\n".to_vec();
    sp_bin.extend_from_slice(&encrypt_eexec(sp_seed, secret_ps));
    let mut sp_filter = FilterStream::new(
        SliceStream::new(&sp_bin),
        Box::new(EexecDecodeFilter::new()),
    );
    assert_eq!(
        sp_filter.drain_to_vec(4096).expect("space binary eexec"),
        secret_ps.as_slice()
    );

    // 5. Hex eexec ending with an odd hex digit followed by whitespace and an
    //    outer token must NOT fuse the odd nibble onto the trailing token.
    let mut odd_hex = Vec::new();
    for &b in &cipher {
        odd_hex.extend_from_slice(format!("{b:02X}").as_bytes());
    }
    odd_hex.extend_from_slice(b"A\nshowpage");
    let mut odd_filter = FilterStream::new(
        SliceStream::new(&odd_hex),
        Box::new(EexecDecodeFilter::new()),
    );
    let odd_plain = odd_filter.drain_to_vec(4096).expect("odd nibble hex eexec");
    assert_eq!(&odd_plain[..secret_ps.len()], secret_ps.as_slice());
    assert_eq!(odd_plain.len(), secret_ps.len() + 1);
    assert_eq!(
        odd_filter
            .into_inner()
            .drain_to_vec(64)
            .expect("outer tail intact"),
        b"showpage"
    );

    // 6. Empty and <4-byte eexec streams terminate cleanly without panicking.
    for short in [b"".as_slice(), b"   ", b"AB", b"123"] {
        let mut f = FilterStream::new(SliceStream::new(short), Box::new(EexecDecodeFilter::new()));
        assert_eq!(f.drain_to_vec(64).expect("short eexec"), b"");
    }
}

#[test]
fn builtin_filters_reject_malformed_and_edge_case_inputs_deterministically() {
    use formepress_ps::stream_cursor::StreamFilter;

    // ASCII85 u32 overflow (`s8W-"` = 2^32, `uuuuu` > u32::MAX), single trailing digit, malformed `~`.
    for bad_input in [
        b"s8W-\"~>".as_slice(),
        b"uuuuu~>",
        b"a~>",
        b"~x",
        b"~",
        b"9jqo^!",
    ] {
        let mut f = FilterStream::new(
            SliceStream::new(bad_input),
            Box::new(Ascii85DecodeFilter::new()),
        );
        assert!(matches!(
            f.drain_to_vec(64),
            Err(StreamError::SyntaxError(_))
        ));
    }

    // ASCIIHex invalid digit and raw EOF without `>`.
    let mut bad_hex = FilterStream::new(
        SliceStream::new(b"48 6G>"),
        Box::new(AsciiHexDecodeFilter::new()),
    );
    assert!(matches!(
        bad_hex.drain_to_vec(64),
        Err(StreamError::SyntaxError(_))
    ));
    let mut eof_hex = FilterStream::new(
        SliceStream::new(b"48 69"),
        Box::new(AsciiHexDecodeFilter::new()),
    );
    assert_eq!(eof_hex.drain_to_vec(64).expect("raw eof hex"), b"Hi");

    // RunLengthDecode truncated literal packet and truncated repeat packet at EOF.
    let mut trunc_lit = FilterStream::new(
        SliceStream::new(b"\x05AB"),
        Box::new(RunLengthDecodeFilter::new()),
    );
    assert_eq!(trunc_lit.drain_to_vec(64).expect("trunc lit"), b"AB");
    let mut trunc_rep = FilterStream::new(
        SliceStream::new(b"\xfd"),
        Box::new(RunLengthDecodeFilter::new()),
    );
    assert_eq!(trunc_rep.drain_to_vec(64).expect("trunc rep"), b"");

    // SubFileDecode EOF mid-partial-match flushes held prefix; empty pattern passes all.
    let mut partial_eof = FilterStream::new(
        SliceStream::new(b"hi%%EO"),
        Box::new(SubFileDecodeFilter::new(0, b"%%EOF".to_vec())),
    );
    assert_eq!(
        partial_eof.drain_to_vec(64).expect("partial eof"),
        b"hi%%EO"
    );
    let mut pass_all = FilterStream::new(
        SliceStream::new(b"pass-through"),
        Box::new(SubFileDecodeFilter::new(0, Vec::new())),
    );
    assert_eq!(
        pass_all.drain_to_vec(64).expect("pass all"),
        b"pass-through"
    );

    // Deterministic retained_bytes independent of Vec capacity or pointer width.
    let mut over_cap = Vec::with_capacity(1024);
    over_cap.extend_from_slice(&[b'A'; 16]);
    let sub = SubFileDecodeFilter::new(0, over_cap);
    assert_eq!(sub.retained_bytes(), 16 + 16 * 8);
}
