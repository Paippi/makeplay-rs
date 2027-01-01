# 0015. A history of conversions, for estimates

- **Status:** Accepted
- **Date:** 2027-01-01

## Context

With a backlog of dozens of episodes shared by several workers, the question is "when
will it be done?", and "how long has this been going?". `makeplay status` (running jobs'
progress) answers only for the jobs in progress. An estimate for the rest needs how much
work is left and how fast each worker goes, and both change: workers come and go, some
content is much slower than other content, a machine gets busier. Working it out must
not mean probing the whole library every time.

## Decision

**A history file.** Every finished conversion adds a JSON line to `history.jsonl` (next
to the configuration; `history = "..."` to move it): when it finished, the video and
profile, the worker (`here` for the coordinator itself), the video's length, how long
converting took once started (preparation included, waiting for a worker not), and the
kind of work. Subtitle updates (new subtitles put into an existing output, which rewrites
it) are recorded too, marked as such: their time counts in the time spent, but they aren't
conversions and don't count for speeds. The run that waited for the conversion writes it; a conversion finished
after a restart with nobody waiting (ADR-0012) is written by the coordinator.

**Kinds of work.** Speed depends less on movie or episode than on what's done to the
video: burned-in subtitles, the source's height class (480/720/1080/2160) and HEVC
decoding. Remuxes (video copied) take seconds and aren't counted.

**Speeds.** Each worker's speed is video time per real time, learned from the history
per kind of work with recent conversions weighted most (each new one counts 30%), so it
follows changing content and load. A kind a worker hasn't done uses its overall speed.

**Work left.** `status` already knows what's to do from the records. The length and kind
of each to-do video comes from a header-only probe (the same analysis a run starts with,
no full read), cached in `estimates.json` until the video changes; so only new or
changed videos are probed, once. What's running counts with its progress, on its worker.

**The estimate.** Work is shared among the connected workers in proportion to their
speed for each kind; a job keeps its worker while running; nothing finishes sooner than
its longest single piece on the fastest worker. Shown for the connected workers together
and each alone. Workers without any measured conversion aren't counted, and are named.

**Time spent.** The current streak: conversions whose times overlap or follow each other
within 15 minutes, extended to now while jobs run: how long, how many, how much video,
per worker. And the totals over the whole history: conversions, video time, the real time
during which anything was converting (overlaps counted once), and each worker's own
conversion time (which together can exceed the real time, since workers run side by side).

**Older conversions** can be added once from the journal
(`journalctl --user -u makeplay -o short-unix | makeplay history import`): the log lines
give when, what, where and how long; the video's length comes from the output, the kind
from analysing the video as it is now. Lines already in the history are skipped.

## Alternatives considered

- **Reading speeds from the log each time:** logs are for people and change between
  versions; the journal may be rotated away.
- **Speeds per movie or episode:** length is already accounted for by measuring video time
  per real time; what's slow is burning, resolution and codec.
- **Probing the to-do list on every `status`:** several seconds on a busy disk; the cache
  makes it once per video.
- **The coordinator tracking speeds in memory:** lost at restarts, and `makeplay run`
  conversions would be missing.

## Consequences

- The estimate settles after a few conversions per worker and kind, and jumps when a
  worker comes or goes. It's an estimate.
- The first `status` after many new videos probes them (about 0.1 s each); later ones are
  immediate.
- A worker's speed is per name: renaming a worker, or converting on the coordinator
  instead of a worker on the same machine, starts its measurements over.
