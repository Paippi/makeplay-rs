# 0004. How conversions are encoded

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

canplay reports what a device can't play and which streams need re-encoding
(canplay ADR-0010). makeplay must turn that into a concrete encode that the device
reliably plays, with good quality and no wasted work. Device tests showed that the
details matter: a Raspberry Pi 3 shows a corrupted picture for H.264 files using more
reference frames than its level allows, even though such files are otherwise valid.

## Decision

- **Only what's needed is re-encoded.** Streams canplay reports as playable are copied;
  a remux copies everything. Burning in subtitles forces a video encode.
- **Video is encoded as H.264 with libx264** (High profile, 8-bit 4:2:0), the format
  nearly every device decodes in hardware. Other targets can be added when a device needs
  them.
- **Size and frame rate:** never upscale. For each of the device's modes, scale down to
  fit (keeping the aspect ratio) and divide the frame rate by the smallest whole number
  that fits (60 to 30, 50 to 25), so motion stays even. By default, prefer the mode
  keeping the most pixels, then the higher frame rate: 1080p60 becomes 1080p30, not
  720p60. The `prefer = "frame_rate"` setting reverses the order, for owners who value
  smooth motion (sports, games) over resolution.
- **Level limits are enforced, not just labelled:** the level is set to the device's
  maximum, reference frames are the preset's default capped by what the level allows at
  the output size, and peak bitrate and buffer stay within the level's limits.
- **Bitrate cap:** the tightest of the level's limit, the device's limits and what the
  source justifies: its bitrate times 1.5 for HEVC, VP9 and AV1 sources (less efficient
  H.264 needs more bits for the same picture), 1.1 for H.264, scaled down with any
  reduction in pixels per second. A re-encode can't look better than its source, so bits
  beyond that are wasted.
- **Audio** is encoded as AAC (else AC-3, else MP3, whichever the device supports), with
  at most `max_audio_channels` channels and the configured bitrate per two channels.
- **Container:** the configured one if the device supports it, else MP4, else Matroska.
  MP4 is changed to Matroska when it can't hold a copied stream (DTS, Vorbis, PCM audio;
  bitmap or non-convertible subtitles). Soft text subtitles in MP4 are converted to
  mov_text when the device shows it. If subtitles can't be soft in any container the
  device supports, they are burned in.
- **Subtitles to burn** are rendered with libass from a prepared file (embedded text
  tracks are extracted first, with their fonts); bitmap subtitles are overlaid.

## Alternatives considered

- **Always keeping the frame rate and reducing resolution** (1080p60 to 720p60): smoother
  motion, but most content is film-like, where resolution matters more. Available as a
  setting instead of the default.
- **Hardware encoders (NVENC, VA-API):** much faster, but larger files at the same quality.
  Possible later as a worker option.
- **A fixed bitrate cap** (the bash script's 10 Mbps): too low for some 4K sources being
  downscaled, wasteful for low-bitrate sources.

## Consequences

- Every encode stays within the device's tested limits.
- Files that only need a remux or an audio encode are done in minutes, not hours.
- Subtitle burn-in paths must be safe inside FFmpeg filter graphs; the caller prepares
  them in a temporary directory.
