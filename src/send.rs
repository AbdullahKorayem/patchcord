//! Sending: one transfer at a time, continuing by itself when the cable comes back.
use crate::{
    engine::{FileRow, FileState, Inner, Phase, Transfer, PATIENCE},
    log,
    paths::{self, Scan},
    platform,
    wire::{self, kind, Answer, Cause, Fault, Offer, Progress, Secure, Stop, Summary, SKIP},
};
use std::{
    fs::File,
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

pub const CHUNK: usize = 1 << 20;
const SECOND: Duration = Duration::from_secs(1);

pub struct Job {
    pub transfer: Arc<Transfer>,
    pub paths: Vec<PathBuf>,
}

enum End {
    Lost(io::Error),
    Unreachable,
    Busy,
    Cancelled,
    /// Stopped for good, with what to tell the person.
    Stopped(Phase),
}

impl From<io::Error> for End {
    fn from(e: io::Error) -> End {
        // Wrong or damaged data won't get better by trying again.
        if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::Unsupported) {
            End::Stopped(Phase::Failed(Fault::from_io(&e)))
        } else {
            End::Lost(e)
        }
    }
}

pub fn sentence(s: &str) -> String {
    let mut c = s.chars();
    let first = c.next().map(|f| f.to_uppercase().collect::<String>()).unwrap_or_default();
    let s = first + c.as_str();
    if s.ends_with('.') {
        s
    } else {
        s + "."
    }
}

pub fn title(p: &[PathBuf]) -> String {
    let first = p[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p[0].display().to_string());
    match p.len() {
        1 => first,
        n => format!("{first} and {} more", n - 1),
    }
}

pub fn start(me: Arc<Inner>) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    thread::spawn(move || {
        for job in rx {
            if !job.transfer.cancelled() {
                platform::keep_awake(true);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&me, &job)));
                if r.is_err() {
                    job.transfer.fail(Cause::Other, "Something went wrong inside Patchcord. The log has the details.");
                }
                platform::keep_awake(false);
            }
        }
    });
    tx
}

fn run(me: &Arc<Inner>, job: &Job) {
    let t = &job.transfer;
    t.set(Phase::Preparing);
    let scan = Arc::new(paths::scan(&job.paths, &|files, bytes| {
        t.files.store(files, Ordering::Relaxed);
        t.bytes.store(bytes, Ordering::Relaxed);
        t.cancelled()
    }));
    t.files.store(0, Ordering::Relaxed);
    t.bytes.store(0, Ordering::Relaxed);
    if t.cancelled() {
        return;
    }
    if scan.entries.is_empty() {
        let why = scan.skipped.first().map_or("Nothing was found there.".into(), |s| sentence(s));
        t.fail(Cause::NothingToSend, why);
        return;
    }
    let mut id = [0u8; 16];
    let _ = getrandom::fill(&mut id);
    let offer = Offer {
        transfer: id,
        sender: me.config.lock().unwrap().name.clone(),
        title: t.info.lock().unwrap().title.clone(),
        files: scan.files,
        bytes: scan.bytes,
    };
    {
        let mut i = t.info.lock().unwrap();
        i.total_bytes = scan.bytes;
        i.total_files = scan.files;
    }
    let mut accepted = false;
    let mut give_up = Instant::now() + PATIENCE;
    let mut repeats = 0;
    loop {
        t.set(if accepted { Phase::Reconnecting } else { Phase::Connecting });
        match session(me, t, &scan, &offer, &mut accepted) {
            Ok(s) if s.again > 0 && repeats < 2 => {
                repeats += 1;
                give_up = Instant::now() + PATIENCE;
                continue;
            }
            Ok(mut s) => {
                if s.again > 0 {
                    s.failed.push(format!("{} files kept changing while they were copied", s.again));
                }
                s.failed.splice(0..0, scan.skipped.iter().cloned());
                t.info.lock().unwrap().problems = s.failed;
                t.set(Phase::Done);
                return;
            }
            Err(End::Cancelled) => return,
            Err(End::Stopped(p)) => return t.set(p),
            Err(End::Unreachable) if !accepted => {
                let name = t.info.lock().unwrap().peer_name.clone();
                return t.fail(Cause::Blocked, format!("{name} is visible but doesn't let this computer connect."));
            }
            Err(End::Lost(e)) if !accepted => {
                log::write(format!("Broke before it was accepted: {e:?}"));
                return t.fail(Cause::Lost, "The connection broke before the copy started.");
            }
            Err(End::Busy) => {
                // Its turn comes by itself.
                t.set(Phase::Queued);
                give_up = Instant::now() + PATIENCE;
                for _ in 0..30 {
                    if t.cancelled() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            Err(End::Lost(e)) if t.info.lock().unwrap().phase == Phase::Active => {
                log::write(format!("Connection lost: {e:?}"));
                give_up = Instant::now() + PATIENCE;
            }
            Err(End::Lost(_) | End::Unreachable) => {}
        }
        t.set(Phase::Reconnecting);
        if Instant::now() > give_up {
            return t.fail(Cause::Lost, "The other computer didn't come back within 3 minutes.");
        }
        for _ in 0..10 {
            if t.cancelled() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Connects straight to the other PC. If its firewall doesn't let us in, asks it to connect to us.
fn connect(me: &Arc<Inner>, t: &Transfer) -> Result<TcpStream, End> {
    let routes = me.state.lock().unwrap().peers.get(&t.peer).map(|p| p.routes.clone()).unwrap_or_default();
    let mut token = [0u8; 16];
    let _ = getrandom::fill(&mut token);
    let (tx, rx) = mpsc::channel();
    me.expected.lock().unwrap().insert(token, tx.clone());
    let list = routes.clone();
    thread::spawn(move || {
        for r in list {
            if let Ok(mut s) = TcpStream::connect_timeout(&r.addr(), Duration::from_secs(2)) {
                if s.write_all(&[1]).is_ok() {
                    let _ = tx.send(s);
                    return;
                }
            }
        }
    });
    let mut found = None;
    for i in 0..16 {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(s) => {
                found = Some(s);
                break;
            }
            Err(_) if t.cancelled() || routes.is_empty() => break,
            Err(_) => {
                if i % 4 == 1 {
                    for r in &routes {
                        me.discovery.call_me(me, r, &token);
                    }
                }
            }
        }
    }
    me.expected.lock().unwrap().remove(&token);
    if t.cancelled() {
        return Err(End::Cancelled);
    }
    found.ok_or(End::Unreachable)
}

enum Heard {
    Plan(Vec<u64>),
    Summary(Summary),
    Stop(Stop),
    Lost(io::Error),
}

enum Disk {
    Start(u32),
    Data(Vec<u8>),
    End([u8; 32]),
    Failed(String),
}

fn session(me: &Arc<Inner>, t: &Arc<Transfer>, scan: &Arc<Scan>, offer: &Offer, accepted: &mut bool) -> Result<Summary, End> {
    let tcp = connect(me, t)?;
    let Secure { mut tx, mut rx, peer, code } = wire::secure(tcp, &me.key, true)?;
    if peer != t.peer {
        return Err(End::Stopped(Phase::Failed(Fault::new(Cause::Other, "A different computer answered, so nothing was sent."))));
    }
    t.info.lock().unwrap().code = code;
    if !*accepted {
        t.set(Phase::Waiting);
    }
    tx.send(kind::OFFER, offer)?;
    loop {
        if t.cancelled() {
            let _ = tx.send(kind::STOP, &Stop { reason: None });
            tx.finish();
            return Err(End::Cancelled);
        }
        let (k, body) = rx.next(4096)?;
        let name = || t.info.lock().unwrap().peer_name.clone();
        match k {
            kind::ALIVE => {}
            kind::ANSWER => match wire::decode(&body)? {
                Answer::Accepted => break,
                Answer::Declined => return Err(End::Stopped(Phase::Cancelled(format!("{} declined", name())))),
                Answer::Busy => return Err(End::Busy),
            },
            kind::STOP => return Err(stopped(t, wire::decode(&body)?)),
            _ => {}
        }
    }
    *accepted = true;
    t.set(Phase::Active);

    // From here a separate thread listens, so a full cable never hides a message.
    let (heard_tx, heard) = mpsc::channel();
    let breaker = tx.breaker()?;
    let listener = t.clone();
    thread::spawn(move || {
        let end = loop {
            match rx.next(256 << 20) {
                Ok((kind::PROGRESS, b)) => {
                    if let Ok(p) = wire::decode::<Progress>(&b) {
                        listener.bytes.store(p.bytes, Ordering::Relaxed);
                        listener.moved.store(p.moved, Ordering::Relaxed);
                        listener.files.store(p.files, Ordering::Relaxed);
                        let mut list = listener.list.lock().unwrap();
                        if let Some((entry, done)) = p.now {
                            list.reached(entry, done);
                        }
                        for (entry, why) in p.failed {
                            list.set(entry, FileState::Failed(why), None);
                        }
                    }
                }
                Ok((kind::PLAN, b)) => match wire::decode(&b) {
                    Ok(p) => drop(heard_tx.send(Heard::Plan(p))),
                    Err(e) => break Heard::Lost(e),
                },
                Ok((kind::SUMMARY, b)) => break wire::decode(&b).map_or_else(Heard::Lost, Heard::Summary),
                Ok((kind::STOP, b)) => break wire::decode(&b).map_or_else(Heard::Lost, Heard::Stop),
                Ok(_) => {}
                Err(e) => break Heard::Lost(e),
            }
        };
        let lost = matches!(end, Heard::Lost(_));
        let _ = heard_tx.send(end);
        if lost {
            let _ = breaker.shutdown(Shutdown::Both);
        } else {
            rx.drain();
        }
    });

    let r = stream(t, scan, &mut tx, &heard);
    match &r {
        Err(End::Cancelled) => {
            let _ = tx.send(kind::STOP, &Stop { reason: None });
        }
        // A broken pipe is often the result of the other PC saying "stop" first.
        Err(End::Lost(_)) => {
            while let Ok(h) = heard.recv_timeout(SECOND) {
                match h {
                    Heard::Stop(s) => return Err(stopped(t, s)),
                    Heard::Lost(_) => break,
                    _ => {}
                }
            }
        }
        _ => {}
    }
    tx.finish();
    r
}

fn stopped(t: &Transfer, s: Stop) -> End {
    let name = t.info.lock().unwrap().peer_name.clone();
    End::Stopped(match s.reason {
        None => Phase::Cancelled(format!("{name} cancelled")),
        Some(f) => Phase::Failed(f),
    })
}

fn stream(t: &Arc<Transfer>, scan: &Arc<Scan>, tx: &mut wire::Sender, heard: &mpsc::Receiver<Heard>) -> Result<Summary, End> {
    let react = |h: Heard| match h {
        Heard::Stop(s) => stopped(t, s),
        Heard::Lost(e) => e.into(),
        _ => End::Stopped(Phase::Failed(Fault::new(Cause::Other, "The other computer sent an unexpected answer."))),
    };
    tx.send(kind::LIST, &scan.entries)?;
    let plan = loop {
        if t.cancelled() {
            return Err(End::Cancelled);
        }
        match heard.recv_timeout(SECOND) {
            Ok(Heard::Plan(p)) if p.len() == scan.entries.len() => break p,
            Ok(h) => return Err(react(h)),
            Err(RecvTimeoutError::Timeout) => tx.send(kind::ALIVE, &())?,
            Err(_) => return Err(End::Lost(io::ErrorKind::ConnectionAborted.into())),
        }
    };

    {
        let mut list = t.list.lock().unwrap();
        list.fill(&scan.entries, &plan);
        let there = scan.entries.iter().zip(&plan).map(|(e, &p)| if p == SKIP { e.size } else { p }).sum();
        t.info.lock().unwrap().before.get_or_insert(there);
        for s in &scan.skipped {
            let (name, why) = s.rsplit_once(": ").unwrap_or((s, "not copied"));
            list.rows.push(FileRow { name: name.into(), size: 0, done: 0, state: FileState::Failed(why.into()) });
        }
    }

    // One thread reads the drive while this one encrypts and sends.
    let quit = Arc::new(AtomicBool::new(false));
    let (disk_tx, disk) = mpsc::sync_channel::<Disk>(16);
    {
        let (scan, quit) = (scan.clone(), quit.clone());
        thread::spawn(move || {
            for (i, &have) in plan.iter().enumerate() {
                if have == SKIP {
                    continue;
                }
                let size = scan.entries[i].size;
                if disk_tx.send(Disk::Start(i as u32)).is_err() {
                    return;
                }
                let last = match read_file(&scan.sources[i], size, have.min(size), &disk_tx, &quit) {
                    Ok(Some(h)) => Disk::End(h),
                    Ok(None) => return,
                    Err(e) => Disk::Failed(paths::explain(&e)),
                };
                if disk_tx.send(last).is_err() {
                    return;
                }
            }
        });
    }
    struct Quit(Arc<AtomicBool>);
    impl Drop for Quit {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _quit = Quit(quit);

    loop {
        if t.cancelled() {
            return Err(End::Cancelled);
        }
        if let Ok(h) = heard.try_recv() {
            return Err(react(h));
        }
        let item = match disk.try_recv() {
            Ok(d) => d,
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {
                tx.flush()?;
                match disk.recv_timeout(SECOND) {
                    Ok(d) => d,
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        tx.send(kind::ALIVE, &())?;
                        continue;
                    }
                }
            }
        };
        match item {
            Disk::Start(i) => {
                t.info.lock().unwrap().current = scan.entries[i as usize].path.last().cloned().unwrap_or_default();
                tx.raw(kind::FILE, &i.to_be_bytes())?
            }
            Disk::Data(d) => tx.raw(kind::DATA, &d)?,
            Disk::End(h) => tx.raw(kind::FILE_END, &h)?,
            Disk::Failed(e) => tx.raw(kind::FILE_FAILED, e.as_bytes())?,
        }
    }
    t.info.lock().unwrap().note = "Finishing";
    tx.raw(kind::ALL_SENT, &[])?;
    tx.flush()?;
    loop {
        if t.cancelled() {
            return Err(End::Cancelled);
        }
        match heard.recv_timeout(SECOND) {
            Ok(Heard::Summary(s)) => {
                if s.again == 0 {
                    t.list.lock().unwrap().finish();
                }
                return Ok(s);
            }
            Ok(h) => return Err(react(h)),
            Err(RecvTimeoutError::Timeout) => tx.send(kind::ALIVE, &())?,
            Err(_) => return Err(End::Lost(io::ErrorKind::ConnectionAborted.into())),
        }
    }
}

/// Reads `size` bytes, sending those after `have`. The checksum covers all of them.
fn read_file(p: &Path, size: u64, have: u64, out: &mpsc::SyncSender<Disk>, quit: &AtomicBool) -> io::Result<Option<[u8; 32]>> {
    let mut f = File::open(p)?;
    let mut sum = blake3::Hasher::new();
    let mut at = 0u64;
    while at < size {
        if quit.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let stop = if at < have { have } else { size };
        let want = (stop - at).min(CHUNK as u64);
        let mut b = Vec::with_capacity(want as usize);
        (&mut f).take(want).read_to_end(&mut b)?;
        if b.len() as u64 != want {
            return Err(io::Error::other("the file got shorter while it was copied"));
        }
        sum.update(&b);
        if at >= have && out.send(Disk::Data(b)).is_err() {
            return Ok(None);
        }
        at += want;
    }
    Ok(Some(*sum.finalize().as_bytes()))
}
