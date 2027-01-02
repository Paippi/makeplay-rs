# 0019. Switching to a new version by itself

- **Status:** Accepted
- **Date:** 2027-01-02

## Context

Updating meant replacing the binary and restarting each makeplay. Restarting the
coordinator is harmless since workers carry on (ADR-0012), but restarting a worker throws
its current conversion away, so updating workers meant watching for the moment each was
between jobs.

## Decision

**A long-running makeplay watches its own program file** (the path it was started from),
and when the file is replaced, switches to the new program in the same process
(`exec`, with the same arguments and environment): the same PID and service, the log
carrying on.

- **Only a finished, working file:** the new file must be unchanged for 3 seconds (a copy
  may still be being written), and `--version` must succeed. A file that fails is left
  alone, logged once, and not tried again.
- **A worker** checks between jobs: before asking for the next one, which an idle worker
  does at least every 25 seconds. It says goodbye, then switches, so no conversion is
  lost. Built-in workers (ADR-0018) switch with their coordinator.
- **The coordinator** checks every 5 seconds and switches once nothing would be lost: no
  output being uploaded or waiting to be recorded, and no run between receiving a result
  and saving its state (`Finishing`). Workers see it as a restart, and carry on.
- **Workers tell their version** when asking for jobs. The coordinator logs it when it's
  new or changes, and `makeplay status` lists a worker on another version than the
  coordinator under `problems`.

Updating is then: replace the binaries (`mv` a copy into place, or `cargo install`).

## Consequences

- State files are written to a temporary file and renamed, and history lines in one
  write, so switching (or a crash) never leaves one half written.
- A worker on an old version keeps converting its current job with it: versions mix for
  up to one job's length. The protocol version (ADR-0012) still guards against
  incompatible ones.
- Replacing the binary in place (copying over it) isn't supported: a running program's
  file can't be written ("Text file busy"), and renaming is how installs already work.
- A manual `systemctl restart` still works, and is now only needed after changing the
  configuration or the service.
