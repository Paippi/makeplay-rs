# 0016. A store of fonts from the library

- **Status:** Accepted
- **Date:** 2027-01-01

## Context

Styled subtitles name their fonts, and releases attach them, but not always: in one
season of a show, two episodes used the dialogue font "Cabin F" without attaching it,
while seven others attached it. libass then drew all their dialogue in another font. The
check after each burn (ADR-0014) reported it, but fixing it meant installing the font by
hand on every machine and deleting the outputs so they'd be converted again.

## Decision

**A font store on the coordinator** (`font-store/` next to the configuration): every font
attached to a video in the library, learned from the file's header (fonts are stored at
the start of an MKV, so this is a short read, once per version of a video). Fonts are
kept by a hash of their content, never by file name: two files with the same name but
different content are both kept (releases do that), identical ones once. An index notes
each font's families, weight and slant (from fc-scan) and which videos had it.

**Your own folder** (`fonts/` next to the configuration) for fonts no release attaches.

**Jobs get fonts their release forgot.** A job that burns subtitles gets, as files of the
job (downloaded by a worker, ADR-0012), one font for each family, weight and slant that
its own video doesn't attach a font family for. Candidates, in order: your own folder, the
other videos in the same folder (the season), then the rest of the show (the folder
above), most recently changed first. The video's own attachments always win, and only
one font per family and style is given, so libass never has to choose. Only the show's
fonts are used: fonts of the same name from unrelated releases could differ.

**Missing fonts are recorded.** Families the burn check still finds replaced are saved in
the output's record. `makeplay status` lists such outputs (`--warnings`).

**And fixed when the font turns up.** At each scan, an output with missing fonts is
converted again once a conversion of it would find one of them: installed on the machine,
or given from the store (a new episode of the show attaches it, or you add it to your
folder).

## Alternatives considered

- **Workers sending fonts installed on their machine:** the result would depend on which
  worker converted, and installed fonts may not be licensed for copying.
- **Fonts from the whole library:** more fonts found, but a font of the same family from
  an unrelated release may differ; your own folder covers the deliberate cases.
- **Reading the subtitles first to send only the fonts they use:** needs the whole file
  read on the coordinator, which ADR-0012 moved to workers.

## Consequences

- An episode whose release forgot a font its season has is right the first time.
- Adding a font to `fonts/` is all it takes to fix outputs that lack it; no deleting.
- The store grows with the library's fonts, a few MB per show.
