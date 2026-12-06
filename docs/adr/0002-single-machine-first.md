# 0002. Single machine first, structured for a coordinator and workers

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

makeplay replaces a bash script that watched a folder on a low-powered home server and
converted every video for a Raspberry Pi 3. The goal is a system where a coordinator on
that server hands conversion jobs to workers, including a faster desktop PC whenever it's
online, with jobs split into analysis and encoding and identical results shared between
profiles (plan-level deduplication). Building all of that before anything works would
delay the first useful version, but a single-machine design that ignores the goal would
need rewriting.

## Decision

makeplay is built in steps, as a Cargo workspace:

1. **Single machine** (this version): one `makeplay` program scans and watches the
   library, analyses each video with canplay, and links or converts it.
2. **Coordinator and workers**, added as further crates (a coordinator, a worker and a
   shared protocol crate) that reuse the same pieces.

The decision logic lives in its own crate, **`makeplay-plan`**: given canplay's probe,
selection and report, and the owner's encoding settings, it returns either "link" or a
complete conversion plan, and turns plans into FFmpeg arguments. It is pure (no files, no
processes), so it is fully testable and can run on either side of a future
coordinator/worker split. File handling, scanning and execution live in the `makeplay`
crate.

## Alternatives considered

- **Build the distributed system directly:** months before the first conversion, and the
  coordinator's protocol would be designed before the conversion logic was proven.
- **One crate:** simpler now, but the planning logic would get tangled with I/O and be
  harder to move into a worker later.

## Consequences

- The first version replaces the bash script on one machine.
- Plans are plain data, so a coordinator can later send them to workers, and hashing a
  plan gives the key for deduplication.
