# 0018. Only workers convert

- **Status:** Accepted
- **Date:** 2027-01-02

## Context

Since ADR-0012 a conversion ran in one of two ways: on a worker, with a lease, heartbeats,
progress, retries on another worker, surviving a coordinator restart and, since 0.2.8,
being stopped when another job made its output; or in the coordinator itself
(`local_jobs`, and always without a `[coordinator]`), with none of that. Every feature of
jobs existed twice or only on one side, and the bugs of a long evening (duplicate
conversions after restarts) lived between the two. A deploy also killed any conversion
the coordinator was running itself.

## Decision

**The coordinator never converts.** Every conversion is a job a worker runs: the pool has
no local slots, and a job that fails on every worker that can run it fails the video.

**Built-in workers are ordinary workers.** `local_jobs` (default 1) now starts that many
workers inside the coordinator's process: the same code as `makeplay worker`, reaching
the coordinator over HTTP on the loopback address with the same token. Without a
`[coordinator]` section, and for `makeplay run`, makeplay starts a coordinator of its own
on `127.0.0.1` with a random port and token, and one built-in worker. There is one way a
job runs, whoever runs it.

Built-in workers are named `here` (`here 2`, …), as the coordinator's own conversions
were, so the history's speeds carry on.

## Consequences

- One code path for jobs: leases, progress, failures, restarts and superseding apply to
  every conversion. `Job::run_here` and the pool's local slots are gone.
- A conversion on the same machine reads the source over loopback HTTP and uploads its
  output to the coordinator, which copies it into place: one more write of the output
  than before. On a busy disk, a separate `makeplay worker` service at idle priority
  (docs/workers.md) is still the better setup.
- Built-in workers stop with the coordinator. A job one was on is restored after a
  restart like any leased job and, with no heartbeat, goes back to the queue after the
  lease time (60 s). A `makeplay worker` service carries on instead.
- A worker that fails a job no longer hands it to "this machine": another worker gets it,
  or the video fails with each worker's error.
