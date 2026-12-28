//! Shared state and the commands the window can give.
use crate::{
    config::{hex, Config},
    discovery::{self, Discovery, Route},
    log,
    platform::{Link, LinkKind},
    receive, send,
    wire::{self, Cause, Fault},
    PORT,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{Ipv6Addr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub type Key = [u8; 32];
pub type TransferKey = (Key, [u8; 16]);

/// How long a broken transfer waits for the cable to come back.
pub const PATIENCE: Duration = Duration::from_secs(180);

#[derive(Default, Clone)]
pub struct Peer {
    pub name: String,
    pub routes: Vec<Route>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Phase {
    Queued,
    Preparing,
    Connecting,
    /// The other person has to press Accept.
    Waiting,
    Active,
    Reconnecting,
    Done,
    /// Empty when this person cancelled, otherwise who did what.
    Cancelled(String),
    Failed(Fault),
}

impl Phase {
    pub fn over(&self) -> bool {
        matches!(self, Phase::Done | Phase::Cancelled(_) | Phase::Failed(_))
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum FileState {
    Waiting,
    Copying,
    Done,
    /// It was there before this copy.
    Already,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct FileRow {
    pub name: String,
    pub size: u64,
    pub done: u64,
    pub state: FileState,
}

/// Every file of a transfer and how far it is.
#[derive(Default)]
pub struct FileList {
    pub rows: Vec<FileRow>,
    /// Entry number -> row. Folders have none.
    row_of: Vec<u32>,
    pub current: Option<u32>,
    /// Rows that changed since the window last looked.
    pub changed: Vec<u32>,
    /// Goes up when the list is filled again.
    pub version: u32,
}

impl FileList {
    /// `plan` says for each entry: SKIP or how many bytes are already there.
    pub fn fill(&mut self, entries: &[crate::paths::Entry], plan: &[u64]) {
        let one_folder = entries.first().is_some_and(|f| f.is_dir && entries.iter().all(|e| e.path[0] == f.path[0]));
        // After a break this runs again: what this copy finished stays "done".
        let old: Vec<FileRow> = std::mem::take(&mut self.rows);
        self.row_of.clear();
        self.changed.clear();
        self.current = None;
        self.version += 1;
        for (e, &have) in entries.iter().zip(plan) {
            if e.is_dir {
                self.row_of.push(u32::MAX);
                continue;
            }
            self.row_of.push(self.rows.len() as u32);
            let skip = have == wire::SKIP;
            let ours = old.get(self.rows.len()).is_some_and(|o| o.state == FileState::Done);
            self.rows.push(FileRow {
                name: e.path[(one_folder as usize).min(e.path.len() - 1)..].join("/"),
                size: e.size,
                done: if skip { e.size } else { have },
                state: if skip && ours {
                    FileState::Done
                } else if skip {
                    FileState::Already
                } else {
                    FileState::Waiting
                },
            });
        }
    }

    pub fn set(&mut self, entry: u32, state: FileState, done: Option<u64>) {
        let Some(&r) = self.row_of.get(entry as usize) else { return };
        let Some(row) = self.rows.get_mut(r as usize) else { return };
        if let Some(d) = done {
            row.done = d.min(row.size);
        }
        if state == FileState::Copying {
            self.current = Some(r);
        } else if state == FileState::Done {
            row.done = row.size;
        }
        row.state = state;
        if self.changed.last() != Some(&r) {
            self.changed.push(r);
        }
    }

    /// The other PC reports only where it is now: the files before that are finished.
    pub fn reached(&mut self, entry: u32, done: u64) {
        let Some(&to) = self.row_of.get(entry as usize) else { return };
        if to == u32::MAX {
            return;
        }
        for r in self.current.unwrap_or(0)..to {
            let row = &mut self.rows[r as usize];
            if matches!(row.state, FileState::Waiting | FileState::Copying) {
                row.state = FileState::Done;
                row.done = row.size;
                self.changed.push(r);
            }
        }
        if self.current.is_none_or(|c| c <= to) && !matches!(self.rows[to as usize].state, FileState::Failed(_)) {
            self.set(entry, FileState::Copying, Some(done));
        }
    }

    pub fn finish(&mut self) {
        self.current = None;
        for (r, row) in self.rows.iter_mut().enumerate() {
            if matches!(row.state, FileState::Waiting | FileState::Copying) {
                row.state = FileState::Done;
                row.done = row.size;
                self.changed.push(r as u32);
            }
        }
    }
}

pub struct Info {
    pub peer_name: String,
    pub title: String,
    pub total_bytes: u64,
    pub total_files: u64,
    pub phase: Phase,
    pub code: String,
    /// Files that were not copied, with the reason.
    pub problems: Vec<String>,
    pub folder: Option<PathBuf>,
    pub changed: Instant,
    /// File being copied now.
    pub current: String,
    /// What is happening when it isn't plain copying.
    pub note: &'static str,
    pub started: Option<Instant>,
    pub took: Duration,
    /// Bytes that were in place before this copy, and how often the connection broke.
    pub before: Option<u64>,
    pub breaks: u32,
    /// For sending the same things again.
    pub paths: Vec<PathBuf>,
    samples: VecDeque<(Instant, u64)>,
}

pub struct Transfer {
    pub id: u64,
    pub sending: bool,
    pub peer: Key,
    pub info: Mutex<Info>,
    pub list: Mutex<FileList>,
    /// Failures not yet reported to the sender.
    pub fresh_failures: Mutex<Vec<(u32, String)>>,
    /// Entry being written (receiver) and its bytes.
    pub now: Mutex<Option<(u32, u64)>>,
    pub bytes: AtomicU64,
    pub moved: AtomicU64,
    pub files: AtomicU64,
    pub cancel: AtomicBool,
}

impl Transfer {
    pub fn new(id: u64, sending: bool, peer: Key, peer_name: String, title: String) -> Arc<Transfer> {
        Arc::new(Transfer {
            id,
            sending,
            peer,
            info: Mutex::new(Info {
                peer_name,
                title,
                total_bytes: 0,
                total_files: 0,
                phase: Phase::Queued,
                code: String::new(),
                problems: vec![],
                folder: None,
                changed: Instant::now(),
                current: String::new(),
                note: "",
                started: None,
                took: Duration::ZERO,
                before: None,
                breaks: 0,
                paths: vec![],
                samples: VecDeque::new(),
            }),
            list: Mutex::default(),
            fresh_failures: Mutex::default(),
            now: Mutex::default(),
            bytes: 0.into(),
            moved: 0.into(),
            files: 0.into(),
            cancel: false.into(),
        })
    }

    /// A finished transfer stays finished, whatever a slow thread reports later.
    pub fn set(&self, phase: Phase) {
        let mut i = self.info.lock().unwrap();
        if i.phase.over() || i.phase == phase {
            return;
        }
        log::write(format!("{} \"{}\" {}: {phase:?}", if self.sending { "Sending" } else { "Receiving" }, i.title, i.peer_name));
        if phase == Phase::Active && i.started.is_none() {
            i.started = Some(Instant::now());
        }
        if phase == Phase::Reconnecting {
            i.breaks += 1;
        }
        if phase.over() {
            i.took = i.started.map(|s| s.elapsed()).unwrap_or_default();
            for p in i.problems.iter().take(200) {
                log::write(format!("  not copied: {p}"));
            }
        }
        i.phase = phase;
        i.changed = Instant::now();
        i.note = "";
        i.samples.clear();
    }

    pub fn fail(&self, cause: Cause, text: impl Into<String>) {
        self.set(Phase::Failed(Fault::new(cause, text)));
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn view(&self) -> TransferView {
        let mut i = self.info.lock().unwrap();
        let moved = self.moved.load(Ordering::Relaxed);
        let now = Instant::now();
        if i.phase == Phase::Active {
            if i.samples.back().is_some_and(|s| s.1 > moved) {
                i.samples.clear(); // a new session started counting from zero
            }
            i.samples.push_back((now, moved));
            while i.samples.len() > 2 && now - i.samples[0].0 > Duration::from_secs(4) {
                i.samples.pop_front();
            }
        }
        let speed = match (i.samples.front(), i.samples.back()) {
            (Some(a), Some(b)) if (b.0 - a.0).as_secs_f64() > 0.4 => ((b.1 - a.1) as f64 / (b.0 - a.0).as_secs_f64()) as u64,
            _ => 0,
        };
        TransferView {
            id: self.id,
            sending: self.sending,
            peer: self.peer,
            peer_name: i.peer_name.clone(),
            title: i.title.clone(),
            total_bytes: i.total_bytes,
            total_files: i.total_files,
            bytes: self.bytes.load(Ordering::Relaxed).min(i.total_bytes),
            files: self.files.load(Ordering::Relaxed).min(i.total_files),
            speed,
            phase: i.phase.clone(),
            code: i.code.clone(),
            problems: i.problems.clone(),
            folder: i.folder.clone(),
            current: i.current.clone(),
            note: i.note,
            since: i.changed.elapsed(),
            took: i.took,
            before: i.before.unwrap_or(0),
            breaks: i.breaks,
            moved,
            can_retry: !i.paths.is_empty(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TransferView {
    pub id: u64,
    pub sending: bool,
    pub peer: Key,
    pub peer_name: String,
    pub title: String,
    pub total_bytes: u64,
    pub total_files: u64,
    pub bytes: u64,
    pub files: u64,
    pub speed: u64,
    pub phase: Phase,
    pub code: String,
    pub problems: Vec<String>,
    pub folder: Option<PathBuf>,
    pub current: String,
    pub note: &'static str,
    /// How long it has been in this phase.
    pub since: Duration,
    pub took: Duration,
    pub before: u64,
    pub breaks: u32,
    pub moved: u64,
    pub can_retry: bool,
}

pub enum Decision {
    Accept { folder: PathBuf, always: bool },
    Decline,
}

pub struct Request {
    pub id: u64,
    pub sender: String,
    pub title: String,
    pub files: u64,
    pub bytes: u64,
    pub code: String,
    pub reply: mpsc::Sender<Decision>,
}

#[derive(Clone, Debug)]
pub struct RequestView {
    pub id: u64,
    pub sender: String,
    pub title: String,
    pub files: u64,
    pub bytes: u64,
    pub code: String,
}

#[derive(Default)]
pub struct State {
    pub peers: HashMap<Key, Peer>,
    pub transfers: Vec<Arc<Transfer>>,
    pub requests: Vec<Request>,
}

pub struct Accepted {
    pub folder: PathBuf,
    pub transfer: Arc<Transfer>,
}

pub struct Inner {
    pub config: Mutex<Config>,
    pub key: [u8; 32],
    pub public: Key,
    pub tcp_port: u16,
    pub state: Mutex<State>,
    pub links: Mutex<Vec<Link>>,
    pub discovery: Discovery,
    pub quit: AtomicBool,
    pub connections: AtomicUsize,
    /// Connections we asked the other PC to open towards us.
    pub expected: Mutex<HashMap<[u8; 16], mpsc::Sender<TcpStream>>>,
    /// Transfers already accepted, so they can continue after a break without asking again.
    pub accepted: Mutex<HashMap<TransferKey, Accepted>>,
    pub refused: Mutex<HashSet<TransferKey>>,
    /// The one incoming transfer in progress.
    pub receiving: Mutex<Option<(TransferKey, TcpStream)>>,
    /// When a PC with another version of Patchcord was last heard.
    pub other_version: Mutex<Option<Instant>>,
    next_id: AtomicU64,
}

impl Inner {
    pub fn new_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Two PCs can have the same Windows name. Then the other one is marked, so sentences
    /// like "Copying to OFFICE-PC" stay clear.
    pub fn label(&self, name: String) -> String {
        if name.eq_ignore_ascii_case(&self.config.lock().unwrap().name) {
            format!("{name} (other computer)")
        } else {
            name
        }
    }

    /// Gives up on incoming transfers whose sender never came back.
    pub fn forget_lost(&self) {
        self.accepted.lock().unwrap().retain(|_, a| {
            let lost = {
                let i = a.transfer.info.lock().unwrap();
                i.phase.over() || (i.phase == Phase::Reconnecting && i.changed.elapsed() > PATIENCE + Duration::from_secs(10))
            };
            if lost {
                a.transfer.fail(Cause::Lost, "The other computer didn't come back within 3 minutes.");
            }
            !lost
        });
    }
}

#[derive(Clone, Debug)]
pub struct PeerView {
    pub key: Key,
    pub name: String,
    pub kind: LinkKind,
    pub speed: u64,
    pub trusted: bool,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub links: Vec<Link>,
    pub peers: Vec<PeerView>,
    pub transfers: Vec<TransferView>,
    pub requests: Vec<RequestView>,
    pub other_version: bool,
}

#[derive(Clone)]
pub struct Engine {
    pub inner: Arc<Inner>,
    jobs: mpsc::Sender<send::Job>,
}

impl Engine {
    pub fn start(config: Config) -> io::Result<Engine> {
        // Taking this port also makes sure only one copy of the program runs.
        let v4 = TcpListener::bind(("0.0.0.0", PORT))?;
        let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).and_then(|s| {
            s.set_only_v6(true)?;
            #[cfg(unix)]
            s.set_reuse_address(true)?;
            s.bind(&std::net::SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)).into())?;
            s.listen(16)?;
            Ok(TcpListener::from(s))
        });
        let key = config.key();
        let inner = Arc::new(Inner {
            key,
            public: wire::public_key(&key),
            config: Mutex::new(config),
            tcp_port: PORT,
            state: Mutex::default(),
            links: Mutex::default(),
            discovery: Discovery::open()?,
            quit: false.into(),
            connections: 0.into(),
            expected: Mutex::default(),
            accepted: Mutex::default(),
            refused: Mutex::default(),
            receiving: Mutex::default(),
            other_version: Mutex::default(),
            next_id: 1.into(),
        });
        receive::listen(inner.clone(), v4);
        if let Ok(l) = v6 {
            receive::listen(inner.clone(), l);
        }
        discovery::start(inner.clone());
        Ok(Engine { jobs: send::start(inner.clone()), inner })
    }

    pub fn send(&self, peer: Key, paths: Vec<PathBuf>) -> Option<u64> {
        if paths.is_empty() {
            return None;
        }
        let name = self.inner.state.lock().unwrap().peers.get(&peer)?.name.clone();
        let title = send::title(&paths);
        let t = Transfer::new(self.inner.new_id(), true, peer, name, title);
        self.inner.state.lock().unwrap().transfers.insert(0, t.clone());
        t.info.lock().unwrap().paths = paths.clone();
        let id = t.id;
        let _ = self.jobs.send(send::Job { transfer: t, paths });
        Some(id)
    }

    /// Sends the same things again. What already arrived is skipped.
    pub fn retry(&self, id: u64) -> Option<u64> {
        let old = self.inner.state.lock().unwrap().transfers.iter().find(|t| t.id == id).cloned()?;
        let new = self.send(old.peer, old.info.lock().unwrap().paths.clone())?;
        self.remove(id);
        Some(new)
    }

    pub fn answer(&self, request: u64, d: Decision) {
        let mut st = self.inner.state.lock().unwrap();
        if let Some(i) = st.requests.iter().position(|r| r.id == request) {
            let _ = st.requests.remove(i).reply.send(d);
        }
    }

    pub fn cancel(&self, id: u64) {
        let t = self.inner.state.lock().unwrap().transfers.iter().find(|t| t.id == id).cloned();
        if let Some(t) = t {
            t.cancel.store(true, Ordering::Relaxed);
            t.set(Phase::Cancelled(String::new()));
            let mut accepted = self.inner.accepted.lock().unwrap();
            let keys: Vec<TransferKey> = accepted.iter().filter(|(_, a)| a.transfer.id == id).map(|(k, _)| *k).collect();
            for k in keys {
                accepted.remove(&k);
                self.inner.refused.lock().unwrap().insert(k);
            }
        }
    }

    pub fn transfer(&self, id: u64) -> Option<Arc<Transfer>> {
        self.inner.state.lock().unwrap().transfers.iter().find(|t| t.id == id).cloned()
    }

    pub fn remove(&self, id: u64) {
        self.inner.state.lock().unwrap().transfers.retain(|t| t.id != id || !t.info.lock().unwrap().phase.over());
    }

    pub fn set_save_to(&self, p: PathBuf) -> io::Result<()> {
        let mut c = self.inner.config.lock().unwrap();
        c.save_to = p;
        c.save()
    }

    pub fn ask_again(&self, peer: Key) -> io::Result<()> {
        let mut c = self.inner.config.lock().unwrap();
        c.trusted.remove(&hex(&peer));
        c.save()
    }

    pub fn snapshot(&self) -> Snapshot {
        let trusted: HashSet<String> = self.inner.config.lock().unwrap().trusted.keys().cloned().collect();
        let links = self.inner.links.lock().unwrap().clone();
        let st = self.inner.state.lock().unwrap();
        let mut peers: Vec<PeerView> = st
            .peers
            .iter()
            .filter_map(|(k, p)| {
                let r = p.routes.first()?;
                Some(PeerView { key: *k, name: p.name.clone(), kind: r.kind, speed: r.speed, trusted: trusted.contains(&hex(k)) })
            })
            .collect();
        peers.sort_by(|a, b| b.kind.cmp(&a.kind).then(a.name.cmp(&b.name)).then(a.key.cmp(&b.key)));
        Snapshot {
            links,
            peers,
            other_version: self.inner.other_version.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(5)),
            transfers: st.transfers.iter().map(|t| t.view()).collect(),
            requests: st
                .requests
                .iter()
                .map(|r| RequestView {
                    id: r.id,
                    sender: r.sender.clone(),
                    title: r.title.clone(),
                    files: r.files,
                    bytes: r.bytes,
                    code: r.code.clone(),
                })
                .collect(),
        }
    }

    pub fn stop(&self) {
        self.inner.discovery.say_goodbye(&self.inner);
        self.inner.quit.store(true, Ordering::Relaxed);
    }
}

pub fn size(b: u64) -> String {
    let b = b as f64;
    match b {
        _ if b < 1000.0 => format!("{b} bytes"),
        _ if b < 999_500.0 => format!("{:.0} KB", b / 1e3),
        _ if b < 999_500_000.0 => format!("{:.0} MB", b / 1e6),
        _ if b < 99_950_000_000.0 => format!("{:.1} GB", b / 1e9),
        _ if b < 999_500_000_000.0 => format!("{:.0} GB", b / 1e9),
        _ => format!("{:.2} TB", b / 1e12),
    }
}
