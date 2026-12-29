# Contributing

Bug reports with an image that shows the problem are the most useful contribution. For a new feature, please open an
issue first, so that nobody writes code that does not fit.

## Setup

Install Rust with [rustup](https://rustup.rs). The right version is chosen by `rust-toolchain.toml`. No C compiler or
other library is needed, except for the linker that your Rust toolchain uses. Builds for musl need a C compiler for musl,
for example from the package `musl-tools`.

```sh
cargo run -- report image.tar
cargo test
cargo test -- --ignored        # needs a running docker
cargo clippy --all-targets -- -D warnings
cargo fmt
```

After a change to the code that reads archives, let the fuzzer run for a few minutes. It needs Linux and nightly Rust:

```sh
cargo install cargo-fuzz
cargo +nightly fuzz run open -- -max_len=16384 -rss_limit_mb=4096
```

## Where things are

| File | Content |
| --- | --- |
| `src/tarball.rs` | Tar reader |
| `src/decode.rs` | gzip and zstd |
| `src/archive.rs` | Finds the image and its layers in an archive |
| `src/model.rs` | Which layer added, replaced or deleted what |
| `src/commands.rs`, `src/extract.rs` | `report`, `ls`, `cat`, `extract` |
| `src/browser.rs`, `src/tui.rs` | State and drawing of the interface |
| `src/engine.rs` | Docker, Podman, nerdctl |
| `src/cleanup.rs` | What happens on Ctrl-C |

Reasons for larger decisions are in [docs/adr](docs/adr), names and colours in [docs/brand.md](docs/brand.md).
[SECURITY.md](SECURITY.md) lists what the code has to withstand; a change must not weaken it.

## Pull requests

- One topic per pull request, linked to its issue
- A test that fails without the change
- A title such as `fix(extract): keep the mode of files`, because it becomes the commit message
- For claims about speed, numbers from `bench/run.sh` or a similar script

By contributing you agree that your work is licensed under MIT and Apache-2.0, like the rest of the project.
