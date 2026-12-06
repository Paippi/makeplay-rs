# 0006. Running plans and detecting changes

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

`willplay run` carries out the decisions of ADR-0003 and ADR-0004. It must never leave a
half-written file where a player could find it, must not redo work on every run, and
must notice when a video is replaced or its subtitles change. The bash script it
replaces skipped a video when its output was newer than the source's change time
(ctime), but creating a hard link changes the source's ctime (its link count changes):
linking a video for one profile would make every other profile's output look outdated.
Copy tools also differ: `rsync -a` keeps the old modification time but creates a new
file, while `scp` overwrites in place.

## Decision

**State files.** For every video and profile, willplay records the source's identity in
`<output_dir>/.willplay/<relative path>.json`: inode, size and modification time of the
video and of each of its subtitle sidecars, plus the output path and any error. A video
is up to date when its identity matches and the output exists. Otherwise it's redone,
and an output under a different name from a previous run (`.mkv`, now `.mp4`) is removed.

**Failures are remembered.** A video that failed isn't retried until it changes, or
`--retry-failed` is given, so one broken file doesn't cost time on every run.

**Linking** uses a hard link, which costs no space and keeps working if the original is
deleted. When the output folder is on another file system, it falls back to a relative
symlink.

**Converting** writes to a hidden partial file (`.name.mp4.partial`) next to the output,
renamed into place only when FFmpeg succeeds. Subtitles to burn are first extracted (or
converted) to a temporary directory, with the source's attached fonts; its path is
simple, so it's safe inside FFmpeg filter graphs.

**Videos are processed one at a time**, each FFmpeg run using all cores.

## Alternatives considered

- **Comparing timestamps like the bash script:** broken by hard links, and fooled by
  `rsync -a`.
- **One database for all state:** the coordinator of ADR-0002 will have one; for a single
  machine, files next to the outputs need no setup and are easy to inspect or delete.
- **Content hashes:** reliable but reading every file on every scan is slow on a large
  library over a network share.

## Consequences

- A second run over an unchanged library only reads metadata.
- Deleting a state file, or the whole `.willplay` folder, forces a redo.
- Changing a profile's settings doesn't redo existing outputs yet; plan hashes in the
  state (ADR-0002's deduplication key) will cover that.
- Outputs of videos removed from the library are left in place for now.
- Linux and other Unix systems only, as hard links and inodes are used directly.
