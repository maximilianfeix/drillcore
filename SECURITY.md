# Security

## Reporting a problem

Please use [private vulnerability reporting](https://github.com/maximilianfeix/drillcore/security/advisories/new)
instead of a public issue. Only the latest release gets fixes.

## What drillcore defends against

Images come from strangers, so every byte of an archive is treated as hostile.

| Attack | Defence |
| --- | --- |
| Memory corruption | No `unsafe` code in drillcore. Decompression is written in Rust too. |
| Archives that hide files from inspection | Own tar reader that follows Go's `archive/tar`, which container engines use |
| Damaged or cut layers | An error that names the layer. gzip and zstd checksums are verified |
| Huge names, file lists or indexes | Fixed limits: 1 MiB per attribute, 4096 bytes per path, 4 GiB for all file lists, 1000 manifests |
| Archives that expand without end | A compressed archive may expand to 8 GiB or 200 times its size, whichever is larger |
| Symbolic links in circles, or that lead through millions of directories | Fixed limits, and an error instead of a guess |
| File names or contents with terminal control codes | Escaped before they reach a terminal. `cat` writes raw bytes only into files and pipes |
| Extraction outside the destination | `..` is resolved inside the image. Symbolic links are neither created nor followed |
| Links in a layout directory | Files outside the layout are not opened |
| Image names that look like options | Refused |

## What it does not do

- The Linux files use the allocator [mimalloc](https://github.com/microsoft/mimalloc), which is written in C, without its
  optional hardening against memory errors.
- It does not verify signatures, or that layers match their digests. A file on disk is taken as it is.
- It does not run anything from an image, but it does run `docker`, `podman` or `nerdctl` if you give it an image name.
- Extraction assumes that no other program changes the destination at the same time.
- A hostile image can still use several GiB of memory and disk space. Limit both if you inspect such images in a service.
- A small layer can hold huge files that compress well. Reading them takes time, and `extract` writes them to disk in
  full. Ctrl-C stops both.

Images from an engine and unpacked archives are stored in temporary files that the system removes when drillcore ends for
any reason. Only you can read them. On Windows the rights of the temporary directory decide that, and nobody can change
the files. If drillcore is killed instead of stopped, an incomplete extracted file can stay in the destination, and an
engine finishes its export before the temporary file goes away.

## How it is tested

- Property tests compare the tar reader with another one, and the layer rules with a slow reference implementation
- `fuzz/` opens damaged and hostile archives, see [CONTRIBUTING.md](CONTRIBUTING.md)
- `cargo deny` checks dependencies for known vulnerabilities on every change and once a week
