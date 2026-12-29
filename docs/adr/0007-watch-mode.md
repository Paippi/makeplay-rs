# 0007. Watch mode: settled events plus periodic rescans

- **Status:** Accepted, amended by ADR-0012 (videos are processed side by side when workers
  are connected)
- **Date:** 2026-12-06

## Context

makeplay replaces a bash script that ran as a service and reacted to new files with
`inotifywait`. Files arrive by scp, rsync and Samba, often slowly; converting a file
that's still being copied wastes hours and produces a broken output. File system events
can also be missed: changes made while the service wasn't running, watch limits, or
folders moved in as a whole.

## Decision

`makeplay watch` first processes the whole library (like `makeplay run`), then:

- **Events mark videos as pending.** A created or modified video marks itself; a folder
  appearing marks every video in it; a subtitle sidecar marks its video. Events in output
  folders and on hidden files (partial outputs, state) are ignored.
- **Pending videos settle before processing:** no events for `--settle` seconds (default
  10), then the same size at two checks `--settle` apart. Copy tools that pause or write
  slowly are waited out.
- **A full rescan** every `--rescan` minutes (default 60) catches anything the events
  missed. Thanks to the state files (ADR-0006), a rescan of an unchanged library only
  reads metadata.
- **Partial outputs** left by an interrupted run (the service was stopped mid-conversion)
  are removed at startup; their videos are redone because no state was saved for them.
- **One video at a time**, as in `run`. Events that arrive during a long conversion are
  queued and handled afterwards.

A systemd user service in `contrib/` runs it with low CPU and I/O priority.

## Alternatives considered

- **Acting on close-write events only:** misses Samba and some copy tools, and rsync's
  temporary-file-and-rename pattern produces other events; the settle check works for all.
- **Rescans only:** simple, but new files would wait up to an hour.

## Consequences

- A new video starts converting about 20 seconds after its copy finishes.
- Libraries on network mounts may not deliver events; the periodic rescan still picks
  their changes up, just later.
- Stopping the service mid-conversion loses that conversion's progress (FFmpeg can't
  resume); it restarts from the beginning next time.
