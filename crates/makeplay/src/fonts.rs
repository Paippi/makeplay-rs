//! Catching missing fonts and encoders.
//!
//! Burning in styled subtitles quietly goes wrong when a font is missing: libass draws
//! the text with another font, and FFmpeg succeeds. Two checks catch it:
//!
//! - [`check`], when makeplay starts: FFmpeg has libx264 and libass, and the common fonts
//!   subtitles name without attaching (Arial, Times New Roman, Courier New) resolve to
//!   themselves or metric-compatible stand-ins. A worker reports what it lacks, and the
//!   coordinator doesn't give it jobs that need it.
//! - [`substitutions`], after each conversion that burns subtitles: libass's font
//!   choices, from FFmpeg's log, compared with the fonts the subtitles asked for.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// Something a conversion may need that a machine lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lack {
    /// FFmpeg's H.264 encoder.
    Libx264,
    /// FFmpeg's `subtitles` filter (libass), for burning in subtitles.
    Libass,
    /// Common fonts or stand-ins for them, for burning in subtitles.
    Fonts,
}

/// A problem found by [`check`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    pub lack: Lack,
    pub message: String,
}

/// Fonts subtitles often name without attaching them, and metric-compatible stand-ins
/// (same widths, so text lays out the same).
const STAND_INS: &[(&str, &[&str])] = &[
    ("Arial", &["Liberation Sans", "Arimo", "Helvetica"]),
    ("Helvetica", &["Liberation Sans", "Arimo", "Arial"]),
    ("Times New Roman", &["Liberation Serif", "Tinos"]),
    ("Courier New", &["Liberation Mono", "Cousine"]),
];

/// The common fonts checked at startup.
const COMMON: &[&str] = &["Arial", "Times New Roman", "Courier New"];

const INSTALL: &str = "install fonts-liberation (Debian, Ubuntu) or ttf-liberation (Arch)";

/// Lowercase letters and digits only: "New Press" and "NewPress-Regular" compare.
fn norm(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether a font of family `got` is an acceptable rendering of `wanted`.
fn acceptable(wanted: &str, got: &str) -> bool {
    let (w, g) = (norm(wanted), norm(got));
    if w.is_empty() || w == g {
        return true;
    }
    STAND_INS
        .iter()
        .filter(|(name, _)| norm(name) == w)
        .any(|(_, ok)| ok.iter().any(|o| norm(o) == g))
}

fn output(cmd: &mut Command) -> Option<String> {
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What this machine lacks for converting.
pub fn check() -> Vec<Problem> {
    let mut problems = Vec::new();
    let ffmpeg = |what: &str| output(Command::new("ffmpeg").args(["-hide_banner", what]));
    match ffmpeg("-encoders") {
        None => problems.push(Problem {
            lack: Lack::Libx264,
            message: "can't run ffmpeg".into(),
        }),
        Some(list)
            if !list
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some("libx264")) =>
        {
            problems.push(Problem {
                lack: Lack::Libx264,
                message: "ffmpeg has no libx264 encoder".into(),
            })
        }
        Some(_) => {}
    }
    let filters = ffmpeg("-filters").unwrap_or_default();
    if !filters
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some("subtitles"))
    {
        problems.push(Problem {
            lack: Lack::Libass,
            message: "ffmpeg has no subtitles filter (libass), so it can't burn in subtitles"
                .into(),
        });
    }
    for font in COMMON {
        let family = output(Command::new("fc-match").args(["-f", "%{family}", font]));
        let message = match family {
            None => {
                problems.push(Problem {
                    lack: Lack::Fonts,
                    message: "fontconfig (fc-match) not found".into(),
                });
                break;
            }
            Some(f) if f.split(',').any(|f| acceptable(font, f)) => continue,
            Some(f) => format!(
                "{font} falls back to {}; {INSTALL}",
                f.split(',').next().unwrap_or(&f)
            ),
        };
        problems.push(Problem {
            lack: Lack::Fonts,
            message,
        });
    }
    problems
}

/// Whether `family` (or a metric-compatible stand-in) is installed on this machine.
pub fn installed(family: &str) -> bool {
    output(Command::new("fc-match").args(["-f", "%{family}", family]))
        .is_some_and(|f| f.split(',').any(|f| acceptable(family, f)))
}

/// The font family a [`substitutions`] warning says was missing, if it's about one.
pub fn missing_family(warning: &str) -> Option<String> {
    let rest = warning.strip_prefix('"')?;
    let (family, rest) = rest.split_once('"')?;
    rest.contains(" was drawn with ").then(|| family.to_owned())
}

/// What a job needs, judged by its FFmpeg arguments.
pub fn needs<'a>(args: impl IntoIterator<Item = &'a String>) -> Vec<Lack> {
    let (mut x264, mut burn) = (false, false);
    for a in args {
        x264 |= a == "libx264";
        burn |= a.contains("subtitles=");
    }
    let mut needs = Vec::new();
    if x264 {
        needs.push(Lack::Libx264);
    }
    if burn {
        needs.extend([Lack::Libass, Lack::Fonts]);
    }
    needs
}

/// Families of the font file at `path` (fc-scan), if it is one.
fn families(path: &Path) -> Option<Vec<String>> {
    if !path.is_file() {
        return None;
    }
    let out = output(
        Command::new("fc-scan")
            .args(["--format", "%{family}\n"])
            .arg(path),
    )?;
    Some(
        out.lines()
            .flat_map(|l| l.split(','))
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
            .collect(),
    )
}

/// Fonts that libass replaced with something else, and characters no font had, from
/// FFmpeg's log of a conversion that burned in subtitles (with `-loglevel level+info`).
/// `fonts` is where the video's attached fonts were extracted.
pub fn substitutions(log: &str, fonts: &Path) -> Vec<String> {
    // (family, weight, italic) asked for -> (file, PostScript name) used
    let mut chosen: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    let mut missing: BTreeMap<String, String> = BTreeMap::new();
    for line in log.lines() {
        // fontselect: (Arial, 400, 0) -> /usr/share/fonts/.../LiberationSans-Regular.ttf, 0, LiberationSans
        if let Some(rest) = line.split("fontselect: (").nth(1)
            && let Some((request, result)) = rest.split_once(") -> ")
        {
            let mut fields = request.split(", ");
            let family = fields.next().unwrap_or(request).trim_start_matches('@');
            let weight: u32 = fields.next().and_then(|w| w.parse().ok()).unwrap_or(400);
            let italic = fields.next().is_some_and(|i| i != "0");
            let style = match (weight >= 600, italic) {
                (false, false) => "",
                (true, false) => " (bold)",
                (false, true) => " (italic)",
                (true, true) => " (bold italic)",
            };
            let parts: Vec<&str> = result.rsplitn(3, ", ").collect();
            if let [ps_name, _, path] = parts[..] {
                chosen
                    .entry((family.to_owned(), style.to_owned()))
                    .or_insert((path.trim().to_owned(), ps_name.trim().to_owned()));
            }
        }
        // fontselect: failed to find any fallback with glyph 0x3042 for font: (Arial, 400, 0)
        if let Some(rest) = line.split("failed to find any fallback with glyph ").nth(1) {
            let glyph = rest.split_whitespace().next().unwrap_or_default();
            let family = rest
                .split("for font: (")
                .nth(1)
                .and_then(|r| r.split(", ").next())
                .unwrap_or("?");
            missing
                .entry(format!("{glyph}/{family}"))
                .or_insert_with(|| {
                    let code = u32::from_str_radix(glyph.trim_start_matches("0x"), 16)
                        .map(|c| format!("U+{c:04X}"))
                        .unwrap_or_else(|_| glyph.to_owned());
                    format!("no font has character {code} (asked for in \"{family}\")")
                });
        }
    }

    if chosen.is_empty() && missing.is_empty() {
        return Vec::new();
    }
    // Attached fonts are loaded from memory; their log line names no file, so map
    // PostScript names of the extracted files to their families.
    let mut attached: BTreeMap<String, Vec<String>> = BTreeMap::new();
    {
        for e in std::fs::read_dir(fonts).into_iter().flatten().flatten() {
            let p = e.path();
            let Some(out) = output(
                Command::new("fc-scan")
                    .args(["--format", "%{postscriptname}|%{family}\n"])
                    .arg(&p),
            ) else {
                continue;
            };
            for line in out.lines() {
                if let Some((ps, fam)) = line.split_once('|') {
                    attached
                        .entry(norm(ps))
                        .or_default()
                        .extend(fam.split(',').map(|f| f.trim().to_owned()));
                }
            }
        }
    }

    let mut found = Vec::new();
    for ((wanted, style), (path, ps_name)) in chosen {
        let fams = families(Path::new(&path))
            .or_else(|| attached.get(&norm(ps_name.as_str())).cloned())
            .unwrap_or_else(|| vec![ps_name.clone()]);
        let fine = fams.iter().any(|f| acceptable(&wanted, f))
            // no family known: accept a PostScript name made from the family
            || norm(&ps_name).starts_with(&norm(&wanted));
        if !fine {
            let used = fams.first().cloned().unwrap_or(ps_name);
            found.push(format!("\"{wanted}\"{style} was drawn with {used}"));
        }
    }
    found.extend(missing.into_values());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_families() {
        assert_eq!(
            missing_family("\"Cabin F\" (bold) was drawn with DejaVu Sans").as_deref(),
            Some("Cabin F")
        );
        assert_eq!(
            missing_family("no font has character U+3042 (asked for in \"Arial\")"),
            None
        );
    }

    #[test]
    fn stand_ins_are_acceptable() {
        assert!(acceptable("Arial", "Liberation Sans"));
        assert!(acceptable("arial", "Arial"));
        assert!(acceptable("Times New Roman", "Tinos"));
        assert!(!acceptable("Arial", "DejaVu Sans"));
        assert!(!acceptable("New Press", "Liberation Sans"));
    }

    #[test]
    fn needs_follow_the_arguments() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(needs(&args(&["-c:v", "copy"])), []);
        assert_eq!(needs(&args(&["-c:v", "libx264"])), [Lack::Libx264]);
        assert_eq!(
            needs(&args(&[
                "[0:0]subtitles=filename=s.ass[v]",
                "-c:v",
                "libx264"
            ])),
            [Lack::Libx264, Lack::Libass, Lack::Fonts]
        );
    }

    #[test]
    fn substitutions_are_found_in_the_log() {
        let has_fc = Command::new("fc-scan").arg("--version").output().is_ok();
        let work = std::env::temp_dir().join(format!("makeplay-fonts-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        let log = "\
[Parsed_subtitles_0 @ 0x1] [info] fontselect: (Arial, 400, 0) -> /nonexistent/LiberationSans-Regular.ttf, 0, LiberationSans
[Parsed_subtitles_0 @ 0x1] [info] fontselect: (Arial, 700, 0) -> /nonexistent/x.ttf, 0, DejaVuSans-Bold
[Parsed_subtitles_0 @ 0x1] [info] fontselect: (New Press, 400, 0) -> NewPress, 0, NewPress
[Parsed_subtitles_0 @ 0x1] [info] fontselect: (Fire Title, 400, 0) -> /nonexistent/Inter-Bold.otf, 0, Inter-Bold
[Parsed_subtitles_0 @ 0x1] [info] fontselect: (@Gothic, 400, 0) -> /nonexistent/g.ttf, 0, Gothic-Regular
[Parsed_subtitles_0 @ 0x1] [info] fontselect: failed to find any fallback with glyph 0x3042 for font: (Arial, 400, 0)
[Parsed_subtitles_0 @ 0x1] [info] fontselect: failed to find any fallback with glyph 0x3042 for font: (Arial, 400, 0)
";
        let found = substitutions(log, &work.join("fonts"));
        // the PostScript name stands in for the family of files that don't exist here
        assert_eq!(
            found,
            [
                "\"Arial\" (bold) was drawn with DejaVuSans-Bold",
                "\"Fire Title\" was drawn with Inter-Bold",
                "no font has character U+3042 (asked for in \"Arial\")"
            ],
            "fc-scan available: {has_fc}"
        );
        std::fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    fn substitutions_with_real_fonts() {
        // Needs fontconfig and FFmpeg with libass; Liberation fonts make it meaningful.
        let ok = Command::new("fc-match")
            .args(["-f", "%{family}", "Arial"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("Liberation"));
        let has_libass = check().iter().all(|p| p.lack != Lack::Libass);
        if !ok || !has_libass {
            return;
        }
        let work = std::env::temp_dir().join(format!("makeplay-fonts-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(work.join("fonts")).unwrap();
        // an "attached" font: a system font under another file name
        let liberation_mono = Command::new("fc-match")
            .args(["-f", "%{file}", "Liberation Mono"])
            .output()
            .unwrap();
        let file = String::from_utf8_lossy(&liberation_mono.stdout).into_owned();
        std::fs::copy(&file, work.join("fonts/0-mono.ttf")).unwrap();
        std::fs::write(
            work.join("s.ass"),
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 240\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\
             Style: Sign,Surely Not Installed,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\
             Style: Mono,Liberation Mono,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello\n\
             Dialogue: 0,0:00:00.00,0:00:01.00,Sign,,0,0,0,,Sign\n\
             Dialogue: 0,0:00:00.00,0:00:01.00,Mono,,0,0,0,,Mono\n",
        )
        .unwrap();
        let out = Command::new("ffmpeg")
            .current_dir(&work)
            .args([
                "-hide_banner",
                "-nostdin",
                "-nostats",
                "-loglevel",
                "level+info",
            ])
            .args(["-f", "lavfi", "-i", "color=s=320x240:d=1"])
            .args([
                "-vf",
                "subtitles=filename=s.ass:fontsdir=fonts",
                "-f",
                "null",
                "-",
            ])
            .output()
            .unwrap();
        let found = substitutions(&String::from_utf8_lossy(&out.stderr), &work.join("fonts"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("\"Surely Not Installed\" was drawn with"),
            "{found:?}"
        );
        std::fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    #[ignore = "shows this machine's check"]
    fn this_machine() {
        eprintln!("{:#?}", check());
    }
}
