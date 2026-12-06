# 0011. Subtitle files next to linked videos

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

A video the device plays as it is gets a hard link (ADR-0003). When a subtitle file
appeared next to it, the output had to contain the subtitle, so the link became a full
remuxed copy, unless subtitles were embedded into the original (ADR-0010, opt-in).
canplay now knows which players load subtitle files by themselves (canplay ADR-0013);
Kodi does.

## Decision

When a video plays as it is and its selected subtitle is a file the player loads by
itself (`SubtitleAction::Sidecar`), makeplay links the video and links the subtitle file
next to the output under the matching name: `Movie.en.srt` beside `Movie.mkv` becomes
`rp3/Movie.en.srt` beside `rp3/Movie.mkv`. The state records the subtitle link, which is
restored if missing and removed when the subtitle file is removed or replaced by another.

The order of preference for a subtitle file next to a compatible video is:

1. with `embed_into_original`, put it into the original (ADR-0010),
2. otherwise, if the player loads it, link it next to the output (this decision),
3. otherwise, mux it into a copy.

A video that needs converting anyway still gets the subtitle inside its output, as the
owner prefers subtitles inside the file when it costs nothing extra.

## Alternatives considered

- **Always muxing into a copy:** a full copy of the video for a few kilobytes of text.
- **Copying the subtitle file instead of linking:** links cost no space and follow edits
  of the original file.

## Consequences

- Adding subtitles to a library of compatible videos costs no extra space and no remux.
- Whether the player shows a loaded subtitle without being asked depends on its settings.
- `adopt --relink` links subtitle files the same way.
