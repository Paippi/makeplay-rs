# 0008. Subtitle-only changes remux the previous output

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Subtitles are kept inside the output as a soft track (ADR-0004). Adding, editing or
removing a sidecar changes the video's identity (ADR-0006), so the video is redone, and
for a video that needed re-encoding, that meant encoding it again from scratch: hours
for one subtitle file. A planned subtitle downloader would add sidecars across the
library, making this the common case.

## Decision

The state file also records the plan's key: everything about the conversion except its
soft subtitle track (`Plan::key_without_subtitles`). When a video is redone and

- the video file itself is unchanged (only its sidecars differ),
- the previous run succeeded and its output still exists under the same name,
- the new plan has the same key, and
- no subtitles are burned in (those are part of the picture),

the previous output is **remuxed**: its video and audio are copied, and the new
subtitle track (or none) is added. Otherwise the video is converted in full as before.

## Alternatives considered

- **Sidecars next to the outputs** instead of a muxed track: no remux at all, but the
  owner prefers subtitles inside the file.
- **Always remuxing from the source:** fast only for videos that didn't need encoding.

## Consequences

- A subtitle change takes about as long as copying the file, regardless of how long the
  original conversion took.
- The key is the plan's debug form, which is stable for one version of makeplay; after
  an upgrade that changes it, the first subtitle change of each video is a full
  conversion. State files written before this change have no key, with the same effect.
