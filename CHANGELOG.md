# Changelog

Versions follow [Semantic Versioning](https://semver.org/). Before 1.0, a minor version
(0.x.0) may change the configuration, the files makeplay keeps, or the protocol between
the coordinator and its workers; the notes say when. `makeplay --version` also names the
commit it was built from.

## 0.3.1 – 2027-01-02

- `makeplay watch` and `makeplay worker` switch to a new version by themselves when their
  program file is replaced: the coordinator within seconds (once no result is being
  uploaded), each worker between jobs. Same process and service; a new binary that
  doesn't start is left alone (ADR-0019, #39).
- Workers tell the coordinator their version: it's logged, and `status` lists a worker on
  another version than the coordinator under `problems` (#39).
- State files are written to a temporary file and renamed into place, and history lines
  are written in one go, so neither is ever half written (#39).

## 0.3.0 – 2027-01-02

Only workers convert (ADR-0018).

- The coordinator never converts itself. `local_jobs` starts workers built into its
  process instead, the same as `makeplay worker` and reaching it over HTTP on this
  machine; without a `[coordinator]`, and for `makeplay run`, makeplay starts its own
  coordinator on the loopback address with one built-in worker. Every conversion gets
  leases, progress, retries, restart handling and superseding (#38).
- A job that fails on a worker goes to another worker, or fails the video; it's no longer
  converted on the coordinator instead (#38).
- A run that decided on a video while a job from before a restart was finishing it looks
  again instead of converting it a second time, and a job its run is about to drop for
  that reason is no longer handed to a free worker in the meantime (#38).
- `-c makeplay.toml` (a file name without a folder) left the library path relative, so
  paths given to `prioritize`, `plan`, `run` and `adopt` weren't found in it (#38).

### Upgrading

The configuration doesn't change. Conversions on the server now use one more write of
each output (uploaded to the coordinator, then put in place); with `local_jobs = 0` and a
`makeplay worker` service, as in docs/workers.md, nothing changes. Workers and the
coordinator still speak protocol 2.

## 0.2.8 – 2027-01-02

- The watch mode never has two runs of one video at once. After a restart, a video that
  was prioritized and also found by the startup scan got two runs, each making or taking
  over a job, so two workers converted it (#37).
- When a job makes its output, other jobs for the same output stop: waiting ones aren't
  handed out, and a worker on one is told to stop. The run behind such a job looks at
  the video again (#37).

## 0.2.7 – 2027-01-02

- While a worker carries on a job from before a restart, a new job its video's run made
  for the same output isn't given to another worker, so the video isn't converted twice
  at once (#36).

## 0.2.6 – 2027-01-02

- A job a worker carries on from before a coordinator restart is taken over by its
  video's run even when the fonts the job is given have changed meanwhile (the font
  store keeps learning). Before, the run made a second job, and the video was converted
  twice (#35).
- Videos whose jobs are carried on from before a restart are taken from the queue first,
  and until then their jobs count as busy slots, so no extra job waits for a worker (#35).
- If a video's run made its own job anyway (its subtitle files changed meanwhile) and
  the job from before the restart finishes first, the run looks at the video again
  instead of converting it: only unused subtitle files changed means the result is kept,
  a changed burned subtitle means converting again (#35).

## 0.2.5 – 2027-01-02

- `status` works out to-do videos again after an update that changes how it judges
  them; 0.2.4 kept 0.2.3's verdict for linked videos, which still said just `changed`
  (#34).

## 0.2.4 – 2027-01-02

- `makeplay plan`, `run` and `adopt` take paths relative to where you are (or to the
  library) and folders. Before, a relative path made `plan` show, and `run` make, the
  output at the top of the output folder instead of its place in it (#33).
- `status --todo` also says `changed (subtitle files only, keeps its output)` for linked
  videos whose only change is subtitle files (#33).

## 0.2.3 – 2027-01-01

- `makeplay status --todo` lists videos in the order they'll be done (running, waiting
  for a worker, then the watch mode's queue), notes which are converting where, and says
  `changed (subtitle files only, keeps its output)` for videos that only gained subtitle
  files they don't use (#32).

## 0.2.2 – 2027-01-01

- `makeplay prioritize` takes a subtitle file as its video, so a shell glob like
  `*S01E03*` works; other files are skipped instead of failing the whole command (#31).

## 0.2.1 – 2027-01-01

- `makeplay status` shows what's next up: jobs waiting for a worker, then the first
  videos in the watch mode's queue that need work, so you can see `makeplay prioritize`
  take effect (#29).
- Priorities from `makeplay prioritize` last until each video is done, across restarts
  of the coordinator and workers that stop mid-job (#30).

## 0.2.0 – 2027-01-01

Other machines can convert, and the watch mode gets smarter about what to do and when.

### Workers

- `makeplay worker`: other machines convert for `makeplay watch` over HTTP while they're
  online, with a shared token (ADR-0012). Connects and disconnects are logged (#12, #13).
- Workers prepare subtitles and fonts themselves, downloading only what a job needs (#15).
- Jobs carry on through a coordinator restart (#16), and a job that fails on one worker
  is retried on another (#20).
- Machines are checked for fonts (Arial and friends) and encoders; fonts replaced while
  burning in subtitles are reported (#17, ADR-0014).
- `docs/workers.md` and systemd drop-ins for priorities (#21).

### Status and history

- `makeplay status`: what's up to date, to do and failed, live progress of running jobs,
  and estimates of the time left (#22, #23).
- A history of conversions (`history.jsonl`) for estimates per machine, and
  `makeplay history import` to fill it from the log (#24, ADR-0015).

### Library

- Outputs of videos that are gone (deleted, or upgraded under another name) are removed;
  `makeplay prune` does it by hand (#14, ADR-0013).
- A video is no longer redone when only subtitle files it doesn't use changed (#25).
- A store of fonts from the library: fonts a release forgot are taken from the rest of
  the show, and videos are redone when a missing font turns up (#26, ADR-0016).
- The watch mode redoes deleted outputs first, then new videos, then changed ones;
  `makeplay prioritize` puts videos first by hand (#27, ADR-0017).

### Fixes and smaller changes

- Attached fonts are extracted even when names repeat (#11).
- Outputs left from an interrupted relink are cleaned up (#19).
- The configuration is found in `~/.config/makeplay/` by default (#18).

### Upgrading

Workers and the coordinator must run the same protocol (version 2); update both.

## 0.1.0

The first version: planning (`makeplay plan`), linking and converting (`makeplay run`),
the watch mode and its systemd service, subtitle updates without converting again,
`makeplay adopt`, subtitle files next to linked videos, and styled ASS subtitles kept
or burned in (#1–#10).
