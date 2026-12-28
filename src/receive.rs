//! Receiving: asks the person first, then writes files into the folder they picked.
use crate::{
    config::hex,
    discovery::{clean, is_local, Route},
    engine::{size, Accepted, Decision, FileState, Inner, Phase, Request, Transfer, TransferKey},
    log,
    paths::{self, Entry, Place},
    platform,
    wire::{self, bad, kind, Answer, Cause, Fault, Offer, Progress, Secure, Stop, Summary, SKIP},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const SECOND: Duration = Duration::from_secs(1);

/// Counts open connections so a misbehaving device can't open thousands.
struct Slot(Arc<Inner>);
impl Slot {
    fn take(me: &Arc<Inner>) -> Option<Slot> {
        let slot = Slot(me.clone());
        (me.connections.fetch_add(1, Ordering::Relaxed) < 16).then_some(slot)
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn listen(me: Arc<Inner>, l: TcpListener) {
    thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else {
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            if !s.peer_addr().is_ok_and(|a| is_local(a.ip())) {
                continue;
            }
            let me = me.clone();
            thread::spawn(move || {
                let Some(_slot) = Slot::take(&me) else { return };
                let mut b = [0u8; 1];
                if s.set_read_timeout(Some(Duration::from_secs(5))).is_err() || s.read_exact(&mut b).is_err() {
                    return;
                }
                match b[0] {
                    1 => serve(&me, s),
                    // The connection we asked the other PC to open.
                    2 => {
                        let mut token = [0u8; 16];
                        if s.read_exact(&mut token).is_ok() {
                            if let Some(tx) = me.expected.lock().unwrap().remove(&token) {
                                let _ = tx.send(s);
                            }
                        }
                    }
                    _ => {}
                }
            });
        }
    });
}

pub fn call_back(me: Arc<Inner>, r: Route, token: [u8; 16]) {
    let Some(_slot) = Slot::take(&me) else { return };
    if let Ok(mut s) = TcpStream::connect_timeout(&r.addr(), Duration::from_secs(3)) {
        let mut hello = vec![2];
        hello.extend(token);
        if s.write_all(&hello).is_ok() {
            serve(&me, s);
        }
    }
}

/// Holds the place of "the one incoming transfer".
struct Turn<'a>(&'a Inner);
impl<'a> Turn<'a> {
    fn take(me: &'a Inner, key: TransferKey, tcp: &TcpStream, again: bool) -> Option<Turn<'a>> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let mut r = me.receiving.lock().unwrap();
                match &*r {
                    None => {
                        *r = Some((key, tcp.try_clone().ok()?));
                        return Some(Turn(me));
                    }
                    // Our own earlier connection hasn't noticed yet that it is dead.
                    Some((k, old)) if again && *k == key => drop(old.shutdown(Shutdown::Both)),
                    _ => return None,
                }
            }
            if Instant::now() > end {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}
impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.receiving.lock().unwrap() = None;
    }
}

fn serve(me: &Arc<Inner>, tcp: TcpStream) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer_call(me, tcp))) {
        Ok(Err(e)) => log::write(format!("Incoming connection ended: {e:?}")),
        Ok(Ok(())) => {}
        Err(_) => {
            for t in me.state.lock().unwrap().transfers.iter().filter(|t| !t.sending) {
                t.fail(Cause::Other, "Something went wrong inside Patchcord. The log has the details.");
            }
        }
    }
}

fn answer_call(me: &Arc<Inner>, tcp: TcpStream) -> io::Result<()> {
    let handle = tcp.try_clone()?;
    let Secure { mut tx, mut rx, peer, code } = wire::secure(tcp, &me.key, false)?;
    let (kind::OFFER, body) = rx.next(64 * 1024)? else { return Err(bad("no offer")) };
    let mut offer: Offer = wire::decode(&body)?;
    offer.sender = me.label(clean(&offer.sender));
    offer.title = clean(&offer.title);
    let key = (peer, offer.transfer);
    let known = me.accepted.lock().unwrap().get(&key).map(|a| (a.folder.clone(), a.transfer.clone()));

    let mut refuse = |a: Answer| {
        let _ = tx.send(kind::ANSWER, &a);
        tx.finish();
        rx.drain();
        Ok(())
    };
    if peer == me.public || me.refused.lock().unwrap().contains(&key) {
        return refuse(Answer::Declined);
    }
    let Some(_turn) = Turn::take(me, key, &handle, known.is_some()) else {
        return refuse(Answer::Busy);
    };

    let (folder, transfer) = match known {
        Some(k) => k,
        None => {
            let trusted = me.config.lock().unwrap().trusted.contains_key(&hex(&peer));
            let folder = if trusted {
                me.config.lock().unwrap().save_to.clone()
            } else {
                match ask(me, &offer, code, &mut tx)? {
                    Decision::Decline => {
                        let _ = tx.send(kind::ANSWER, &Answer::Declined);
                        tx.finish();
                        rx.drain();
                        return Ok(());
                    }
                    Decision::Accept { folder, always } => {
                        if always {
                            let mut c = me.config.lock().unwrap();
                            c.trusted.insert(hex(&peer), offer.sender.clone());
                            let _ = c.save();
                        }
                        folder
                    }
                }
            };
            let t = Transfer::new(me.new_id(), false, peer, offer.sender.clone(), offer.title.clone());
            {
                let mut i = t.info.lock().unwrap();
                i.total_bytes = offer.bytes;
                i.total_files = offer.files;
                i.folder = Some(folder.clone());
            }
            me.state.lock().unwrap().transfers.insert(0, t.clone());
            me.accepted.lock().unwrap().insert(key, Accepted { folder: folder.clone(), transfer: t.clone() });
            (folder, t)
        }
    };

    platform::keep_awake(true);
    transfer.set(Phase::Active);
    transfer.moved.store(0, Ordering::Relaxed);
    let breaker = tx.breaker()?;
    let shared = Arc::new(Mutex::new(tx));
    let end = receive(&transfer, &offer, &folder, &shared, &mut rx);
    platform::keep_awake(false);
    let say = |k: u8, reason: Option<Fault>| {
        let mut tx = shared.lock().unwrap();
        if k == kind::STOP {
            let _ = tx.send(k, &Stop { reason });
        }
        tx.finish();
    };
    match end {
        Finish::Complete { again } => {
            say(0, None);
            rx.drain();
            if again {
                transfer.set(Phase::Reconnecting); // the sender comes straight back with those files
                return Ok(());
            }
            transfer.set(Phase::Done);
        }
        Finish::Cancelled => {
            say(kind::STOP, None);
            rx.drain();
        }
        Finish::Stopped(s) => transfer.set(match s.reason {
            None => Phase::Cancelled(format!("{} cancelled", offer.sender)),
            Some(f) => Phase::Failed(f),
        }),
        Finish::Failed(why) => {
            transfer.set(Phase::Failed(why.clone()));
            say(kind::STOP, Some(why));
            rx.drain();
        }
        Finish::Lost => {
            let _ = breaker.shutdown(Shutdown::Both);
            transfer.set(Phase::Reconnecting);
            return Ok(());
        }
    }
    me.accepted.lock().unwrap().remove(&key);
    Ok(())
}

fn ask(me: &Inner, offer: &Offer, code: String, tx: &mut wire::Sender) -> io::Result<Decision> {
    let (reply, answer) = mpsc::channel();
    let id = me.new_id();
    me.state.lock().unwrap().requests.push(Request {
        id,
        sender: offer.sender.clone(),
        title: offer.title.clone(),
        files: offer.files,
        bytes: offer.bytes,
        code,
        reply,
    });
    loop {
        match answer.recv_timeout(SECOND) {
            Ok(d) => return Ok(d),
            Err(RecvTimeoutError::Disconnected) => return Ok(Decision::Decline),
            Err(RecvTimeoutError::Timeout) => {
                // Fails when the sender cancelled or left: the question disappears.
                if let Err(e) = tx.send(kind::ALIVE, &()) {
                    me.state.lock().unwrap().requests.retain(|r| r.id != id);
                    return Err(e);
                }
            }
        }
    }
}

enum Finish {
    Complete { again: bool },
    Cancelled,
    Stopped(Stop),
    Failed(Fault),
    Lost,
}

enum Op {
    Open { index: u32, file: PathBuf, entry: Entry, have: u64 },
    Data(Vec<u8>),
    End([u8; 32]),
    Failed(String),
}

fn receive(t: &Arc<Transfer>, offer: &Offer, folder: &Path, tx: &Arc<Mutex<wire::Sender>>, rx: &mut wire::Receiver) -> Finish {
    if tx.lock().unwrap().send(kind::ANSWER, &Answer::Accepted).is_err() {
        return Finish::Lost;
    }
    // Reports progress four times a second. It also tells the sender we're alive while a slow
    // drive keeps us busy.
    let running = Arc::new(AtomicBool::new(true));
    struct Off(Arc<AtomicBool>);
    impl Drop for Off {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }
    let _off = Off(running.clone());
    {
        let (t, tx) = (t.clone(), tx.clone());
        thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                let p = progress(&t);
                if tx.lock().unwrap().send(kind::PROGRESS, &p).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
    }
    match receive_all(t, offer, folder, tx, rx) {
        Ok(f) => f,
        Err(e) if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::Unsupported) => {
            Finish::Failed(Fault::from_io(&e))
        }
        Err(_) if t.cancelled() => Finish::Cancelled,
        Err(e) => {
            log::write(format!("Connection lost: {e:?}"));
            Finish::Lost
        }
    }
}

fn progress(t: &Transfer) -> Progress {
    Progress {
        bytes: t.bytes.load(Ordering::Relaxed),
        moved: t.moved.load(Ordering::Relaxed),
        files: t.files.load(Ordering::Relaxed),
        now: *t.now.lock().unwrap(),
        failed: std::mem::take(&mut *t.fresh_failures.lock().unwrap()),
    }
}

/// Next message that isn't just "still here".
fn next(t: &Transfer, rx: &mut wire::Receiver, limit: usize) -> io::Result<Result<(u8, Vec<u8>), Finish>> {
    loop {
        let (k, b) = rx.next(limit)?;
        if t.cancelled() {
            return Ok(Err(Finish::Cancelled));
        }
        match k {
            kind::ALIVE => {}
            kind::STOP => return Ok(Err(Finish::Stopped(wire::decode(&b)?))),
            _ => return Ok(Ok((k, b))),
        }
    }
}

fn receive_all(
    t: &Arc<Transfer>,
    offer: &Offer,
    folder: &Path,
    tx: &Arc<Mutex<wire::Sender>>,
    rx: &mut wire::Receiver,
) -> io::Result<Finish> {
    let (k, body) = match next(t, rx, 256 << 20)? {
        Ok(m) => m,
        Err(f) => return Ok(f),
    };
    if k != kind::LIST {
        return Err(bad("the other computer sent an unexpected message"));
    }
    let entries: Vec<Entry> = wire::decode(&body)?;
    drop(body);
    let total = entries.iter().try_fold(0u64, |a, e| a.checked_add(if e.is_dir { 0 } else { e.size }));
    if total != Some(offer.bytes) || entries.iter().filter(|e| !e.is_dir).count() as u64 != offer.files {
        return Err(bad("the file list doesn't match what you accepted"));
    }

    // Work out what is already here.
    if let Err(e) = platform::ensure_dir(folder) {
        return Ok(Finish::Failed(Fault::new(
            Cause::Folder,
            format!("Can't save to {}: {}.", folder.display(), paths::explain(&e)),
        )));
    }
    let mut failed: Vec<String> = vec![];
    let mut early: Vec<(u32, String)> = vec![];
    let mut plan = Vec::with_capacity(entries.len());
    let mut places: Vec<Option<PathBuf>> = Vec::with_capacity(entries.len());
    let (mut bytes, mut files, mut needed) = (0u64, 0u64, 0u64);
    for e in &entries {
        if t.cancelled() {
            return Ok(Finish::Cancelled);
        }
        let to = paths::target(folder, &e.path)?;
        let (mut p, mut place) = (SKIP, None);
        if e.is_dir {
            if let Err(err) = fs::create_dir_all(&to) {
                failed.push(format!("{}: {}", e.path.join("/"), paths::explain(&err)));
            }
        } else {
            match paths::place(&to, e) {
                Ok(Place::Have) => {
                    bytes += e.size;
                    files += 1;
                }
                Ok(Place::Write { file, have }) => {
                    bytes += have;
                    needed += e.size - have;
                    p = have;
                    place = Some(file);
                }
                Err(err) => {
                    bytes += e.size;
                    early.push((plan.len() as u32, paths::explain(&err)));
                    failed.push(format!("{}: {}", e.path.join("/"), paths::explain(&err)));
                }
            }
        }
        plan.push(p);
        places.push(place);
    }
    t.bytes.store(bytes, Ordering::Relaxed);
    t.files.store(files, Ordering::Relaxed);
    t.info.lock().unwrap().before.get_or_insert(bytes);
    if let Some(free) = platform::free_space(folder) {
        if needed > free {
            return Ok(Finish::Failed(Fault::new(
                Cause::NoSpace,
                format!("The copy needs {} and {} has {} free.", size(needed), folder.display(), size(free)),
            )));
        }
    }
    {
        let mut list = t.list.lock().unwrap();
        list.fill(&entries, &plan);
        for (i, why) in &early {
            list.set(*i, FileState::Failed(why.clone()), None);
        }
    }
    *t.now.lock().unwrap() = None;
    tx.lock().unwrap().send(kind::PLAN, &plan)?;
    // After the plan, because the sender fills its list from it.
    t.fresh_failures.lock().unwrap().extend(early);

    // One thread decrypts, one writes to the drive.
    let (ops, todo) = mpsc::sync_channel::<Op>(16);
    let writer = {
        let t = t.clone();
        thread::spawn(move || write_all(&t, todo, failed))
    };
    let result = (|| -> io::Result<Finish> {
        let mut last: Option<u32> = None;
        let mut left: Option<u64> = None;
        loop {
            let (k, b) = match next(t, rx, 2 * crate::send::CHUNK)? {
                Ok(m) => m,
                Err(f) => return Ok(f),
            };
            let op = match k {
                kind::FILE if left.is_none() => {
                    let i = u32::from_be_bytes(b.as_slice().try_into().map_err(|_| bad("damaged message"))?);
                    if last.is_some_and(|l| i <= l) {
                        return Err(bad("the other computer sent files out of order"));
                    }
                    last = Some(i);
                    let file = places
                        .get_mut(i as usize)
                        .and_then(Option::take)
                        .ok_or_else(|| bad("the other computer sent a file nobody asked for"))?;
                    let (entry, have) = (entries[i as usize].clone(), plan[i as usize]);
                    left = Some(entry.size - have);
                    Op::Open { index: i, file, entry, have }
                }
                kind::DATA => {
                    let l = left.as_mut().ok_or_else(|| bad("data without a file"))?;
                    *l = l.checked_sub(b.len() as u64).ok_or_else(|| bad("a file was longer than announced"))?;
                    Op::Data(b)
                }
                kind::FILE_END => {
                    if left.take() != Some(0) {
                        return Err(bad("a file was shorter than announced"));
                    }
                    Op::End(b.as_slice().try_into().map_err(|_| bad("damaged message"))?)
                }
                kind::FILE_FAILED if left.take().is_some() => Op::Failed(clean(&String::from_utf8_lossy(&b))),
                kind::ALL_SENT if left.is_none() => return Ok(Finish::Complete { again: false }),
                _ => return Err(bad("the other computer sent an unexpected message")),
            };
            if ops.send(op).is_err() {
                return Ok(Finish::Failed(Fault::new(Cause::Other, ""))); // the writer explains below
            }
        }
    })();
    drop(ops);
    let written = writer.join().unwrap_or_else(|_| Err(Fault::new(Cause::Other, "Writing to the drive failed.")));
    match (result, written) {
        (_, Err(why)) => Ok(Finish::Failed(why)),
        (Ok(Finish::Complete { .. }), Ok(s)) => {
            let again = s.again > 0;
            t.info.lock().unwrap().problems = s.failed.clone();
            let mut tx = tx.lock().unwrap();
            tx.send(kind::PROGRESS, &progress(t))?;
            tx.send(kind::SUMMARY, &s)?;
            Ok(Finish::Complete { again })
        }
        (r, _) => r,
    }
}

struct Open {
    part: PathBuf,
    file: PathBuf,
    entry: Entry,
    out: File,
    sum: blake3::Hasher,
}

/// Err means the whole transfer has to stop.
fn write_all(t: &Transfer, todo: mpsc::Receiver<Op>, failed: Vec<String>) -> Result<Summary, Fault> {
    let mut s = Summary { failed, again: 0 };
    let mut open: Option<Open> = None;
    let mut at = 0u32;
    let fail = |s: &mut Summary, at: u32, name: &str, why: String| {
        t.list.lock().unwrap().set(at, FileState::Failed(why.clone()), None);
        t.fresh_failures.lock().unwrap().push((at, why.clone()));
        s.failed.push(format!("{name}: {why}"));
    };
    let full = |e: &io::Error| {
        matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
            || (cfg!(windows) && matches!(e.raw_os_error(), Some(39 | 112)))
    };
    for op in todo {
        match op {
            Op::Open { index, file, entry, have } => {
                at = index;
                *t.now.lock().unwrap() = Some((at, have));
                t.list.lock().unwrap().set(at, FileState::Copying, Some(have));
                let name = entry.path.join("/");
                {
                    let mut i = t.info.lock().unwrap();
                    i.current = entry.path.last().cloned().unwrap_or_default();
                    i.note = if have > 0 { "Checking what is already here" } else { "" };
                }
                match open_part(t, file, entry, have) {
                    Ok(o) => {
                        t.info.lock().unwrap().note = "";
                        open = Some(o)
                    }
                    Err(e) if full(&e) => return Err(Fault::new(Cause::NoSpace, "The drive filled up during the copy.")),
                    Err(e) => {
                        open = None;
                        fail(&mut s, at, &name, paths::explain(&e));
                    }
                }
            }
            Op::Data(b) => {
                if let Some(o) = &mut open {
                    if let Err(e) = o.out.write_all(&b) {
                        if full(&e) {
                            return Err(Fault::new(Cause::NoSpace, "The drive filled up during the copy."));
                        }
                        let name = o.entry.path.join("/");
                        fail(&mut s, at, &name, paths::explain(&e));
                        open = None;
                    } else {
                        o.sum.update(&b);
                        let mut now = t.now.lock().unwrap();
                        let done = now.map_or(0, |n| n.1) + b.len() as u64;
                        *now = Some((at, done));
                        t.list.lock().unwrap().set(at, FileState::Copying, Some(done));
                    }
                }
                t.bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
                t.moved.fetch_add(b.len() as u64, Ordering::Relaxed);
            }
            Op::End(sum) => {
                if let Some(o) = open.take() {
                    if *o.sum.finalize().as_bytes() != sum {
                        // The original changed since the first part was copied.
                        let _ = fs::remove_file(&o.part);
                        t.bytes.fetch_sub(o.entry.size, Ordering::Relaxed);
                        s.again += 1;
                        t.list.lock().unwrap().set(at, FileState::Waiting, Some(0));
                        continue;
                    }
                    let name = o.entry.path.join("/");
                    match finish_file(o) {
                        Ok(()) => {
                            t.files.fetch_add(1, Ordering::Relaxed);
                            t.list.lock().unwrap().set(at, FileState::Done, None);
                        }
                        Err(e) => fail(&mut s, at, &name, paths::explain(&e)),
                    }
                }
            }
            Op::Failed(why) => {
                if let Some(o) = open.take() {
                    let name = o.entry.path.join("/");
                    fail(&mut s, at, &name, why);
                }
            }
        }
    }
    Ok(s)
}

fn open_part(t: &Transfer, file: PathBuf, entry: Entry, have: u64) -> io::Result<Open> {
    if let Some(d) = file.parent() {
        fs::create_dir_all(d)?;
    }
    let part = paths::part_of(&file);
    let mut sum = blake3::Hasher::new();
    let out = if have == 0 {
        File::create(&part)?
    } else {
        let mut f = OpenOptions::new().read(true).write(true).open(&part)?;
        let mut left = have;
        let mut b = vec![0u8; 1 << 20];
        while left > 0 && !t.cancelled() {
            let n = b.len().min(left as usize);
            f.read_exact(&mut b[..n])?;
            sum.update(&b[..n]);
            left -= n as u64;
        }
        f.set_len(have)?;
        f.seek(SeekFrom::Start(have))?;
        f
    };
    Ok(Open { part, file, entry, out, sum })
}

fn finish_file(o: Open) -> io::Result<()> {
    let _ = o.out.set_modified(paths::time_of(o.entry.modified));
    drop(o.out);
    // Something may have appeared under this name since we looked.
    let to = match paths::place(&o.file, &o.entry)? {
        Place::Have => return fs::remove_file(&o.part),
        Place::Write { file, .. } => file,
    };
    // Antivirus often holds a new file for a moment.
    let mut tries = 0;
    loop {
        match fs::rename(&o.part, &to) {
            Err(_) if tries < 20 => {
                tries += 1;
                thread::sleep(Duration::from_millis(100));
            }
            r => return r,
        }
    }
}
