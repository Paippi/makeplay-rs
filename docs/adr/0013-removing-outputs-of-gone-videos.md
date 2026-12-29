# 0013. Removing outputs of videos that are gone

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Outputs outlive their videos. When a video is deleted, or Sonarr or Radarr replace it
with a better version under a new name (`… 720p.mkv` becomes `… 1080p.mkv`), the old
output stays in the device's folder. Kodi then lists the episode twice, and converted
copies keep using disk space. A video renamed or moved inside the library leaves the
same kind of leftover behind.

Deleting things automatically is risky: a library that isn't mounted, or a typo in the
configuration, makes every video look gone.

## Decision

**What's removed.** makeplay's state files (ADR-0006) record which video each output was
made from. When that video no longer exists, its output, the subtitle file linked next to
it (ADR-0011) and the state file are removed, then any folders left empty. Only files a
state file names are touched, and only inside the profile's output folder. Files makeplay
didn't make are never deleted.

**When.** `makeplay watch` removes them:

- when files or folders disappear from the library (deleted, renamed or moved away), once
  the path has stayed gone for the settle time. A file replaced in place isn't gone.
- at startup and at each hourly rescan, for anything missed.

`makeplay prune` does the same on demand, with `--dry-run` to only show what would go.
`makeplay run` doesn't remove anything.

**Safety checks.** Nothing is removed when the library folder is missing or empty, or
when more than half of all recorded outputs (and more than 20) would go at once. That
looks like a broken mount rather than deleted videos. `makeplay prune --force` overrides
the second check after looking.

## Alternatives considered

- **Removing every file in the output folder that doesn't match a library video:** would
  also delete files makeplay never made, and needs guessing which video an output
  belongs to (the extension can differ).
- **Only on rescans:** simpler, but an upgraded episode would show twice in Kodi for up to
  an hour.
- **A separate cleanup command only:** easy to forget; leftovers pile up.

## Consequences

- After an upgrade, the old output disappears from the folder seconds after the old file
  is deleted, or, if makeplay is busy with a batch of conversions, when that batch
  finishes (events wait until then, as in ADR-0007). The new one appears once converted. Kodi's own library only
  drops the entry at its next library clean (or with `cleanonupdate`).
- A video moved within the library is converted again under its new path, and the old
  output is removed. Recognizing moves without converting again is left for later.
- A conversion whose video is deleted halfway finishes, and its output is removed at
  the next rescan.
