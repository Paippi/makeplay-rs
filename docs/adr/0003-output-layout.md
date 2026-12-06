# 0003. One output folder per profile, mirroring the library

- **Status:** Accepted; the "originals are never modified" rule has an opt-in exception in ADR-0010
- **Date:** 2026-12-06

## Context

The library can hold any folder structure, and the same video may be needed for several
devices. Players such as Kodi browse folders, so outputs should be easy to find, and
files that already play shouldn't take up space twice.

## Decision

- Each profile has an `output_dir` (usually inside the library, e.g. `rp3`). A video's
  output keeps its relative path: `dir_b/sub/bar.mkv` becomes `rp3/dir_b/sub/bar.mp4`.
- Output folders, and hidden files and folders, are skipped when scanning the library.
- A video the device plays as it is gets a **link** in the output folder, with its own
  extension, instead of a copy (hard link where possible; see the execution ADR).
- A converted video gets the extension of its container: `.mp4` or `.mkv`.
- Originals are never modified.

## Alternatives considered

- **Converted files next to the originals** (`movie.rp3.mp4`): clutters the library and
  players show both.
- **Copying compatible files:** doubles their size for nothing.

## Consequences

- Each device sees a complete, browsable copy of the library structure.
- Two videos differing only in extension (`a.mkv`, `a.avi`) map to the same converted
  output name; the later one would overwrite the earlier. Rare, and detectable later.
