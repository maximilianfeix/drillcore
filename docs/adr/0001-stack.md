# 1. Stack

Accepted, 2026-12-29.

- **One package with a library and a binary.** The code is small; more crates would add ceremony, not boundaries.
- **Pure Rust decompression** (`zlib-rs` through `flate2`, `ruzstd`). Layers are untrusted input, and no C compiler is
  needed, except for musl builds because of their allocator. The price is slower zstd than the C library.
- **Threads, not async.** The work is CPU-bound decompression, one task per layer. `rayon` fits; there is no network code.
- **Engines through their command line** (`docker save`). It follows the user's contexts, credentials and rootless setups
  without a client library. The price is one full export per live image.
- **ratatui with crossterm** for the terminal interface, because it runs on Windows, macOS and Linux.
- **mimalloc in the musl builds**, which are the Linux files of the releases. The allocator of musl is slow with many
  threads. The price is C code, and more memory. Its hardening is off: it would limit the damage of memory errors, and
  the code that reads images is safe Rust.
- **An own tar reader** (`src/tarball.rs`). The `tar` crate reads names of any length into memory and trusts sizes on
  entries that have no content, so an image could hide files from it. The crate stays in the tests, as a second opinion.
