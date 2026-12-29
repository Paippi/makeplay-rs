# 0014. Checking fonts and encoders

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

Burned-in subtitles depend on the machine that renders them. When a font the subtitles
name is missing, libass draws the text with another font and FFmpeg succeeds: the output
looks wrong (wider text running off the screen) and nothing is logged. Releases usually
attach their special fonts but rely on common ones (Arial) being installed. With several
workers (ADR-0012), one machine missing a package quietly spoils every episode it
converts, and the coordinator can't tell. A worker whose FFmpeg lacks libx264 or libass
does fail, and its jobs fall back to the coordinator, but only after the attempt.

## Decision

**A check at startup.** `makeplay watch` and `makeplay worker` check their machine:

- FFmpeg has the libx264 encoder and the `subtitles` filter (libass).
- `fc-match` resolves Arial, Times New Roman and Courier New to those fonts or to
  metric-compatible stand-ins (Liberation, Croscore), which lay text out the same.

Problems are logged. A worker also reports what it lacks with every request for a job,
and the coordinator logs it once and offers that worker only jobs that don't need it: no
burning without libass and fonts, no H.264 encoding without libx264. A job a waiting
worker can't take isn't held back for it. Fixing the machine takes a worker restart.

**A check after each burn.** Conversions that burn in subtitles log at info level with
level tags, which includes libass's choice for each font asked for. Afterwards, each
choice is compared with the request: the chosen file's families (fc-scan, or the
extracted attached fonts for fonts loaded from memory) must include the requested
family or a metric-compatible stand-in. Substitutions and characters no font has are
logged by the coordinator, with the machine that converted:
`Fire Force S01E03.mkv: livingroom: on putkiboxi: "New Press" was drawn with DejaVu Sans`.
Only warnings and errors from the log are used for failure messages.

The output is kept either way: a substitution is often harmless (a font that only
differs in name), and the log says which episodes to look at.

## Alternatives considered

- **Bundling fonts with makeplay:** licensing, and it doesn't cover fonts releases
  name but don't attach other than the common ones.
- **Failing a job on any substitution:** false alarms (fonts installed under a
  different family name) would block conversions.
- **A separate rendering pass to check fonts:** costs another read of the subtitles;
  the conversion's own log has the same information.

## Consequences

- A worker without fonts still helps with everything else, and the log says what to
  install.
- The coordinator's own problems are only logged; it still converts its share.
- Logs of burning conversions are larger (FFmpeg's info lines), but only the font choices
  and the last errors are kept.
