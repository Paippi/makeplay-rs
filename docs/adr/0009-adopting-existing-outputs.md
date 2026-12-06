# 0009. Adopting existing outputs

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

makeplay redoes a video when it has no record of making the output (ADR-0006). Someone
switching from another tool, such as the bash script makeplay replaces, already has a
folder full of converted videos in the same mirrored layout; converting them all again
could take days on a slow server.

## Decision

`makeplay adopt` records existing outputs as up to date, without probing or converting.
For each video and profile without a record, it looks for the video's mirrored path in
the output folder with the extension `mp4`, `mkv` or the video's own; if one exists,
the record is written exactly as after a successful run. Videos without an output are
left alone and get converted on the next run.

With `--relink`, each video is also probed, and where the device plays it as it is, the
existing outputs at its mirrored paths (typically re-encoded copies made by a tool that
converted everything) are deleted and replaced with a hard link to the original, as
`makeplay run` would have made. This saves their space and gives the device the
original quality. Only files at the video's mirrored output paths are touched, and only
when asked, since it deletes files.

Adopting is explicit, run once when switching, rather than automatic.

## Alternatives considered

- **Automatically trusting any existing output:** a half-written or broken file from an
  interrupted tool would never be redone, and outputs made with different settings would
  silently stay.
- **Checking adopted outputs against the device profile:** possible later, but slow, and
  an output that plays is fine even if makeplay would have made it differently.

## Consequences

- Switching over keeps the existing library of outputs.
- Adopted outputs reflect the old tool's choices (for example, burned-in subtitles) until
  their video changes. With `--relink`, outputs of videos that play as they are become
  links to the originals instead; the old copies, including any burned-in subtitles, are
  gone.
- Players that index files by name (Kodi's library) need a rescan where a link replaced
  a copy with another extension (`movie.mp4` becoming `movie.mkv`).
- Adopted records have no plan key, so a video's first subtitle change is a full
  conversion (ADR-0008).
