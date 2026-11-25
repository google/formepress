# formepress

**Memory-Safe PostScript & PDF Foundations in Rust**

`formepress` is a clean-room, `#![forbid(unsafe_code)]` Rust workspace for parsing, inspecting, interpreting, and distilling PostScript (Level 3 / EPS) and Page Description Language (PDL) streams into PDF.

## Overview

The workspace is organized into two crates:

- **`formepress-ps`**: Pure-Rust PostScript foundations, including single-byte-accurate stream cursors and step-wise filter transducers (`stream_cursor`), print-job container unwrapping for HP `@PJL` / UEL, `Ctrl-D`, and DOS Binary EPSF headers (`container`), and two-pass Adobe Document Structuring Conventions (DSC 3.0) metadata and page-geometry parsing (`dsc`), expanding incrementally to the full PostScript Level 3 virtual machine and `PsDevice` trait.
- **`formepress-ps2pdf`**: Pure-Rust PostScript-to-PDF preparation and distillation built on `formepress-ps`, providing container/PDF-passthrough classification, DSC-resolved page media geometry, and PDF output generation.

All crates enforce `#![forbid(unsafe_code)]` and deterministic execution across architectures (`x86_64`, `aarch64`, `wasm32`) without external C/C++ dependencies.

## Name Origin

In traditional letterpress printing, a **forme** is the locked-up frame of composed type, glyphs, rules, and page geometry ready to be placed on the **press** to make an impression. `formepress` bridges dynamic PostScript page composition and static PDF page output.

## Quick Start

```sh
cargo test --workspace
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines and Contributor License Agreement details.

## Security

To report a security issue, see [SECURITY.md](SECURITY.md).

Eligibility for the [Google Open Source Software Vulnerability Rewards Program](https://bughunters.google.com/open-source-security) is determined by the [Google Open Source Software Vulnerability Reward Program Rules](https://bughunters.google.com/about/rules/open-source/google-open-source-software-vulnerability-reward-program-rules).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

## Disclaimer

This is not an officially supported Google product.
