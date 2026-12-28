//! Things that differ between Windows and other systems.
use std::{io, net::Ipv4Addr, path::Path};

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum LinkKind {
    Other,
    Wifi,
    Ethernet,
}

/// One network connection of this PC.
#[derive(Clone, Debug)]
pub struct Link {
    pub index: u32,
    pub name: String,
    pub kind: LinkKind,
    pub up: bool,
    /// Bits per second, 0 if unknown.
    pub speed: u64,
    pub v4: Vec<(Ipv4Addr, u8)>,
}

pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, os::windows::process::CommandExt, process::Command, ptr};
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        NetworkManagement::IpHelper::*,
        Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN},
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::{Power::*, Threading::*},
        UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain([0]).collect()
    }

    unsafe fn text(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }

    pub fn computer_name() -> String {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
    }

    pub fn links() -> Vec<Link> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 32 * 1024;
        for _ in 0..4 {
            // u64 elements keep the buffer aligned for the structures inside it.
            let mut buf = vec![0u64; size as usize / 8 + 1];
            let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            let r = unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, ptr::null(), first, &mut size) };
            if r == 111 {
                continue; // buffer too small, `size` now holds the right one
            }
            if r != 0 {
                return vec![];
            }
            let mut out = vec![];
            let mut p = first as *const IP_ADAPTER_ADDRESSES_LH;
            while !p.is_null() {
                let a = unsafe { &*p };
                p = a.Next;
                if a.IfType == 24 {
                    continue; // loopback
                }
                let about = unsafe { text(a.Description) }.to_lowercase();
                let not_a_cable = [
                    "virtual",
                    "hyper-v",
                    "vmware",
                    "tap-",
                    "tunnel",
                    "vpn",
                    "bluetooth",
                    "ndis",
                    "wintun",
                    "wireguard",
                    "loopback",
                ]
                .iter()
                .any(|w| about.contains(w));
                let kind = match a.IfType {
                    _ if not_a_cable => LinkKind::Other,
                    6 => LinkKind::Ethernet,
                    71 => LinkKind::Wifi,
                    _ => LinkKind::Other,
                };
                let mut v4 = vec![];
                let mut u = a.FirstUnicastAddress as *const IP_ADAPTER_UNICAST_ADDRESS_LH;
                while !u.is_null() {
                    let ua = unsafe { &*u };
                    u = ua.Next;
                    let sa = ua.Address.lpSockaddr;
                    if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                        let ip = unsafe { (*(sa as *const SOCKADDR_IN)).sin_addr.S_un.S_addr };
                        v4.push((Ipv4Addr::from(ip.to_ne_bytes()), ua.OnLinkPrefixLength));
                    }
                }
                let v4_index = unsafe { a.Anonymous1.Anonymous.IfIndex };
                out.push(Link {
                    index: if a.Ipv6IfIndex != 0 { a.Ipv6IfIndex } else { v4_index },
                    name: unsafe { text(a.FriendlyName) },
                    kind,
                    up: a.OperStatus == 1,
                    speed: if a.TransmitLinkSpeed == u64::MAX { 0 } else { a.TransmitLinkSpeed },
                    v4,
                });
            }
            return out;
        }
        vec![]
    }

    pub fn free_space(path: &Path) -> Option<u64> {
        // The folder may not exist yet, so ask about the nearest one that does.
        let p = path.ancestors().find(|p| p.is_dir())?;
        let mut free = 0u64;
        let w = wide(p);
        let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, ptr::null_mut(), ptr::null_mut()) };
        (ok != 0).then_some(free)
    }

    /// Stops the PC going to sleep. Applies to the calling thread until turned off.
    pub fn keep_awake(on: bool) {
        unsafe { SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
    }

    pub fn open_folder(p: &Path) {
        let _ = Command::new("explorer").arg(p).spawn();
    }

    /// Asks Windows for permission, then adds the firewall rule for this program.
    /// Returns false if the person said no.
    pub fn request_firewall_rule() -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let (verb, file, args) = (wide("runas"), wide(&exe), wide("--add-firewall-rule"));
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = args.as_ptr();
        info.nShow = SW_HIDE;
        unsafe {
            if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
                return false;
            }
            WaitForSingleObject(info.hProcess, 60_000);
            let mut code = 1u32;
            GetExitCodeProcess(info.hProcess, &mut code);
            CloseHandle(info.hProcess);
            code == 0
        }
    }

    /// Runs in the elevated copy of the program.
    pub fn add_firewall_rule() -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let netsh = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()) + "\\System32\\netsh.exe";
        let run = |args: &[&str]| {
            // raw_arg because netsh wants program="C:\..." and not "program=C:\..."
            let mut c = Command::new(&netsh);
            for a in args {
                c.raw_arg(a);
            }
            c.creation_flags(CREATE_NO_WINDOW).status().is_ok_and(|s| s.success())
        };
        let program = format!("program=\"{}\"", exe.display());
        // Pressing Cancel on Windows' own firewall question leaves a blocking rule, which
        // would win over ours. Failure here only means there was none.
        run(&["advfirewall", "firewall", "delete", "rule", "name=all", &program]);
        run(&["advfirewall", "firewall", "add", "rule", "name=\"Patchcord\"", "dir=in", "action=allow", "profile=any", &program])
    }
}

/// macOS and Linux.
#[cfg(unix)]
mod imp {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        sync::Mutex,
    };

    fn output(program: &str, args: &[&str]) -> String {
        Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    pub fn computer_name() -> String {
        let name =
            if cfg!(target_os = "macos") { output("scutil", &["--get", "ComputerName"]) } else { output("uname", &["-n"]) };
        match name.trim() {
            "" => "Computer".into(),
            n => n.to_owned(),
        }
    }

    pub fn links() -> Vec<Link> {
        let mut out: Vec<Link> = vec![];
        for i in if_addrs::get_if_addrs().unwrap_or_default() {
            if i.is_loopback() {
                continue;
            }
            let pos = out.iter().position(|l| l.name == i.name).unwrap_or_else(|| {
                let (kind, up, speed) = details(&i.name);
                out.push(Link { index: i.index.unwrap_or(0), name: i.name.clone(), kind, up, speed, v4: vec![] });
                out.len() - 1
            });
            if let if_addrs::IfAddr::V4(a) = &i.addr {
                out[pos].v4.push((a.ip, u32::from(a.netmask).count_ones() as u8));
            }
        }
        out
    }

    /// What kind of connection it is, whether something is plugged in, and bits per second.
    #[cfg(not(target_os = "macos"))]
    fn details(name: &str) -> (LinkKind, bool, u64) {
        let dir = format!("/sys/class/net/{name}");
        let read = |f: &str| std::fs::read_to_string(format!("{dir}/{f}")).unwrap_or_default();
        let has = |f: &str| Path::new(&format!("{dir}/{f}")).exists();
        // Real network cards have a device behind them; bridges and VPNs don't. veth is the
        // virtual cable the tests use.
        let kind = if has("wireless") {
            LinkKind::Wifi
        } else if has("device") || read("uevent").contains("veth") || name.starts_with('v') && !name.starts_with("virbr") {
            LinkKind::Ethernet
        } else {
            LinkKind::Other
        };
        (kind, read("operstate").trim() != "down", read("speed").trim().parse::<u64>().unwrap_or(0) * 1_000_000)
    }

    #[cfg(target_os = "macos")]
    fn details(name: &str) -> (LinkKind, bool, u64) {
        use std::{
            collections::HashMap,
            time::{Duration, Instant},
        };
        type Known = HashMap<String, (Instant, (LinkKind, bool, u64))>;
        static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
        static PORTS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let known = known.get_or_insert_with(HashMap::new);
        // These are small programs of macOS, so they aren't started every second.
        if let Some((at, d)) = known.get(name) {
            if at.elapsed() < Duration::from_secs(3) {
                return *d;
            }
        }
        let ports = PORTS.get_or_init(|| output("networksetup", &["-listallhardwareports"]));
        let d = super::mac_details(&super::mac_port(ports, name), &output("ifconfig", &[name]));
        known.insert(name.to_owned(), (Instant::now(), d));
        d
    }

    pub fn free_space(path: &Path) -> Option<u64> {
        use std::os::unix::ffi::OsStrExt;
        let p = path.ancestors().find(|p| p.is_dir())?;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        #[allow(clippy::unnecessary_cast)] // the types differ between systems
        (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
    }

    /// Runs the system's own "stay awake" helper while copies are running.
    pub fn keep_awake(on: bool) {
        static HELPER: Mutex<(u32, Option<Child>)> = Mutex::new((0, None));
        let mut h = HELPER.lock().unwrap_or_else(|e| e.into_inner());
        h.0 = if on { h.0 + 1 } else { h.0.saturating_sub(1) };
        if h.0 == 0 {
            if let Some(mut c) = h.1.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        } else if h.1.is_none() {
            let me = std::process::id().to_string();
            let mut c = if cfg!(target_os = "macos") {
                let mut c = Command::new("caffeinate");
                c.args(["-i", "-w", &me]);
                c
            } else {
                let mut c = Command::new("systemd-inhibit");
                c.args(["--what=sleep", "--who=Patchcord", "--why=Copying files", "tail", "-f", "/dev/null", "--pid", &me]);
                c
            };
            h.1 = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok();
        }
    }

    pub fn open_folder(p: &Path) {
        let _ = Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(p).spawn();
    }
    pub fn request_firewall_rule() -> bool {
        true
    }
    pub fn add_firewall_rule() -> bool {
        true
    }
}

/// The name macOS gives a connection, for example "Wi-Fi" or "USB 10/100/1000 LAN".
#[cfg(any(target_os = "macos", test))]
fn mac_port(ports: &str, device: &str) -> String {
    let mut port = "";
    for l in ports.lines() {
        if let Some(p) = l.strip_prefix("Hardware Port: ") {
            port = p;
        } else if l.strip_prefix("Device: ") == Some(device) {
            return port.to_owned();
        }
    }
    String::new()
}

/// Reads the answer of `ifconfig`, such as "media: autoselect (2500Base-T <full-duplex>)".
#[cfg(any(target_os = "macos", test))]
fn mac_details(port: &str, ifconfig: &str) -> (LinkKind, bool, u64) {
    let name = port.to_lowercase();
    let kind = if name.contains("wi-fi") {
        LinkKind::Wifi
    } else if name.is_empty() || ["bluetooth", "iphone", "ipad"].iter().any(|w| name.contains(w)) {
        LinkKind::Other
    } else {
        LinkKind::Ethernet
    };
    let up = ifconfig.lines().any(|l| l.trim() == "status: active");
    let speed = ifconfig
        .lines()
        .find_map(|l| l.trim().strip_prefix("media:"))
        .and_then(|m| {
            let at = m.to_lowercase().find("base")?;
            let word = m[..at].rsplit(|c: char| !c.is_ascii_alphanumeric()).next()?;
            // "10G" is 10,000 Mbps, plain numbers are Mbps.
            match word.strip_suffix(['G', 'g']) {
                Some(g) => g.parse::<u64>().ok().map(|g| g * 1000),
                None => word.parse().ok(),
            }
        })
        .unwrap_or(0);
    (kind, up, speed * 1_000_000)
}

pub fn ensure_dir(p: &Path) -> io::Result<()> {
    std::fs::create_dir_all(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_mac_network_info() {
        let ports =
            "\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: 00:00\n\nHardware Port: USB 10/100/1000 LAN\nDevice: en7\n";
        assert_eq!(mac_port(ports, "en7"), "USB 10/100/1000 LAN");
        assert_eq!(mac_port(ports, "utun3"), "");
        let on = "en7: flags=8863<UP>\n\tmedia: autoselect (2500Base-T <full-duplex>)\n\tstatus: active\n";
        assert_eq!(mac_details("USB 10/100/1000 LAN", on), (LinkKind::Ethernet, true, 2_500_000_000));
        assert_eq!(mac_details("Ethernet", "\tmedia: autoselect (10Gbase-T <full-duplex>)\n").2, 10_000_000_000);
        assert_eq!(mac_details("Ethernet", "\tmedia: autoselect (1000baseT <full-duplex>)\n").2, 1_000_000_000);
        assert_eq!(mac_details("Wi-Fi", "\tmedia: autoselect\n\tstatus: inactive\n"), (LinkKind::Wifi, false, 0));
        assert_eq!(mac_details("", "\tstatus: active\n").0, LinkKind::Other);
    }
}
