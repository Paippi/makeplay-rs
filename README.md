# makeplay

Keep a video library playable on your devices. For every video and every device you
configure, makeplay asks [canplay](https://github.com/Paippi/canplay-rs) whether the device
plays it as it is. Videos that play are linked into the device's folder; the rest are
converted with FFmpeg, re-encoding only what needs it, with the right audio track and
subtitles.

**Status:** early, but usable: `makeplay plan` shows what would be done, `makeplay run`
does it, and `makeplay watch` keeps doing it as videos arrive, with other machines
helping out with conversions while they're on (`makeplay worker`).

## Try it

```
mkdir -p ~/.config/makeplay
cp makeplay.example.toml ~/.config/makeplay/makeplay.toml   # set library and profiles
cargo run --release -p makeplay -- plan                  # what would be done
cargo run --release -p makeplay -- plan --commands movie.mkv
cargo run --release -p makeplay -- run                   # do it
```

`makeplay status` shows where the library stands for each profile (up to date, to do,
failed; `--todo` and `--failed` list them) and, with workers, what each one is converting,
how far it's got and how long is left. It only reads makeplay's records, so it's quick.
From the history of finished conversions (`history.jsonl`) it also estimates how long the
rest will take with the workers connected now, and shows how long the current run has
been going. Older conversions can be added from the log once:
`journalctl --user -u makeplay -o short-unix | makeplay history import`.

makeplay reads `makeplay.toml` from the current folder if there is one, otherwise
`~/.config/makeplay/makeplay.toml`; `--config` (or `MAKEPLAY_CONFIG`) names another.

`run` links videos that play as they are and converts the rest, one at a time. Running it
again only handles videos that are new or changed since the last run (see
`docs/adr/0006`). A video that fails isn't retried until it changes, or `--retry-failed`
is given.

## Switching from another tool

If an output folder already has converted videos in the same layout (for example from a
script makeplay replaces), run `makeplay adopt` once before `run` or `watch`. It records
those outputs as up to date without converting anything, so only new and changed
videos are converted. Stop the old tool first.

`makeplay adopt --relink` also replaces outputs of videos that play as they are (for
example re-encoded copies made by a tool that converted everything) with hard links to
the originals, saving their space. It probes every video and deletes those copies.

## Run it as a service

`makeplay watch` processes the library, then keeps watching it: new or changed videos
(and subtitle files) are processed once their copy has finished, and the whole library
is rescanned every hour to catch anything missed. Videos whose output was deleted come
first, then new ones, then changed ones, so a long redo doesn't hold up what you want to
watch. Delete an output and its video is redone next; `makeplay prioritize <videos or
folders>` puts others first; `makeplay status` shows what's next up. `contrib/makeplay.service` is a systemd
user service for it, with setup steps in its comments.

```
movies/action60.mkv
  livingroom (raspberry-pi-3+kodi): transcode -> rp3/movies/action60.mkv
    video     encode #0 (h264) as H.264 1920x1080 at 30.000 fps, crf 19 slower, level 4.2, 4 refs, max 5.0 Mbps
    audio     copy #1 (dts, und)
    why       1920x1080 at 60.000 fps exceeds the device's limits
movies/plays.mp4
  livingroom (raspberry-pi-3+kodi): plays as it is -> link rp3/movies/plays.mp4
```

Needs `ffmpeg` and `ffprobe` on the `PATH`. Linux (or another Unix).

Burning in subtitles also needs fonts on the machine that runs makeplay. Fonts attached
to a video are used first, but styled (ASS) subtitles often also name common fonts that
releases don't attach, usually Arial. Without them, a default font with different widths
is used and styled text can run off the screen. On Debian or Ubuntu:

```sh
sudo apt install fonts-liberation   # metric-compatible stand-ins for Arial, Times New Roman, Courier New
```

makeplay checks this when it starts (`problem on this machine: Arial falls back to …`),
and after each conversion that burns in subtitles it logs fonts that were replaced, e.g.
`"New Press" was drawn with DejaVu Sans`.

Releases sometimes forget to attach a font their subtitles use. makeplay keeps every
attached font it sees in a store next to its configuration, and gives a burning job the
fonts its release lacks from the other episodes of the show. Fonts still missing are
listed by `makeplay status --warnings`; put the font into `fonts/` next to the
configuration and makeplay converts those episodes again by itself.

## Videos that are gone

When a video is deleted, or replaced with a better version under a new name (as Sonarr
and Radarr do), `makeplay watch` removes its output and the subtitle file next to it,
so players don't list it twice. Only files makeplay made are removed, and nothing at all
if most of the library seems to be gone (not mounted?). `makeplay prune --dry-run` shows
what would be removed; `makeplay prune` removes it.

## Let other machines help

A slow server can hand conversions to faster machines while they're on. Add a
`[coordinator]` section to the configuration of `makeplay watch`:

```toml
[coordinator]
listen = "0.0.0.0:8740"      # keep this port to your home network
token_file = "worker-token"  # a shared secret, e.g. from: openssl rand -hex 24
local_jobs = 1               # workers built into the server's makeplay (0: only `makeplay worker`s)
```

and on each helping machine run

```sh
makeplay worker --server http://<server>:8740 --token-file <copy of the token>
```

The worker needs FFmpeg (with libx264, and libass for burning in subtitles) and the fonts
mentioned above, but no configuration, no copy of the library and no network share: it
reads the video from the coordinator over HTTP and sends the result back. Workers carry
on when the coordinator restarts; a stopped worker's job goes back to the queue. A job
that fails on one worker is retried elsewhere, and a worker that lacks something (libass,
the fonts above) says so in the server's log and only gets jobs it can do properly.

[docs/workers.md](docs/workers.md) walks through a complete setup: the coordinator at
normal priority, a background worker on the server and one on a desktop PC, with the
systemd files in `contrib/`, and how to read the logs. ADR-0012 has the design.

## Layout

- `crates/makeplay-plan`: decides how to convert a video, from canplay's results; pure
  and fully tested.
- `crates/makeplay`: the program: configuration, library scanning, and running.
- `docs/adr`: architecture decision records.
- `CHANGELOG.md`: what changed in each version.
