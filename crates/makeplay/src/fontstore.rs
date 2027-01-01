//! The font store (ADR-0016): every font attached to a video in the library, kept by
//! content, so a job can be given fonts its own release forgot but its siblings have.
//!
//! - `<config dir>/font-store/`: the fonts, named by a hash of their content (two files
//!   with the same name but different content are both kept; identical files once), and
//!   `index.json` with each font's families and style and which videos had it.
//! - `<config dir>/fonts/`: fonts you add yourself. They rank above everything found.
//!
//! Fonts are in the MKV header, so learning a video's fonts reads only its start.

use crate::job::dump_fonts;
use crate::run::SourceId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// One font: its families (a font may have several names) and style.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FontInfo {
    pub families: Vec<String>,
    /// 400 regular, 700 bold (fontconfig's scale mapped to CSS weights).
    pub weight: u32,
    pub italic: bool,
    pub ext: String,
}

impl FontInfo {
    /// The (family, bold, italic) slots it fills, families normalized.
    fn slots(&self) -> impl Iterator<Item = (String, bool, bool)> + '_ {
        self.families
            .iter()
            .map(move |f| (normalize(f), self.weight >= 600, self.italic))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Seen {
    source: Option<SourceId>,
    /// Hashes of the fonts attached to it.
    fonts: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Index {
    fonts: BTreeMap<String, FontInfo>,
    /// Videos, by path in the library.
    videos: BTreeMap<String, Seen>,
}

pub struct FontStore {
    dir: PathBuf,
    user_dir: PathBuf,
    library: PathBuf,
    index: Index,
    changed: bool,
}

/// Lowercase letters and digits: "Cabin F" and "CabinF" match.
pub fn normalize(family: &str) -> String {
    family
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

/// A stable 64-bit hash of a file's content (FNV-1a), with its size.
fn content_hash(path: &Path) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in &data {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{h:016x}-{}", data.len()))
}

/// Families, weight and slant of a font file (fc-scan); `None` if it isn't a font.
pub fn scan_font(path: &Path) -> Option<FontInfo> {
    let out = Command::new("fc-scan")
        .args(["--format", "%{family}|%{weight}|%{slant}\n"])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?;
    let mut parts = line.split('|');
    let families: Vec<String> = parts
        .next()?
        .split(',')
        .map(|f| f.trim().to_owned())
        .filter(|f| !f.is_empty())
        .collect();
    if families.is_empty() {
        return None;
    }
    // fontconfig weights: 80 regular, 200 bold; slants: 0 roman, 100 italic, 110 oblique
    let fc_weight: f64 = parts.next()?.trim().parse().ok()?;
    let slant: f64 = parts.next()?.trim().parse().ok()?;
    let weight = if fc_weight >= 180.0 {
        700
    } else if fc_weight >= 100.0 {
        500
    } else {
        400
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("ttf")
        .to_ascii_lowercase();
    Some(FontInfo {
        families,
        weight,
        italic: slant > 0.0,
        ext,
    })
}

impl FontStore {
    /// The store next to the configuration (the history file's folder).
    pub fn open(config_dir: &Path, library: &Path) -> Self {
        let dir = config_dir.join("font-store");
        let index = std::fs::read_to_string(dir.join("index.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        FontStore {
            dir,
            user_dir: config_dir.join("fonts"),
            library: library.to_path_buf(),
            index,
            changed: false,
        }
    }

    fn rel(&self, video: &Path) -> String {
        video
            .strip_prefix(&self.library)
            .unwrap_or(video)
            .to_string_lossy()
            .into_owned()
    }

    /// Learn the fonts attached to `video`, unless already known for this version of it.
    pub fn learn(&mut self, video: &Path) {
        let Ok(id) = SourceId::of(video) else { return };
        let key = self.rel(video);
        if self
            .index
            .videos
            .get(&key)
            .is_some_and(|s| s.source.as_ref() == Some(&id))
        {
            return;
        }
        let tmp = std::env::temp_dir().join(format!(
            "makeplay-fontstore-{}-{}",
            std::process::id(),
            self.index.videos.len()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut hashes = Vec::new();
        if dump_fonts(&video.to_string_lossy(), &[], &tmp).is_ok() {
            let _ = std::fs::create_dir_all(&self.dir);
            for e in std::fs::read_dir(&tmp).into_iter().flatten().flatten() {
                let path = e.path();
                let Some(hash) = content_hash(&path) else {
                    continue;
                };
                if !self.index.fonts.contains_key(&hash) {
                    let Some(info) = scan_font(&path) else {
                        continue; // not a font (a cover picture, say)
                    };
                    let stored = self.dir.join(format!("{hash}.{}", info.ext));
                    if std::fs::copy(&path, &stored).is_err() {
                        continue;
                    }
                    self.index.fonts.insert(hash.clone(), info);
                }
                hashes.push(hash);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
        hashes.sort();
        hashes.dedup();
        self.index.videos.insert(
            key,
            Seen {
                source: Some(id),
                fonts: hashes,
            },
        );
        self.changed = true;
    }

    /// Write the index if anything was learned.
    pub fn save(&mut self) {
        if !self.changed {
            return;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        let tmp = self.dir.join("index.json.tmp");
        let text = serde_json::to_string(&self.index).expect("serializes");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, self.dir.join("index.json"));
        }
        self.changed = false;
    }

    /// Fonts you added yourself, with their info.
    fn user_fonts(&self) -> Vec<(PathBuf, FontInfo)> {
        let mut out: Vec<(PathBuf, FontInfo)> = std::fs::read_dir(&self.user_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .filter_map(|p| scan_font(&p).map(|i| (p, i)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Fonts to give a job converting `video`, beyond its own attachments: for every
    /// (family, bold, italic) the video doesn't attach a font family for, one font, from
    /// your own folder first, then from videos in the same folder, then the same show
    /// (the folder above), the most recently learned first. Learns the siblings first.
    pub fn extra_fonts(&mut self, video: &Path) -> Vec<PathBuf> {
        let dir = video.parent().unwrap_or(Path::new("."));
        let show = dir.parent();
        // videos whose fonts may help: the same folder, then the show's other folders
        let mut near: Vec<PathBuf> = Vec::new();
        let mut far: Vec<PathBuf> = Vec::new();
        let is_video = |p: &Path| crate::library::is_video(p);
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p != video && p.is_file() && is_video(&p) {
                near.push(p);
            }
        }
        if let Some(show) = show.filter(|s| s.starts_with(&self.library) && *s != self.library) {
            for season in std::fs::read_dir(show).into_iter().flatten().flatten() {
                let s = season.path();
                if s == dir || !s.is_dir() {
                    continue;
                }
                for e in std::fs::read_dir(&s).into_iter().flatten().flatten() {
                    let p = e.path();
                    if p.is_file() && is_video(&p) {
                        far.push(p);
                    }
                }
            }
        }
        self.learn(video);
        for p in near.iter().chain(&far) {
            self.learn(p);
        }
        self.save();

        // families the video attaches itself: its own fonts win
        let own: BTreeSet<String> = self
            .index
            .videos
            .get(&self.rel(video))
            .into_iter()
            .flat_map(|s| &s.fonts)
            .filter_map(|h| self.index.fonts.get(h))
            .flat_map(|f| f.families.iter().map(|x| normalize(x)))
            .collect();
        let mut taken: BTreeSet<(String, bool, bool)> = BTreeSet::new();
        let mut chosen = Vec::new();
        let mut consider = |path: PathBuf, info: &FontInfo, chosen: &mut Vec<PathBuf>| {
            let slots: Vec<_> = info
                .slots()
                .filter(|(f, _, _)| !own.contains(f))
                .filter(|s| !taken.contains(s))
                .collect();
            if slots.is_empty() {
                return;
            }
            taken.extend(slots);
            chosen.push(path);
        };
        for (path, info) in self.user_fonts() {
            consider(path, &info, &mut chosen);
        }
        for group in [&near, &far] {
            // most recently changed videos first
            let mut videos: Vec<&PathBuf> = group.iter().collect();
            videos.sort_by_key(|p| {
                std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok())
            });
            for v in videos {
                let hashes = self
                    .index
                    .videos
                    .get(&self.rel(v))
                    .map(|s| s.fonts.clone())
                    .unwrap_or_default();
                for h in hashes {
                    if let Some(info) = self.index.fonts.get(&h).cloned() {
                        let path = self.dir.join(format!("{h}.{}", info.ext));
                        consider(path, &info, &mut chosen);
                    }
                }
            }
        }
        chosen
    }

    /// Whether a job for `video` would get a font of `family`: from your own folder or
    /// the fonts of its show (what [`extra_fonts`](Self::extra_fonts) gives).
    pub fn provides(&mut self, video: &Path, family: &str) -> bool {
        let wanted = normalize(family);
        self.extra_fonts(video)
            .iter()
            .filter_map(|p| scan_font(p))
            .any(|f| f.families.iter().any(|x| normalize(x) == wanted))
    }
}

/// Whether a conversion of `video` could now find `family`: installed on this machine,
/// or given to its jobs from the store.
pub fn available(video: &Path, family: &str, store: &mut FontStore) -> bool {
    crate::fonts::installed(family) || store.provides(video, family)
}
