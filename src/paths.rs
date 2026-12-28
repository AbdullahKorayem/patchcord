//! File names and paths. Everything received from the other PC goes through here,
//! so a sender can never write outside the folder the person picked.
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const PART: &str = ".patchcord-part";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// Path parts below the destination folder.
    pub path: Vec<String>,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: i64,
    pub is_dir: bool,
}

pub struct Scan {
    pub entries: Vec<Entry>,
    /// Real location of each entry, same order.
    pub sources: Vec<PathBuf>,
    pub bytes: u64,
    pub files: u64,
    /// Things that were left out, with the reason.
    pub skipped: Vec<String>,
}

fn top_name(p: &Path) -> Option<String> {
    match p.file_name() {
        Some(n) => n.to_str().map(str::to_owned),
        // A whole drive, for example D:\
        None => {
            let s: String = p.to_string_lossy().chars().filter(|c| c.is_alphanumeric()).collect();
            Some(if s.is_empty() { "Drive".into() } else { format!("Drive {s}") })
        }
    }
}

/// Lists every file under `roots`. Shortcuts to other folders (links) are not followed.
pub fn scan(roots: &[PathBuf], stop: &dyn Fn(u64, u64) -> bool) -> Scan {
    let mut out = Scan { entries: vec![], sources: vec![], bytes: 0, files: 0, skipped: vec![] };
    let mut tops = HashSet::new();
    let mut todo: Vec<(PathBuf, Vec<String>)> = vec![];
    for r in roots {
        let Some(name) = top_name(r) else {
            out.skipped.push(format!("{}: unreadable name", r.display()));
            continue;
        };
        let mut unique = name.clone();
        let mut n = 2;
        while !tops.insert(unique.to_lowercase()) {
            unique = numbered(&name, n);
            n += 1;
        }
        todo.push((r.clone(), vec![unique]));
    }
    todo.reverse();
    while let Some((real, rel)) = todo.pop() {
        if stop(out.files, out.bytes) {
            break;
        }
        let meta = match fs::symlink_metadata(&real) {
            Ok(m) => m,
            Err(e) => {
                out.skipped.push(format!("{}: {}", rel.join("/"), explain(&e)));
                continue;
            }
        };
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
        if meta.is_dir() {
            out.entries.push(Entry { path: rel.clone(), size: 0, modified, is_dir: true });
            out.sources.push(real.clone());
            match fs::read_dir(&real) {
                Ok(rd) => {
                    let mut kids: Vec<_> = rd.flatten().collect();
                    kids.sort_by_key(|k| std::cmp::Reverse(k.file_name()));
                    for k in kids {
                        match k.file_name().to_str() {
                            Some(n) if n.ends_with(PART) => {}
                            Some(n) => {
                                let mut r = rel.clone();
                                r.push(n.to_owned());
                                todo.push((k.path(), r));
                            }
                            None => out.skipped.push(format!("{}: unreadable name", k.path().display())),
                        }
                    }
                }
                Err(e) => out.skipped.push(format!("{}: {}", rel.join("/"), explain(&e))),
            }
        } else if meta.is_file() {
            out.bytes += meta.len();
            out.files += 1;
            out.entries.push(Entry { path: rel, size: meta.len(), modified, is_dir: false });
            out.sources.push(real);
        } else {
            out.skipped.push(format!("{}: link, not copied", rel.join("/")));
        }
    }
    out
}

/// Turns a received name into one Windows accepts. Fails if it tries to leave the folder.
pub fn safe_part(name: &str) -> io::Result<String> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "the other computer sent an unsafe file name");
    if name.is_empty() || name == "." || name == ".." || name.len() > 1024 || name.contains(['/', '\\', '\0']) {
        return Err(bad());
    }
    let mut s: String = name.chars().map(|c| if (c as u32) < 32 || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
    if s.ends_with(['.', ' ']) {
        s.push('_');
    }
    let stem = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let numbered_device = |p: &str| {
        stem.strip_prefix(p).is_some_and(|r| r.chars().count() == 1 && r.chars().all(|c| c.is_ascii_digit() || "¹²³".contains(c)))
    };
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || numbered_device("COM")
        || numbered_device("LPT")
    {
        s.insert(0, '_');
    }
    Ok(s)
}

pub fn target(base: &Path, parts: &[String]) -> io::Result<PathBuf> {
    if parts.is_empty() || parts.len() > 512 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the other computer sent an unsafe path"));
    }
    let mut p = base.to_path_buf();
    for part in parts {
        p.push(safe_part(part)?);
    }
    Ok(p)
}

fn numbered(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

pub enum Place {
    /// The same file is already there.
    Have,
    /// Write here. Some of it may already be in the part file.
    Write { file: PathBuf, have: u64 },
}

/// Decides where a file goes. A different file with the same name is never replaced:
/// the new one gets a number instead.
pub fn place(want: &Path, e: &Entry) -> io::Result<Place> {
    let name = want.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_owned();
    for n in 1..10_000 {
        let file = if n == 1 { want.to_path_buf() } else { want.with_file_name(numbered(&name, n)) };
        match fs::symlink_metadata(&file) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let have = fs::metadata(part_of(&file)).map(|m| m.len()).unwrap_or(0);
                return Ok(Place::Write { file, have: if have > e.size { 0 } else { have } });
            }
            Err(err) => return Err(err),
            Ok(m) => {
                let t = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                // FAT and exFAT drives only store even seconds.
                if m.is_file() && m.len() == e.size && (t - e.modified).abs() <= 2 {
                    return Ok(Place::Have);
                }
            }
        }
    }
    Err(io::Error::other("too many files with this name"))
}

pub fn part_of(file: &Path) -> PathBuf {
    let mut n = file.file_name().unwrap_or_default().to_owned();
    n.push(PART);
    file.with_file_name(n)
}

pub fn time_of(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

/// Plain wording for the errors people are likely to meet.
pub fn explain(e: &io::Error) -> String {
    use io::ErrorKind::*;
    #[cfg(windows)]
    match e.raw_os_error() {
        Some(32) | Some(33) => return "open in another program".into(),
        Some(39) | Some(112) => return "the drive is full".into(),
        Some(223) => return "too big for this drive's format (FAT32 stops at 4 GB)".into(),
        Some(225) | Some(226) => return "blocked by antivirus".into(),
        _ => {}
    }
    match e.kind() {
        PermissionDenied => "no permission".into(),
        NotFound => "file not found".into(),
        NotADirectory | AlreadyExists => "a file with the folder's name is in the way".into(),
        StorageFull => "the drive is full".into(),
        FileTooLarge => "too big for this drive's format".into(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escapes() {
        for bad in ["..", ".", "", "a/b", "a\\b", "x\0y", "C:\\x", "../../etc"] {
            assert!(safe_part(bad).is_err(), "{bad:?}");
        }
        assert!(target(Path::new("/d"), &[]).is_err());
    }

    #[test]
    fn fixes_names_windows_refuses() {
        assert_eq!(safe_part("a:b?.txt").unwrap(), "a_b_.txt");
        assert_eq!(safe_part("C:").unwrap(), "C_");
        assert_eq!(safe_part("con").unwrap(), "_con");
        assert_eq!(safe_part("LPT1.txt").unwrap(), "_LPT1.txt");
        assert_eq!(safe_part("COM10").unwrap(), "COM10");
        assert_eq!(safe_part("COM¹").unwrap(), "_COM¹");
        assert_eq!(safe_part("console").unwrap(), "console");
        assert_eq!(safe_part("dots...").unwrap(), "dots..._");
        assert_eq!(safe_part("صور العيد.jpg").unwrap(), "صور العيد.jpg");
    }

    #[test]
    fn numbering() {
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered("folder", 3), "folder (3)");
        assert_eq!(numbered(".env", 2), ".env (2)");
    }

    #[test]
    fn never_replaces_a_different_file() {
        let d = std::env::temp_dir().join(format!("pc-place-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let f = d.join("a.txt");
        fs::write(&f, "old").unwrap();
        let e = Entry { path: vec!["a.txt".into()], size: 9, modified: 1000, is_dir: false };
        match place(&f, &e).unwrap() {
            Place::Write { file, have } => {
                assert_eq!(file, d.join("a (2).txt"));
                assert_eq!(have, 0);
            }
            _ => panic!(),
        }
        fs::write(d.join("a (2).txt"), "123456789").unwrap();
        fs::File::options().write(true).open(d.join("a (2).txt")).unwrap().set_modified(time_of(1000)).unwrap();
        assert!(matches!(place(&f, &e).unwrap(), Place::Have));
        fs::remove_dir_all(&d).unwrap();
    }
}
