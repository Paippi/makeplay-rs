//! Finding videos in the library and naming their outputs.

use std::path::{Path, PathBuf};

/// File extensions treated as videos.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "mov", "avi", "ts", "m2ts", "webm", "mpg", "mpeg", "wmv", "flv",
];

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Subtitle files makeplay can use next to a video (canplay's sidecar formats).
pub fn is_subtitle(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["srt", "ass", "ssa", "vtt"].contains(&e.to_ascii_lowercase().as_str()))
}

/// All videos under `library`, sorted, skipping hidden files and folders and the `exclude`d
/// folders (the profiles' output directories). Symlinked folders aren't followed.
pub fn scan(library: &Path, exclude: &[PathBuf]) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut dirs = vec![library.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') || exclude.contains(&path) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && is_video(&path) {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Names of the files next to `video`, for finding its subtitle sidecars.
pub fn siblings(video: &Path) -> Vec<String> {
    let dir = video
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Where the output for `video` goes: the same relative path under `output_dir`, with
/// `extension`. `dir_b/sub/bar.mkv` -> `<output_dir>/dir_b/sub/bar.mp4`.
pub fn output_path(library: &Path, output_dir: &Path, video: &Path, extension: &str) -> PathBuf {
    let rel = video.strip_prefix(library).unwrap_or(video);
    output_dir.join(rel).with_extension(extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_and_names() {
        let root = std::env::temp_dir().join(format!("makeplay-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in [
            "a/foo.mkv",
            "a/foo.en.srt",
            "b/sub/bar.MP4",
            "rp3/a/foo.mp4",
            ".hidden/x.mkv",
            "notes.txt",
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }

        let found = scan(&root, &[root.join("rp3")]).unwrap();
        let rel: Vec<_> = found
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_owned())
            .collect();
        assert_eq!(rel, [Path::new("a/foo.mkv"), Path::new("b/sub/bar.MP4")]);

        assert_eq!(
            output_path(&root, &root.join("rp3"), &found[1], "mp4"),
            root.join("rp3/b/sub/bar.mp4")
        );
        assert!(siblings(&found[0]).contains(&"foo.en.srt".to_owned()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
