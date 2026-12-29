<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
  <img src="assets/logo-light.svg" alt="drillcore" width="390">
</picture>

See what a container image really contains: which layer made it large, and which deleted files it still carries.

![drillcore opens an image, lists the buried files, and shows a deleted .env file](docs/demo/demo.gif)

`RUN rm .env` does not remove a file from an image. It only hides it: the file stays in the earlier layer, takes up
space, and anyone who pulls the image can read it. drillcore calls such files *buried*. It lists them for the whole
image, shows their content, and copies them out.

## Install

Download the archive for your system from the [latest release](https://github.com/maximilianfeix/drillcore/releases/latest),
unpack it, and put `drillcore` in a directory on your `PATH`. It is a single file without dependencies.

The files are not signed by Apple or Microsoft. If macOS refuses to start drillcore, run
`xattr -d com.apple.quarantine drillcore`. Windows may show a warning at the first start.

With [Rust](https://rustup.rs) 1.90 or newer you can build it yourself:

```sh
cargo install --locked --git https://github.com/maximilianfeix/drillcore --tag v0.1.1 drillcore
```

| System | x86-64 | ARM64 |
| --- | --- | --- |
| Linux (any distribution) | yes | yes |
| macOS | yes | yes |
| Windows | yes | yes |

The tests run on all six before a release. To check that a download was built by this repository:
`gh attestation verify FILE --repo maximilianfeix/drillcore`.

## Use

```sh
drillcore nginx:latest              # image from Docker, Podman or nerdctl
drillcore image.tar                 # archive from `docker save`, or an OCI archive
drillcore ./layout                  # OCI layout directory
```

The upper list shows the layers, the lower one files. `1` shows the image up to the selected layer, `2` what that layer
changed, and `3` everything buried. `Tab` changes the list, `Enter` opens a directory or file, `/` filters, `s` sorts by
size or name, `x` extracts, and `?` lists all keys.

![The first screen: a list of layers with their size and waste, and the files of the image by size](docs/demo/image.png)

Everything also works without the interface:

```sh
drillcore report image.tar                                  # layers, waste, largest buried files
drillcore ls image.tar --buried                             # all buried files
drillcore cat image.tar /srv/shop/.env --layer 4            # a file as it was in layer 4
drillcore extract image.tar /app --layer 3 -o out           # a directory from layer 3
```

### In CI

```sh
drillcore report myapp:latest --max-wasted 20MB --min-efficiency 95
```

The exit code is 1 if a limit is exceeded and 2 if something went wrong. `--json` prints the report for other programs.

*Wasted* is the size of all buried files, except those whose content is still visible through a hard link.
*Efficiency* is the share of the bytes in all layers that is not wasted. Other tools define it differently, so their
limits cannot be copied over.

## Comparison

[dive](https://github.com/wagoodman/dive) made this kind of tool popular, and [LayerX](https://github.com/deveshctl/layerx)
is a newer one with many features. This table compares released versions, as of December 2026.

| | drillcore 0.1.1 | dive 0.13.1 | LayerX 1.7.0 |
| --- | --- | --- | --- |
| Changes per layer, waste, limits for CI, JSON | yes | yes | yes |
| Read a file | yes | no | yes |
| Copy out | files and directories | files and directories | single files |
| Buried files of the whole image | tree, files can be opened | list, without files deleted with their directory | list, leads to the layer |
| `ls`, `cat`, `extract` for scripts | yes | no | no |
| Compare two images | [planned](https://github.com/maximilianfeix/drillcore/issues/10) | no | yes |
| Build and inspect in one step | no | yes | yes |
| Themes, configuration file | no | configuration | yes |

### Speed

Time to read an archive, list the files of every layer and calculate the waste, as the mean of 10 runs (LayerX: 5), and
peak memory:

| | Synthetic image, 4.9 GB, 400,000 files | `golang:1.27.5-trixie`, 0.3 GB |
| --- | --- | --- |
| drillcore, 20 threads | 0.90 s, 244 MB | 0.47 s, 49 MB |
| drillcore, 4 threads | 1.39 s, 235 MB | 0.58 s, 47 MB |
| drillcore, 1 thread | 3.65 s, 227 MB | 1.49 s, 29 MB |
| dive | 5.05 s, 406 MB | 3.01 s, 64 MB |
| LayerX, first time | 8.76 s, 1525 MB | 2.70 s, 123 MB |
| LayerX, image opened before | 4.16 s, 1515 MB | **0.26 s**, 116 MB |

LayerX keeps its results, so it is faster than drillcore when you open a small image again. dive finds only 7 MB of waste
in the synthetic image instead of 606 MB, because it does not count files that were deleted with their directory.

Measured with the same kind of file as in the releases, on an Intel Core Ultra 7 265K in Linux under WSL 2, with the
archives already in memory. Reading them from a disk was not measured. [`bench/`](bench) has the scripts and
[raw results](bench/results), and `sh bench/run.sh` repeats everything.

## Limits

- An image in an engine has to be exported with `docker save` first. For large images this takes longer than everything
  drillcore does. Reading an archive avoids it.
- Tried with Docker 29.4, Podman 6.2 and nerdctl 2.4. With nerdctl use the name of an image, its ID does not work.
- Symbolic links are skipped when you extract, because an image could use them to write outside the destination.
- `extract` does not restore owners, setuid bits or the modes of directories. On Windows, files with names that Windows
  does not allow are reported and left out.
- The content of sparse files cannot be read, only their size.
- Images are not pulled from a registry. Use `docker pull` or `skopeo copy` first.
- If a layer deletes a directory and adds it again, Docker shows the old content of the directory, but drillcore lists it
  as buried ([#29](https://github.com/maximilianfeix/drillcore/issues/29)).
- drillcore finds files, it does not judge them. For known kinds of secrets use a scanner as well.

## Project

Planned next: [comparing two images](https://github.com/maximilianfeix/drillcore/issues/10). Other ideas and problems are
welcome as [issues](https://github.com/maximilianfeix/drillcore/issues). [CONTRIBUTING.md](CONTRIBUTING.md) explains the
code, [SECURITY.md](SECURITY.md) what it defends against, and [CHANGELOG.md](CHANGELOG.md) what changed.

AI agents wrote most of the code, tests and documentation, directed by the maintainer. Other AI agents reviewed the
changes to the program. No person has reviewed all of it, so judge it by its tests and [benchmarks](bench) and report what
is wrong.

Licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), as you prefer. The lettering of the logo is based on
[JetBrains Mono](https://github.com/JetBrains/JetBrainsMono).
