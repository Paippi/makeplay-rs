# 0010. Embedding subtitles into originals (opt-in)

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Subtitles go inside the output as a soft track (ADR-0004). A video the device plays as
it is gets a hard link instead of a copy (ADR-0003), but when an external subtitle file
appears next to it, the output must hold that subtitle too, so the link becomes a full
remuxed copy. With a subtitle downloader adding sidecars across the library, many links
would become copies. ADR-0003 also says originals are never modified, which this
decision makes an explicit, opt-in exception to.

## Decision

With `subtitles.embed_into_original = true` in a profile, when an external subtitle is
the **only** reason a video isn't linked for that profile, the subtitle is put into the
original instead:

1. The original and the sidecar are remuxed into a hidden file in the same folder
   (`.name.makeplay-embed.ext`): all original streams copied, the new subtitle track
   added with its language and flagged default (other tracks lose only their default
   flag). MP4 originals get a mov_text track, Matroska keeps the subtitle's own format.
2. The result is verified: every original stream plus one, and the same duration.
3. It replaces the original with a rename, which is atomic on the same file system.
4. The sidecar is deleted, as its content is now in the video.

Then the video is processed again, and its outputs become links to the new original.
Any failure leaves the original and the sidecar untouched and is recorded like other
failures. Only MP4/MOV/M4V and Matroska originals qualify (AVI and TS can't hold text
subtitles), and MP4 only when the device shows mov_text.

## Alternatives considered

- **Leaving originals alone (the default):** safe, but each subtitle costs a full copy.
- **Sidecars next to the outputs:** the owner prefers subtitles inside the file.
- **Writing into the original in place:** an interrupted write would damage it.
- **Keeping the sidecar as a hidden backup:** safer, but the owner prefers it deleted once
  the subtitle is safely inside the video.

## Consequences

- With embedding on, a library of linked videos stays links when subtitles are added.
- The library's files change: anything relying on them staying byte-identical (seeding
  torrents, checksums, backups comparing contents) sees a new file.
- Embedding needs temporary space for one copy of the video.
- Other profiles see a changed original; a profile that converts the video converts it
  once more.
- The deleted sidecar is only recoverable from the video, for example with
  `ffmpeg -i video -map 0:s:N out.srt`.
