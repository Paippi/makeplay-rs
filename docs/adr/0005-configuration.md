# 0005. Configuration: profiles of device, choices and encoding

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Owners need to say which devices to prepare files for, which tracks they want and how
files are encoded. canplay separates device capabilities from preferences
(canplay ADR-0009) and ships a catalog of devices (canplay ADR-0011).

## Decision

One TOML file, `makeplay.toml` by default (or `--config`, or `MAKEPLAY_CONFIG`), with the
library path and named **profiles**. Each profile has:

- `device`: a canplay catalog id (`"raspberry-pi-3+kodi"`), `{ file = "device.toml" }`, or an
  inline device profile,
- `output_dir`: relative to the library or absolute; profiles may not share one,
- `audio`: an optional preferred `language`, else the original-language track,
- `subtitles`: `languages` in order of preference, acceptable `variants` in order,
  `burn` to always burn in, and `prefer_external`,
- `encode`: `crf`, `preset`, `audio_bitrate` (per two channels), `max_audio_channels`,
  `container`, and `prefer` (`resolution` or `frame_rate`, see ADR-0004).

Paths (`library`, `output_dir`, device files) may start with `~` for the home folder, so
configurations don't need a user name and work for anyone. Relative paths are relative to
the configuration file (`library`) or the library (`output_dir`).

Unknown keys, devices, variants, containers and preferences are errors when the file is
loaded.

## Alternatives considered

- **Command-line options only:** unworkable for several devices.
- **Global encode settings:** devices on slow links may want different quality settings.

## Consequences

- One file describes every device in the household.
- The same profile structure can later be served by a coordinator to its workers.
