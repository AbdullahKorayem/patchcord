//! Settings saved between runs, including this PC's identity key.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io, path::PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    /// X25519 private key (hex). Identifies this PC to the others.
    pub private_key: String,
    pub name: String,
    pub save_to: PathBuf,
    /// Public key (hex) -> name of PCs whose files are accepted without asking.
    #[serde(default)]
    pub trusted: BTreeMap<String, String>,
    /// Path of the .exe the firewall rule was added for.
    #[serde(default)]
    pub firewall_done_for: String,
    /// None follows the system.
    #[serde(default)]
    pub dark: Option<bool>,
}

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PATCHCORD_DIR") {
        return d.into();
    }
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
    base.unwrap_or_else(std::env::temp_dir).join("Patchcord")
}

fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

impl Config {
    pub fn load() -> io::Result<Config> {
        let file = dir().join("config.json");
        match fs::read(&file) {
            Ok(bytes) => {
                if let Ok(c) = serde_json::from_slice::<Config>(&bytes) {
                    if unhex(&c.private_key).is_some() {
                        return Ok(c);
                    }
                }
                // Keep a damaged file for inspection and start again.
                let _ = fs::rename(&file, dir().join("config.damaged.json"));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| io::Error::other(e.to_string()))?;
        let c = Config {
            private_key: hex(&key),
            name: crate::platform::computer_name(),
            save_to: home().join("Downloads").join("Patchcord"),
            trusted: BTreeMap::new(),
            firewall_done_for: String::new(),
            dark: None,
        };
        c.save()?;
        Ok(c)
    }

    pub fn save(&self) -> io::Result<()> {
        let d = dir();
        fs::create_dir_all(&d)?;
        let tmp = d.join("config.json.tmp");
        let _ = fs::remove_file(&tmp);
        let mut new = fs::OpenOptions::new();
        new.write(true).create_new(true);
        // The key in it is only for this user. On Windows the folder already is.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
        io::Write::write_all(&mut new.open(&tmp)?, &serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, d.join("config.json"))
    }

    pub fn key(&self) -> [u8; 32] {
        unhex(&self.private_key).expect("checked in load")
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}
