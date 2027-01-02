# 0012. Workers: other machines convert over HTTP while they're online

- **Status:** Accepted; the coordinator converting itself is replaced by ADR-0018
- **Date:** 2026-12-29

## Context

The server that runs `makeplay watch` is low-powered: a 1080p anime episode with burned-in
subtitles takes hours there. A desktop PC on the same network is many times faster but is
only on some of the time. ADR-0002 planned a coordinator handing jobs to workers; this
records how.

Constraints:

- The PC must not need write access to the server's disks, nor a mount of the library.
- The PC comes and goes without warning (shut down, suspended, rebooted for updates).
  Conversions must never be lost or done twice into the same output, and the server must
  carry on alone when the PC is off.
- Both machines run their own FFmpeg builds; the planning code (canplay, makeplay-plan)
  should run in one place, so the two can't disagree about what to do.
- Everything stays on the home network.

## Decision

**The coordinator is part of `makeplay watch`.** With a `[coordinator]` section in the
configuration, watch mode also listens on HTTP (`listen`, LAN only) for workers. Workers run
`makeplay worker --server <url>` and need no configuration file and no library access.
Requests carry a shared token (`Authorization: Bearer`), from `token_file` on both sides.

**A job is a ready-made FFmpeg command, not a plan.** The coordinator analyses the video
and builds the FFmpeg arguments with placeholders:

- `@input0`, `@input1`: the source video and a subtitle sidecar. Locally these become the
  files' paths; a worker replaces them with URLs on the coordinator, which FFmpeg reads with
  HTTP range requests (seeking works, nothing is copied first).
- Subtitles to burn and the source's fonts are prepared by the job's own steps (an FFmpeg
  command extracting the track, a font extraction) in the job's working directory, which
  is FFmpeg's current directory, and named relative to it. Steps use the same input
  placeholders, so whoever runs the job prepares them, reading the source the same way as
  the conversion. (At first the coordinator prepared them and workers downloaded the
  files; that read each episode on the slow server before a worker could start, and made
  restarts slow.)
- `@output`: the output file. Locally the hidden partial file next to the final output
  (ADR-0006); a worker writes a local file and uploads it when FFmpeg succeeds.

The worker only substitutes and runs, so it has no planning code to keep in step. The job
also names the protocol version; a worker built for another version refuses it.

**Slots.** The coordinator converts `local_jobs` videos itself (default 1, still at idle
priority via the service) and each connected worker converts one. Watch mode processes as
many videos at once as there are slots, so a connected worker always has a job waiting.
When a worker is waiting for work, a new job goes to it first: the PC is faster, so the
server shouldn't grab the job a moment earlier.

**Leases.** A worker that takes a job sends a heartbeat every 10 seconds. A job whose
worker is silent for 60 seconds goes back to the queue (the PC was switched off), as does a
job its worker gives back when it's stopped (systemd stops it on shutdown). Each assignment
has its own id, so a worker that comes back late can't deliver into a job that's been
reassigned: it's told the job is gone. The output arrives as one upload into the partial
file; only a complete upload of the expected size is renamed into place.

**Restarts of the coordinator don't stop workers.** Leased jobs are saved in `jobs_dir`
(default `worker-jobs` next to the configuration), with the source's identity and what
to record when done. After a restart the coordinator loads them before anything else, so
their workers' heartbeats and FFmpeg's reads are answered again. Workers carry on through
an outage of up to five minutes, and FFmpeg's reconnect waits cover as long. When the
scan gets to the video and the job is the same (same command, same source), the run
waits for the worker instead of starting again; if the result arrives first, the
coordinator puts it in place and records it itself. A restored job whose worker gives it
back, fails or stays silent is dropped, and its video is converted again when the scan
gets to it. Lease ids keep growing across restarts, so old and new ones can't be
confused.

**Failures fall back to the server.** If FFmpeg fails on a worker, the job is converted
on the coordinator instead, and only a failure there marks the video failed. A worker's
FFmpeg may lack something the server's has (an encoder, libass), and the server's result
is what's been tested. A coordinator that doesn't convert itself (`local_jobs = 0`, e.g.
with a low-priority worker on the same machine) offers the job to its other workers
instead, never again to one it failed on, and only fails the video when no connected
worker is left to try.

## Alternatives considered

- **Workers read the library over NFS and write outputs back:** needs a writable export and
  the same paths on both machines; a half-written output on a shared disk is harder to
  clean up than a failed upload.
- **Send plans and let workers build the command:** workers would need the same canplay
  and makeplay-plan versions as the server, and plan types would need a stable wire format.
- **Copy the whole source to the worker first:** simpler for FFmpeg, but several GB of disk
  and minutes before encoding starts; range requests make it unnecessary.
- **A separate coordinator program:** another service to run; the watch loop already knows
  what needs converting.
- **gRPC or a message queue:** heavier dependencies for four kinds of request.

## Consequences

- While the PC is on, the server and the PC convert side by side; when it's off, nothing
  changes from before.
- A conversion interrupted by the PC going away starts again from the beginning, on
  whichever slot frees up first (FFmpeg can't continue a half-written file). A long job
  therefore works best on a PC that stays on. Restarting the coordinator loses nothing.
- Reading the source over the network needs a steady connection; FFmpeg reconnects after
  short drops. Wi-Fi works, cable is better.
- The coordinator's port must be open to the LAN in the server's firewall, and the token is
  the only protection on it, so it must not be reachable from the internet.
- `makeplay run` stays local-only.
