//! Test helper without a window: node <send PATH...|receive FOLDER [always|decline]>
use patchcord::{config::Config, engine::*};
use std::time::{Duration, Instant};
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let e = Engine::start(Config::load().unwrap()).unwrap();
    let start = Instant::now();
    let limit: u64 = std::env::var("LIMIT").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let cancel_at: Option<u64> = std::env::var("CANCEL_AT").ok().and_then(|s| s.parse().ok());
    let mut id = None;
    let mut last = std::collections::HashMap::new();
    while start.elapsed() < Duration::from_secs(limit) {
        let s = e.snapshot();
        if a[0] == "send" && id.is_none() {
            if let Some(p) = s.peers.first() {
                println!("found {} via {:?} after {:?}", p.name, p.kind, start.elapsed());
                id = e.send(p.key, a[1..].iter().map(Into::into).collect());
            }
        }
        for r in &s.requests {
            println!("request {:?} from {:?}: {} files, {} code {}", r.title, r.sender, r.files, size(r.bytes), r.code);
            e.answer(
                r.id,
                match a.get(2).map(String::as_str) {
                    Some("decline") => Decision::Decline,
                    x => Decision::Accept { folder: a[1].clone().into(), always: x == Some("always") },
                },
            );
        }
        for t in &s.transfers {
            let l = format!("{:?}", t.phase);
            if last.get(&t.id) != Some(&l) {
                println!(
                    "[{:.1}s] {l} {}/{} files {} code {} problems {:?}",
                    start.elapsed().as_secs_f32(),
                    t.files,
                    t.total_files,
                    size(t.bytes),
                    t.code,
                    t.problems
                );
                last.insert(t.id, l);
            }
            if cancel_at.is_some_and(|c| t.bytes > c) && !t.phase.over() {
                e.cancel(t.id);
            }
            if t.phase.over() {
                if let Some(x) = e.transfer(t.id) {
                    let l = x.list.lock().unwrap();
                    let mut m = std::collections::BTreeMap::new();
                    for r in &l.rows {
                        *m.entry(format!("{:?}", r.state)).or_insert(0) += 1;
                    }
                    println!("list {m:?}");
                }
            }
            if t.phase.over() && a[0] == "send" {
                std::thread::sleep(Duration::from_millis(1500));
                e.stop();
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    e.stop();
}
