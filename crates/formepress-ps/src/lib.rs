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

//! Memory-safe PostScript stream cursors, container unwrapping, and Adobe
//! Document Structuring Conventions (DSC 3.0) parsing foundations.
//!
//! # Modules
//!
//! - [`container`]: Unwraps HP `@PJL` / UEL envelopes, `Ctrl-D` job framing,
//!   DOS Binary EPSF headers (Adobe Tech Note #5002), raw `%PDF-` pass-through
//!   inputs, and trailing garbage past top-level `%%EOF`.
//! - [`dsc`]: Parses DSC 3.0 header, page, defaults, and `(atend)` trailer
//!   comments while respecting nested documents, resources, and counted data
//!   sections.
//! - [`stream_cursor`]: Provides the single-byte-accurate [`stream_cursor::ByteSource`]
//!   cursor trait and step-wise [`stream_cursor::FilterStream`] wrapper without
//!   lookahead past token or end-of-data boundaries.
//! - [`filters_builtin`]: Built-in PLRM §3.13.3 decoding filters (`/ASCIIHexDecode`,
//!   `/ASCII85Decode`, `/RunLengthDecode`, `/SubFileDecode`) and Type 1 `eexec`
//!   decryption.
//! - [`stream`]: Arena-indexed generation-checked [`stream::StreamTable`] and
//!   unified stream/filter facade.
//! - [`filters_compress`]: Pure-Rust `/FlateDecode`, `/LZWDecode`,
//!   `/CCITTFaxDecode`, `/DCTDecode`, and TIFF/PNG `/Predictor` filters.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod container;
pub mod dsc;
pub mod filters_builtin;
pub mod filters_compress;
pub mod stream;
pub mod stream_cursor;
