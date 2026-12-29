# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.1] - 2026-12-29

### Added

- The archives contain the licences of the libraries in the program
  ([#27](https://github.com/maximilianfeix/drillcore/issues/27))

### Changed

- The Linux files use the allocator mimalloc. They are faster, most of all with many files and threads, and need more
  memory ([#22](https://github.com/maximilianfeix/drillcore/issues/22))

### Fixed

- A hard link to a file that the same layer deleted no longer counts as visible. As in a container, it deletes its own
  path too ([#16](https://github.com/maximilianfeix/drillcore/issues/16))

Known problem: content that a layer deletes counts as deleted even if the layer adds the directory again, but Docker
shows it ([#29](https://github.com/maximilianfeix/drillcore/issues/29)).

## [0.1.0] - 2026-12-29

First release.

- Terminal interface with a list of layers and a file tree with folder sizes. Views for the image up to a layer,
  the changes of a layer, and the files that ship although a later layer deleted or replaced them
- `report` lists layers and wasted space, as text or JSON, and can fail in CI with `--max-wasted` and `--min-efficiency`
- `ls`, `cat` and `extract` work on any layer, including deleted files
- Reads images from Docker, Podman and nerdctl, archives from `docker save`, OCI archives and OCI layout directories,
  with uncompressed, gzip or zstd layers

Known problem: a hard link to a file that the same layer deletes counts as visible
([#16](https://github.com/maximilianfeix/drillcore/issues/16)).
