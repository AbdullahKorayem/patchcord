//! A small text log, so a problem can be explained afterwards. It stays on this PC.
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

static LOCK: Mutex<()> = Mutex::new(());

pub fn path() -> PathBuf {
    crate::config::dir().join("log.txt")
}

pub fn write(line: impl AsRef<str>) {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = path();
    // Starts a new file at 1 MB and keeps the one before it.
    if fs::metadata(&p).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = fs::rename(&p, p.with_file_name("log.old.txt"));
    }
    let _ = fs::create_dir_all(crate::config::dir());
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
        let s = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let _ = writeln!(f, "{} UTC  {}\r", stamp(s), line.as_ref());
    }
}

/// Seconds since 1970 as "2026-12-28 16:25:03".
fn stamp(s: u64) -> String {
    let (days, t) = ((s / 86400) as i64, s % 86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y}-{m:02}-{d:02} {:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::stamp(0), "1970-01-01 00:00:00");
        assert_eq!(super::stamp(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(super::stamp(1_798_475_103), "2026-12-28 16:25:03");
    }
}
