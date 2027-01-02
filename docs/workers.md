# Running with workers

How to split makeplay over a coordinator and workers (ADR-0012), on a home network. The
setup it describes: a low-powered server that holds the library and runs `makeplay watch`,
and a faster desktop PC that helps while it's on.

## The idea

- **The coordinator** (`makeplay watch` with a `[coordinator]` section) scans the library,
  decides what to convert, hands jobs to workers and serves them the videos over HTTP. It
  never converts itself (ADR-0018). `local_jobs` starts workers inside its own process;
  with `local_jobs = 0` there are none, so it can run at normal priority and answer
  workers promptly even when the server's disk is busy, and a restart of it doesn't stop
  a conversion.
- **A worker on the server** (`makeplay worker`, at idle priority) converts with whatever
  the server has left over.
- **A worker on the PC** converts while the PC is on. Workers need FFmpeg and fonts, but no
  configuration, no copy of the library and no network share.

Workers carry on through restarts of the coordinator. Stopping a worker gives its job back,
and that conversion starts over on whichever worker is free first. A job that fails on one
worker goes to another; the video only fails when every connected worker that can run it
has failed.

## The server

Install makeplay (`cargo install --locked --path crates/makeplay`, or copy a binary built
elsewhere; to replace a running one, copy it under another name and rename it over the
old one, since copying over it fails with "Text file busy").

Create the shared token and add the coordinator to the configuration
(`~/.config/makeplay/makeplay.toml`):

```sh
openssl rand -hex 24 > ~/.config/makeplay/worker-token
chmod 600 ~/.config/makeplay/worker-token
```

```toml
[coordinator]
listen = "0.0.0.0:8740"       # keep it to your home network
token_file = "worker-token"   # next to makeplay.toml
local_jobs = 0                # conversions run in workers only
```

Open port 8740 to your network only, never to the internet: the token is its only
protection. With iptables, for a `192.168.0.0/24` network:

```sh
sudo iptables -A INPUT -p tcp -s 192.168.0.0/24 --dport 8740 -j ACCEPT
```

(and the same rule in your saved rules, e.g. `/etc/iptables/rules.v4`).

Install the services: the coordinator from `contrib/makeplay.service` with
`contrib/makeplay-coordinator.conf` as a drop-in, and a worker from
`contrib/makeplay-worker.service` with `contrib/makeplay-worker-background.conf`. The
steps are in each file's comments. Then:

```sh
systemctl --user daemon-reload
systemctl --user restart makeplay
systemctl --user enable --now makeplay-worker
```

## The PC

The PC needs FFmpeg with libx264 and libass, and the common fonts (`fonts-liberation` on
Debian and Ubuntu, `ttf-liberation` on Arch). Install makeplay, then:

```sh
mkdir -p ~/.config/systemd/user ~/.config/makeplay
cp contrib/makeplay-worker.service ~/.config/systemd/user/
scp <server>:.config/makeplay/worker-token ~/.config/makeplay/
chmod 600 ~/.config/makeplay/worker-token
echo MAKEPLAY_SERVER=http://<server>:8740 > ~/.config/makeplay/worker.env
systemctl --user daemon-reload
systemctl --user enable --now makeplay-worker
```

The worker runs whenever you're logged in, at a lower priority than your desktop.

## What's happening

`makeplay status` on the server shows each profile's records and what the workers are
doing:

```
livingroom -> /srv/data/devices/rp3
  up to date    540   (312 linked, 228 converted)
  to do          93   (makeplay status --todo)
  failed          0

left to convert: 93 (1d 13h of video)
  ~1d 9h with pc and server   (alone: pc ~1d 14h, server ~5d 2h)
busy for 3d 2h: 41 converted, 16h 5m of video (pc 29, server 12)
all time: 412 converted, 6d 3h of video, busy 9d 4h in total; work: server 8d 20h, pc 2d 6h

workers
  pc          Fire Force - S01E04 - The Hero and the Princess        43%  ~12m 0s left
  server      Fire Force - S01E03 - The Rookie Fire Soldier Games    11%  ~3h 5m left
  waiting: 6   next: Fire Force - S01E05 …, …
```

A running job's time left appears after about half a minute of converting. Workers older
than the coordinator show only how long they've been running.

The estimate for everything left comes from each worker's measured speed in the history
of finished conversions (ADR-0015). It counts only connected workers, and names those
without a finished conversion yet. To start it off with earlier conversions:

```sh
journalctl --user -u makeplay -o short-unix | makeplay history import
```

## Reading the logs

`journalctl --user -u makeplay -f` on the server:

| Line | Meaning |
|------|---------|
| `worker pc connected` / `disconnected` | A worker came or went. `(no contact)`: it went silent (switched off). |
| `<video>: <profile> transcode ...` | The video needs converting and is queued. |
| `<video>: <profile>: converting on pc` | A worker took it. No such line yet: it's waiting for a free worker. |
| `… converted on pc in 25m 10s -> …` | Done. |
| `pc is still converting it (from before the restart)` | After a restart: a worker carried on. |
| `worker pc: Arial falls back to …` | The worker lacks fonts or libass; it only gets jobs it can do until fixed and restarted. |
| `on pc: "<font>" was drawn with …` | A font in burned-in subtitles was replaced: check that episode. |
| `failed on pc (…), trying another worker` | A worker's FFmpeg failed; another one tries. |

On a worker, `journalctl --user -u makeplay-worker -f` shows `converting …`, `done in …`,
outages of the coordinator, and any `problem:` found at startup.
