# Architecture decision records

Each file records one architectural decision: the situation, what was decided and what
follows from it. Records are never rewritten once accepted; a changed decision gets a new
record that supersedes the old one. Copy [`template.md`](template.md) to
`NNNN-short-title.md` with the next free number and add it below.

| ADR | Title | Status |
|-----|-------|--------|
| [0001](0001-record-architecture-decisions.md) | Record architecture decisions | Accepted |
| [0002](0002-single-machine-first.md) | Single machine first, structured for a coordinator and workers | Accepted |
| [0003](0003-output-layout.md) | One output folder per profile, mirroring the library | Accepted, amended by 0010 |
| [0004](0004-encoding-decisions.md) | How conversions are encoded | Accepted |
| [0005](0005-configuration.md) | Configuration: profiles of device, choices and encoding | Accepted |
| [0006](0006-running-and-change-detection.md) | Running plans and detecting changes | Accepted |
| [0007](0007-watch-mode.md) | Watch mode: settled events plus periodic rescans | Accepted, amended by 0012 |
| [0008](0008-subtitle-only-updates.md) | Subtitle-only changes remux the previous output | Accepted |
| [0009](0009-adopting-existing-outputs.md) | Adopting existing outputs | Accepted |
| [0010](0010-embedding-subtitles-into-originals.md) | Embedding subtitles into originals (opt-in) | Accepted |
| [0011](0011-subtitle-files-next-to-links.md) | Subtitle files next to linked videos | Accepted |
| [0012](0012-workers.md) | Workers: other machines convert over HTTP while they're online | Accepted |
| [0013](0013-removing-outputs-of-gone-videos.md) | Removing outputs of videos that are gone | Accepted |
| [0014](0014-checking-fonts-and-encoders.md) | Checking fonts and encoders | Accepted |
| [0015](0015-history-and-estimates.md) | A history of conversions, for estimates | Accepted |
| [0016](0016-font-store.md) | A store of fonts from the library | Accepted |
| [0017](0017-queue-order.md) | What the watch mode does first | Accepted |
| [0018](0018-workers-only.md) | Only workers convert | Accepted |
| [0019](0019-switching-to-a-new-version.md) | Switching to a new version by itself | Accepted |
