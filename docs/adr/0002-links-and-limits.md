# 2. Links inside layers, and limits

Accepted, 2026-12-29.

- **Paths are followed through symbolic links of the same layer.** The image specification does not mention this, but
  containerd does it when it unpacks a layer. An image could otherwise replace a file through a link, and drillcore
  would show the old one as visible.
- **Links of lower layers are not followed.** With overlayfs, containerd unpacks each layer into an empty directory, so
  an entry below such a link creates a directory that replaces the link.
- **A hard link to a file that the same layer deleted is a whiteout.** With overlayfs a deleted file is a special file,
  and the link becomes its second name. Docker refuses hard links to files that are not in the same layer. drillcore
  opens such images, and their content counts as unknown if it was deleted before.
- **A limit that is reached is an error.** Continuing with a guess is a way to hide files: a hostile layer could use up
  the limit first. The price is that such an image cannot be opened at all.
