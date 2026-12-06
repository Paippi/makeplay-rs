# willplay

Keep a video library playable on your devices. For every video and every device you
configure, willplay asks [canplay](https://github.com/Paippi/canplay-rs) whether the device
plays it as it is. Videos that play are linked into the device's folder; the rest are
converted with FFmpeg, re-encoding only what needs it, with the right audio track and
subtitles.

**Status:** early. `willplay plan` shows what would be done; running conversions and
watching the library are next.

## Try it

```
cp willplay.example.toml willplay.toml   # set library and profiles
cargo run --release -p willplay -- plan
cargo run --release -p willplay -- plan --commands movie.mkv
```

```
movies/action60.mkv
  livingroom (raspberry-pi-3): transcode -> rp3/movies/action60.mkv
    video     encode #0 (h264) as H.264 1920x1080 at 30.000 fps, crf 19 slower, level 4.2, 4 refs, max 5.0 Mbps
    audio     copy #1 (dts, und)
    why       1920x1080 at 60.000 fps exceeds the device's limits
movies/plays.mp4
  livingroom (raspberry-pi-3): plays as it is -> link rp3/movies/plays.mp4
```

Needs `ffprobe` (and later `ffmpeg`) on the `PATH`.

## Layout

- `crates/willplay-plan`: decides how to convert a video, from canplay's results; pure
  and fully tested.
- `crates/willplay`: the program: configuration, library scanning, and running.
- `docs/adr`: architecture decision records.
