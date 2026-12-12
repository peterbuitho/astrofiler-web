//! Bitmap pictures (JPG, PNG) in the repository folder. They have no FITS
//! headers, so they are not in the catalogue: the Images page lists them from
//! the disk instead.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Extensions a browser can show, and their content types.
const TYPES: [(&str, &str); 5] = [
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("png", "image/png"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
];

#[derive(Debug, Clone)]
pub struct Picture {
    pub path: PathBuf,
    /// The path below the repository folder.
    pub rel: String,
    /// The object folder it is filed in, if any.
    pub object: String,
    pub modified: Option<SystemTime>,
    pub size: u64,
}

impl Picture {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The folder below the repository folder.
    pub fn folder(&self) -> String {
        match self.rel.rsplit_once('/') {
            Some((dir, _)) => dir.to_string(),
            None => String::new(),
        }
    }

    pub fn date(&self) -> String {
        self.modified
            .map(|t| {
                chrono::DateTime::<chrono::Local>::from(t)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default()
    }
}

/// The content type of a bitmap picture, or None for other files.
pub fn content_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    TYPES.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t)
}

/// Telescope thumbnails are not worth listing.
fn skipped_dir(name: &str) -> bool {
    // Hidden folders and the NAS's own (@eaDir, #recycle).
    name.starts_with(['.', '@', '#']) || name.to_lowercase().contains("thumbnail")
}

/// The object folder of a path below the repository: the folder after
/// Light/Stacked/Calibrate/…, or the first folder.
fn object_of(rel: &Path) -> String {
    let dirs: Vec<String> = rel
        .parent()
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    const TOP: [&str; 6] = ["light", "stacked", "calibrate", "dark", "flat", "bias"];
    match dirs.first() {
        Some(top) if TOP.contains(&top.to_lowercase().as_str()) => {
            dirs.get(1).cloned().unwrap_or_default()
        }
        Some(first) => first.clone(),
        None => String::new(),
    }
    .replace('_', " ")
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<Picture>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(t) = e.file_type() else { continue };
        let path = e.path();
        if t.is_dir() {
            if !skipped_dir(&name) {
                walk(root, &path, out);
            }
        } else if t.is_file()
            && !name.starts_with('.')
            && !name.to_lowercase().contains("_thn.")
            && content_type(&path).is_some()
        {
            let rel_path = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let meta = e.metadata().ok();
            out.push(Picture {
                rel: rel_path.to_string_lossy().replace('\\', "/"),
                object: object_of(&rel_path),
                modified: meta.as_ref().and_then(|m| m.modified().ok()),
                size: meta.map_or(0, |m| m.len()),
                path,
            });
        }
    }
}

/// Every picture under `repo`, by folder and name.
pub fn list(repo: &Path) -> Vec<Picture> {
    let mut out = Vec::new();
    walk(repo, repo, &mut out);
    out.sort_by_key(|p| p.rel.to_lowercase());
    out
}

/// Lowercase, with `_` as a space; and the same without spaces, so "m76"
/// finds "M 76".
fn haystack(s: &str) -> (String, String) {
    let h = s.to_lowercase().replace('_', " ");
    let compact = h.replace(' ', "");
    (h, compact)
}

/// The pictures whose path has every word of one of the comma-separated
/// parts of `q`.
pub fn search(pics: Vec<Picture>, q: &str) -> Vec<Picture> {
    let parts: Vec<Vec<String>> = q
        .split(',')
        .map(|p| p.split_whitespace().map(|w| w.to_lowercase()).collect())
        .filter(|p: &Vec<String>| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return pics;
    }
    pics.into_iter()
        .filter(|p| {
            let (h, compact) = haystack(&p.rel);
            parts.iter().any(|words| {
                // A whole part without spaces ("m 76" → "m76") also counts.
                let joined: String = words.concat();
                compact.contains(&joined) || words.iter().all(|w| h.contains(w.as_str()))
            })
        })
        .collect()
}

/// Sort by "date" (newest first unless `desc` flips it), "name", or else
/// object then path.
pub fn sort(pics: &mut [Picture], by: &str, desc: bool) {
    match by {
        "date" => pics.sort_by_key(|p| std::cmp::Reverse(p.modified)),
        "name" => pics.sort_by_key(|p| p.file_name().to_lowercase()),
        _ => pics.sort_by(|a, b| {
            (a.object.to_lowercase(), a.rel.to_lowercase())
                .cmp(&(b.object.to_lowercase(), b.rel.to_lowercase()))
        }),
    }
    // The date column starts newest first; a second click turns it round.
    if desc != (by == "date") {
        pics.reverse();
    }
}

/// `path` as a picture inside `repo`, or None if it is not one.
pub fn resolve(repo: &Path, path: &str) -> Option<PathBuf> {
    let repo = repo.canonicalize().ok()?;
    let p = Path::new(path).canonicalize().ok()?;
    (p.starts_with(&repo) && p.is_file() && content_type(&p).is_some()).then_some(p)
}

/// A size such as "2.4 MB".
pub fn size_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} kB", (b / 1e3).max(1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_pictures_but_not_thumbnails_or_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        for f in [
            "Stacked/M_76/Seestar/M 76 final.jpg",
            "Light/NGC_7000/b.PNG",
            "Light/NGC_7000/Thumbnail/t.jpg",
            "Light/NGC_7000/a_thn.jpg",
            "Light/NGC_7000/a.fits",
            "#recycle/old.png",
            ".hidden/x.jpg",
        ] {
            let p = repo.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        let pics = list(repo);
        let rels: Vec<&str> = pics.iter().map(|p| p.rel.as_str()).collect();
        assert_eq!(
            rels,
            [
                "Light/NGC_7000/b.PNG",
                "Stacked/M_76/Seestar/M 76 final.jpg"
            ]
        );
        assert_eq!(pics[0].object, "NGC 7000");
        assert_eq!(pics[1].object, "M 76");
        assert_eq!(search(pics.clone(), "m76").len(), 1);
        assert_eq!(search(pics.clone(), "ngc 7000, m 76").len(), 2);
        assert_eq!(search(pics.clone(), "final").len(), 1);
        assert_eq!(search(pics, "nothing").len(), 0);
    }

    #[test]
    fn only_pictures_inside_the_repository_are_served() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.jpg"), b"x").unwrap();
        std::fs::write(repo.join("a.fits"), b"x").unwrap();
        std::fs::write(tmp.path().join("out.jpg"), b"x").unwrap();
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        assert!(resolve(&repo, &s(repo.join("a.jpg"))).is_some());
        assert!(resolve(&repo, &s(repo.join("a.fits"))).is_none());
        assert!(resolve(&repo, &s(repo.join("../out.jpg"))).is_none());
        assert!(resolve(&repo, &s(tmp.path().join("out.jpg"))).is_none());
    }
}
