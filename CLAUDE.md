# Notes for coding agents

Read [CONTRIBUTING.md](CONTRIBUTING.md) for the layout of the code and the commands, and [SECURITY.md](SECURITY.md) for
what the code has to withstand.

- Everything read from an image is hostile: names, sizes, links, contents. Text from an image goes through `text.rs`
  before it is printed. Sizes are added with `saturating_add`.
- `tarball.rs` must list the same files as Go's `archive/tar`. If they differ, an image can hide files.
- `model.rs` has a slow reference implementation in its tests. Change the rules there first.
- Work must stay linear in the number of entries. Images have hundreds of thousands of files, and hostile ones are
  built to trigger the worst case.
- Do not write numbers about speed that were not measured with `bench/run.sh`.
- Before a commit: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
