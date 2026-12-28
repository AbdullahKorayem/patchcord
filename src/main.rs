#![cfg_attr(windows, windows_subsystem = "windows")]
//! The window. All the work happens in the library; this file shows its state five times a
//! second and passes on what the person clicks.
use patchcord::{
    config::Config,
    engine::{size, Decision, Engine, FileState, Key, Phase, Snapshot, Transfer, TransferView, PATIENCE},
    log, paths,
    platform::{self, LinkKind},
    wire::Cause,
};
use slint::{
    winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor},
    ComponentHandle, Model, ModelNotify, ModelRc, ModelTracker, Timer, TimerMode, VecModel,
};
use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

slint::include_modules!();

struct Ctx {
    engine: Option<Engine>,
    config: Config,
    peer: Option<Key>,
    dropped: Vec<PathBuf>,
    /// Files given before the other PC was found.
    waiting: Vec<PathBuf>,
    asking: u64,
    rows: Rc<VecModel<Row>>,
    asks: Rc<VecModel<Ask>>,
    ticks: u32,
    files: Option<Rc<Files>>,
    /// Results the person has closed.
    seen: HashSet<u64>,
    speeds: VecDeque<f32>,
    graph: Rc<VecModel<f32>>,
    /// Bytes moved at the last look, and since when that number stands still.
    still: (u64, u64, Instant),
    scroll: f32,
    /// Last thing we flashed the taskbar for.
    flashed: (u64, bool),
    dialog: bool,
}
type Shared = Rc<RefCell<Ctx>>;

fn main() {
    if std::env::args().any(|a| a == "--add-firewall-rule") {
        std::process::exit(if platform::add_firewall_rule() { 0 } else { 1 });
    }
    log::write(format!("Patchcord {} started", env!("CARGO_PKG_VERSION")));
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        log::write(format!("INTERNAL ERROR: {p}"));
        usual(p);
    }));
    if let Err(e) = run() {
        log::write(format!("Stopped: {e}"));
        rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error).set_title("Patchcord").set_description(e).show();
    }
}

fn this_exe() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

/// The Windows installer allows Patchcord in the firewall itself and leaves this file.
fn needs_firewall(config: &Config) -> bool {
    let by_installer = || std::env::current_exe().is_ok_and(|p| p.with_file_name("firewall-allowed").exists());
    cfg!(windows) && config.firewall_done_for != this_exe() && !by_installer()
}

fn run() -> Result<(), String> {
    let config = Config::load().map_err(|e| format!("Patchcord can't open its settings: {e}"))?;
    // Drawn by the processor, so it also works on a PC with a broken graphics card or driver.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .map_err(|e| e.to_string())?;
    let ui = App::new().map_err(|e| e.to_string())?;
    let setup = needs_firewall(&config);
    let ctx: Shared = Rc::new(RefCell::new(Ctx {
        engine: None,
        peer: None,
        dropped: vec![],
        waiting: std::env::args_os()
            .skip(1)
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .filter_map(|p| std::path::absolute(p).ok())
            .collect(),
        asking: 0,
        rows: Rc::new(VecModel::default()),
        asks: Rc::new(VecModel::default()),
        ticks: 0,
        files: None,
        seen: HashSet::new(),
        speeds: VecDeque::new(),
        graph: Rc::new(VecModel::default()),
        still: (0, 0, Instant::now()),
        scroll: 0.0,
        flashed: (0, false),
        dialog: false,
        config,
    }));
    ui.set_rows(ModelRc::from(ctx.borrow().rows.clone()));
    ui.set_asks(ModelRc::from(ctx.borrow().asks.clone()));
    ui.set_graph(ModelRc::from(ctx.borrow().graph.clone()));
    if let Some(d) = ctx.borrow().config.dark {
        ui.invoke_use_dark(d);
    }
    ui.set_setup(setup);
    if !setup {
        begin(&ui, &ctx);
    }
    connect(&ui, &ctx);
    refresh(&ui, &ctx);
    let timer = Timer::default();
    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
            if let Some(ui) = weak.upgrade() {
                refresh(&ui, &ctx);
            }
        });
    }
    // Rounded corners and a shadow, which Windows only adds by itself to normal frames.
    #[cfg(windows)]
    {
        let weak = ui.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(ui) = weak.upgrade() else { return };
            if let Ok(w) = ui.window().winit_window().await {
                use slint::winit_030::winit::platform::windows::{CornerPreference, WindowExtWindows};
                w.set_undecorated_shadow(true);
                w.set_corner_preference(CornerPreference::Round);
            }
        });
    }
    // One clock for everything that moves.
    let clock = Timer::default();
    {
        let weak = ui.as_weak();
        let begin = Instant::now();
        clock.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_lively() && !ui.window().is_minimized() {
                    ui.set_clock((begin.elapsed().as_secs_f64() % 3600.0) as f32);
                }
            }
        });
    }
    let r = ui.run().map_err(|e| e.to_string());
    if let Some(e) = &ctx.borrow().engine {
        e.stop();
    }
    r
}

/// Starts the network part. A problem is shown in the window, with a button to try again.
fn begin(ui: &App, ctx: &Shared) -> bool {
    let r = start_engine(ctx);
    if let Err(e) = &r {
        log::write(format!("Couldn't start: {e}"));
    }
    ui.set_start_error(r.as_ref().err().cloned().unwrap_or_default().into());
    r.is_ok()
}

fn start_engine(ctx: &Shared) -> Result<(), String> {
    let config = ctx.borrow().config.clone();
    let e = Engine::start(config).map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied => {
            "Patchcord is already open on this computer. Look for it on the taskbar. If it isn't there, another program is using network port 47810.".to_owned()
        }
        _ => format!("Patchcord can't use the network: {e}"),
    })?;
    ctx.borrow_mut().engine = Some(e);
    Ok(())
}

fn connect(ui: &App, ctx: &Shared) {
    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.window().on_winit_window_event(move |_, ev| {
            let Some(ui) = weak.upgrade() else { return EventResult::Propagate };
            match ev {
                WindowEvent::HoveredFile(_) => ui.set_hovering(true),
                WindowEvent::HoveredFileCancelled => ui.set_hovering(false),
                WindowEvent::DroppedFile(p) => {
                    ui.set_hovering(false);
                    // Arrives once per file; they are sent together at the next refresh.
                    ctx.borrow_mut().dropped.push(p.clone());
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }
    // The same question for the red button, Alt+F4 and the taskbar.
    let may_close = {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let moving = ctx.borrow().engine.as_ref().is_some_and(|e| e.snapshot().transfers.iter().any(|t| !t.phase.over()));
            if let (true, Some(ui)) = (moving, weak.upgrade()) {
                ui.set_confirm_close(true);
            }
            !moving
        }
    };
    ui.window().on_close_requested({
        let may_close = may_close.clone();
        move || if may_close() { slint::CloseRequestResponse::HideWindow } else { slint::CloseRequestResponse::KeepWindowShown }
    });
    ui.on_quit(move || {
        if may_close() {
            let _ = slint::quit_event_loop();
        }
    });
    ui.on_minimize({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true)
            }
        }
    });
    ui.on_zoom({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_maximized(!ui.window().is_maximized())
            }
        }
    });
    ui.on_drag_window({
        let weak = ui.as_weak();
        move || {
            // After this event is handled: Windows takes over the mouse until the button is
            // released, so our own window has to forget that it was pressed.
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                let Some(ui) = weak.upgrade() else { return };
                let w = ui.window();
                w.with_winit_window(|w| drop(w.drag_window()));
                let _ = w.dispatch_event_with_result(slint::platform::WindowEvent::PointerReleased {
                    position: slint::LogicalPosition::new(-1.0, -1.0),
                    button: slint::platform::PointerEventButton::Left,
                });
            });
        }
    });
    ui.on_close_anyway({
        let ctx = ctx.clone();
        move || {
            if let Some(e) = &ctx.borrow().engine {
                for t in e.snapshot().transfers {
                    e.cancel(t.id);
                }
            }
            // Long enough for "cancelled" to reach the other PC.
            Timer::single_shot(Duration::from_millis(700), || drop(slint::quit_event_loop()));
        }
    });

    let pick = |folders: bool| {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            choose(&weak, &ctx, None, if folders { Pick::Folders } else { Pick::Files }, give);
        }
    };
    ui.on_pick_files(pick(false));
    ui.on_pick_folder(pick(true));
    ui.on_change_save_to({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let now = ctx.borrow().config.save_to.clone();
            choose(&weak, &ctx, Some(now), Pick::Folder, |ui, ctx, mut p| {
                let mut c = ctx.borrow_mut();
                c.config.save_to = p.remove(0);
                let r = match &c.engine {
                    Some(e) => e.set_save_to(c.config.save_to.clone()),
                    None => c.config.save(),
                };
                if let Err(e) = r {
                    ui.set_notice(format!("Couldn't save this setting: {}.", paths::explain(&e)).into());
                }
            });
        }
    });
    ui.on_open_save_to({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let p = ctx.borrow().config.save_to.clone();
            match platform::ensure_dir(&p) {
                Ok(()) => platform::open_folder(&p),
                Err(e) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notice(format!("Couldn't open {}: {}.", p.display(), paths::explain(&e)).into());
                    }
                }
            }
        }
    });
    ui.on_change_ask_folder({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            choose(&weak, &ctx, Some(ui.get_ask_folder().as_str().into()), Pick::Folder, |ui, _, p| {
                ui.set_ask_folder(p[0].display().to_string().into());
            });
        }
    });
    ui.on_accept({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move |id, always| {
            let (Some(ui), Some(e)) = (weak.upgrade(), &ctx.borrow().engine) else { return };
            e.answer(id as u64, Decision::Accept { folder: ui.get_ask_folder().as_str().into(), always });
        }
    });
    let with = |f: fn(&Engine, i32)| {
        let ctx = ctx.clone();
        move |id: i32| {
            if let Some(e) = &ctx.borrow().engine {
                f(e, id);
            }
        }
    };
    ui.on_decline(with(|e, id| e.answer(id as u64, Decision::Decline)));
    ui.on_cancel(with(|e, id| e.cancel(id as u64)));
    ui.on_remove(with(|e, id| e.remove(id as u64)));
    ui.on_open(with(|e, id| {
        if let Some(f) = e.snapshot().transfers.iter().find(|t| t.id == id as u64).and_then(|t| t.folder.clone()) {
            platform::open_folder(&f);
        }
    }));
    ui.on_show_log(|| platform::open_folder(&log::path()));
    ui.on_set_dark({
        let ctx = ctx.clone();
        move |on| {
            let mut c = ctx.borrow_mut();
            c.config.dark = Some(on);
            let _ = match &c.engine {
                Some(e) => {
                    let mut ec = e.inner.config.lock().unwrap();
                    ec.dark = Some(on);
                    ec.save()
                }
                None => c.config.save(),
            };
        }
    });
    ui.on_cancel_card(with(|e, id| e.cancel(id as u64)));
    ui.on_retry(with(|e, id| {
        e.retry(id as u64);
    }));
    ui.on_try_start({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            if let Some(ui) = weak.upgrade() {
                begin(&ui, &ctx);
            }
        }
    });
    ui.on_filter({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move |only_failed| {
            let mut c = ctx.borrow_mut();
            c.files = None; // built again at the next refresh
            c.scroll = 0.0;
            if let Some(ui) = weak.upgrade() {
                ui.set_files_y(0.0);
                ui.set_follow(!only_failed);
            }
        }
    });
    ui.on_card_button({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move |id, which| {
            let Some(ui) = weak.upgrade() else { return };
            let label = if which == 0 { ui.get_card().main_button } else { ui.get_card().other_button };
            match label.as_str() {
                RETRY => {
                    if let Some(e) = &ctx.borrow().engine {
                        if e.retry(id as u64).is_none() {
                            ui.set_notice("The other computer isn't connected right now. Try again when it appears.".into());
                        }
                    }
                }
                FIREWALL => ui.invoke_allow_firewall(),
                FOLDER => ui.invoke_change_save_to(),
                LOG => platform::open_folder(&log::path()),
                OPEN => ui.invoke_open(id),
                CANCEL => ui.invoke_cancel(id),
                _ => {}
            }
            if matches!(label.as_str(), CLOSE | DISMISS | OPEN) {
                ctx.borrow_mut().seen.insert(id as u64);
            }
            refresh(&ui, &ctx);
        }
    });
    ui.on_next_peer({
        let ctx = ctx.clone();
        move || {
            let mut c = ctx.borrow_mut();
            let Some(peers) = c.engine.as_ref().map(|e| e.snapshot().peers) else { return };
            let at = peers.iter().position(|p| Some(p.key) == c.peer).unwrap_or(0);
            c.peer = (!peers.is_empty()).then(|| peers[(at + 1) % peers.len()].key);
        }
    });
    ui.on_ask_again({
        let ctx = ctx.clone();
        move || {
            let c = ctx.borrow();
            if let (Some(e), Some(p)) = (&c.engine, c.peer) {
                let _ = e.ask_again(p);
            }
        }
    });
    ui.on_allow_firewall({
        let weak = ui.as_weak();
        let ctx = ctx.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_setup_busy(true);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(platform::request_firewall_rule());
            });
            let (weak, ctx) = (weak.clone(), ctx.clone());
            let poll = Rc::new(Timer::default());
            let keep = poll.clone();
            poll.start(TimerMode::Repeated, Duration::from_millis(100), move || {
                let Ok(ok) = rx.try_recv() else { return };
                keep.stop();
                let Some(ui) = weak.upgrade() else { return };
                ui.set_setup_busy(false);
                if ok {
                    {
                        let mut c = ctx.borrow_mut();
                        c.config.firewall_done_for = this_exe();
                        let done = c.config.firewall_done_for.clone();
                        let r = match &c.engine {
                            Some(e) => {
                                let mut ec = e.inner.config.lock().unwrap();
                                ec.firewall_done_for = done;
                                ec.save()
                            }
                            None => c.config.save(),
                        };
                        drop(r);
                    }
                    ui.set_notice("".into());
                    leave_setup(&ui, &ctx);
                } else {
                    ui.set_notice(
                        "Windows didn't add the permission. Press the button again and choose Yes when Windows asks.".into(),
                    );
                }
            });
        }
    });
    ui.on_skip_firewall({
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        move || {
            if let Some(ui) = weak.upgrade() {
                leave_setup(&ui, &ctx);
            }
        }
    });
}

fn leave_setup(ui: &App, ctx: &Shared) {
    if ctx.borrow().engine.is_none() {
        begin(ui, ctx);
    }
    ui.set_setup(false);
    refresh(ui, ctx);
}

enum Pick {
    Files,
    Folders,
    Folder,
}

/// Opens the file window of the system without freezing ours.
fn choose(weak: &slint::Weak<App>, ctx: &Shared, start: Option<PathBuf>, what: Pick, then: fn(&App, &Shared, Vec<PathBuf>)) {
    let Some(ui) = weak.upgrade() else { return };
    if std::mem::replace(&mut ctx.borrow_mut().dialog, true) {
        return;
    }
    let mut d = rfd::AsyncFileDialog::new().set_parent(&ui.window().window_handle());
    if let Some(s) = start.as_deref().and_then(|s| s.ancestors().find(|p| p.is_dir())) {
        d = d.set_directory(s);
    }
    let (weak, ctx) = (weak.clone(), ctx.clone());
    let _ = slint::spawn_local(async move {
        let got = match what {
            Pick::Files => d.set_title("Choose files to send").pick_files().await,
            Pick::Folders => d.set_title("Choose folders to send").pick_folders().await,
            Pick::Folder => d.set_title("Choose where to save").pick_folder().await.map(|f| vec![f]),
        };
        ctx.borrow_mut().dialog = false;
        let list: Vec<PathBuf> = got.unwrap_or_default().iter().map(|f| f.path().to_path_buf()).collect();
        if let (Some(ui), false) = (weak.upgrade(), list.is_empty()) {
            then(&ui, &ctx, list);
        }
    });
}

/// Sends now, or as soon as the other PC shows up.
fn give(ui: &App, ctx: &Shared, list: Vec<PathBuf>) {
    let mut c = ctx.borrow_mut();
    let sent = match (&c.engine, c.peer) {
        (Some(e), Some(p)) => e.send(p, list.clone()).is_some(),
        _ => false,
    };
    if !sent {
        c.waiting.extend(list);
    }
    drop(c);
    refresh(ui, ctx);
}

fn speed(bits: u64) -> String {
    match bits {
        0 => String::new(),
        b if b >= 1_000_000_000 => format!("{} Gbps", (b as f64 / 1e8).round() / 10.0),
        b => format!("{} Mbps", b / 1_000_000),
    }
}

fn count(n: u64) -> String {
    let d = n.to_string();
    let mut s = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            s.push(',');
        }
        s.push(c);
    }
    s
}

fn files(n: u64) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{} files", count(n))
    }
}

fn time_left(bytes: u64, rate: u64) -> String {
    if rate < 1000 {
        return String::new();
    }
    match bytes / rate {
        s if s < 10 => "a few seconds left".into(),
        s if s < 60 => format!("{} seconds left", s.div_ceil(5) * 5),
        s if s < 90 => "1 minute left".into(),
        s if s < 3570 => format!("{} minutes left", (s + 30) / 60),
        s => format!("{} h {} min left", s / 3600, s % 3600 / 60),
    }
}

const RETRY: &str = "Try Again";
const FIREWALL: &str = "Allow in Firewall";
const FOLDER: &str = "Change Folder";
const LOG: &str = "Show Log";
const OPEN: &str = "Show Folder";
const CLOSE: &str = "Done";
const DISMISS: &str = "Close";
const CANCEL: &str = "Cancel";

fn duration(d: Duration) -> String {
    match d.as_secs() {
        0 | 1 => "1 second".into(),
        s if s < 60 => format!("{s} seconds"),
        s if s < 3600 => format!("{} min {} s", s / 60, s % 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// Title and advice for each kind of problem.
fn explain_fault(t: &TransferView, cause: Cause) -> (String, String) {
    let who = &t.peer_name;
    let resend = if t.sending {
        "Try again and it continues where it stopped.".to_owned()
    } else {
        format!("Send it again from {who} and it continues where it stopped.")
    };
    match cause {
        Cause::Blocked => {
            (format!("Can't connect to {who}"), format!("Open Patchcord on {who} and allow it in the firewall there."))
        }
        Cause::Busy => (format!("{who} is busy"), "Try again when its other copy is finished.".into()),
        Cause::NoSpace if t.sending => {
            (format!("Not enough space on {who}"), format!("Free some space there or accept into another drive. {resend}"))
        }
        Cause::NoSpace => ("Not enough space on this computer".into(), format!("Free some space or change the folder. {resend}")),
        Cause::Folder if t.sending => {
            (format!("{who} can't use its folder"), "Choose another folder there, then try again.".into())
        }
        Cause::Folder => ("Can't save to this folder".into(), format!("Change the folder, then send it again from {who}.")),
        Cause::Lost => ("Connection lost".into(), format!("What was copied is kept. {resend}")),
        Cause::Version => {
            ("The two computers have different versions".into(), "Put the same version of Patchcord on both computers.".into())
        }
        Cause::NothingToSend => ("Nothing to send".into(), "Choose other files or folders.".into()),
        Cause::Other => ("The copy stopped".into(), resend),
    }
}

fn kind(t: &TransferView) -> &'static str {
    match &t.phase {
        Phase::Done if t.files < t.total_files => "warn",
        Phase::Done => "ok",
        Phase::Cancelled(_) => "stop",
        Phase::Failed(_) => "fail",
        Phase::Reconnecting => "pause",
        Phase::Active => "copy",
        _ => "spin",
    }
}

fn row(t: &TransferView) -> Row {
    let who = &t.peer_name;
    let status = match &t.phase {
        Phase::Done => format!(
            "{} of {}, {}, {} {who}",
            count(t.files),
            files(t.total_files),
            size(t.bytes),
            if t.sending { "sent to" } else { "received from" }
        ),
        Phase::Cancelled(s) if s.is_empty() => "Cancelled. What was copied is kept".into(),
        Phase::Cancelled(s) => s.clone(),
        Phase::Failed(f) => explain_fault(t, f.cause).0,
        Phase::Queued => "Next in line".into(),
        _ => "In progress".into(),
    };
    Row {
        id: t.id as i32,
        kind: kind(t).into(),
        title: t.title.clone().into(),
        status: status.into(),
        over: t.phase.over(),
        can_open: t.phase == Phase::Done && t.folder.is_some(),
        can_retry: t.can_retry && t.phase.over() && (t.phase != Phase::Done || t.files < t.total_files),
    }
}

/// `cable`: is something plugged in; `there`: can we see the other PC; `still`: how long nothing moved.
fn card(t: &TransferView, cable: bool, there: bool, still: Duration, has_list: bool) -> Card {
    let who = &t.peer_name;
    let mut c =
        Card { id: t.id as i32, kind: kind(t).into(), title: t.title.clone().into(), show_files: has_list, ..Default::default() };
    let share = if t.total_bytes == 0 { 0.0 } else { t.bytes as f64 / t.total_bytes as f64 };
    let mut bar = || {
        c.show_bar = true;
        c.progress = share as f32;
        c.percent = format!("{}%", (share * 100.0) as u32).into();
        c.done_text = format!("{} of {}", size(t.bytes), size(t.total_bytes)).into();
        c.files_text = format!("{} of {}", count(t.files), files(t.total_files)).into();
    };
    match &t.phase {
        Phase::Queued => {
            c.status = format!("{who} is busy with another copy. This one starts by itself.").into();
            c.other_button = CANCEL.into();
        }
        Phase::Preparing => {
            c.status = format!("Counting files: {}, {} so far", files(t.files), size(t.bytes)).into();
            c.other_button = CANCEL.into();
        }
        Phase::Connecting => {
            c.status = format!("Connecting to {who}\u{2026}").into();
            c.other_button = CANCEL.into();
        }
        Phase::Waiting => {
            c.status = format!("Waiting for Accept on {who}").into();
            c.help = format!("Both computers should show the number {}", t.code).into();
            c.other_button = CANCEL.into();
        }
        Phase::Active => {
            bar();
            let stuck = still.as_secs() >= 4 && t.note.is_empty();
            if stuck {
                c.kind = "pause".into();
                c.status = format!(
                    "Nothing has moved for {}. A drive may be busy, for example with an antivirus scan.",
                    duration(still)
                )
                .into();
                c.speed = "Paused".into();
            } else {
                c.status = match (t.note, t.sending) {
                    ("", true) => format!("Copying to {who}"),
                    ("", false) => format!("Copying from {who}"),
                    (n, _) => format!("{n}\u{2026}"),
                }
                .into();
                if t.speed > 0 {
                    c.speed = format!("{}/s", size(t.speed)).into();
                    c.left = time_left(t.total_bytes - t.bytes, t.speed).into();
                }
            }
        }
        Phase::Reconnecting => {
            bar();
            let left = PATIENCE.saturating_sub(t.since).as_secs();
            c.status = match (cable, there) {
                (false, _) => "Cable unplugged. Plug it back in and the copy continues by itself.".into(),
                (true, true) => format!("Reconnecting to {who}\u{2026}"),
                (true, false) => format!("{who} isn't responding. Check that it's awake and Patchcord is open there."),
            }
            .into();
            c.speed = "Paused".into();
            c.left = format!("Trying for {}:{:02}", left / 60, left % 60).into();
        }
        Phase::Done => {
            // Files that are missing count most; otherwise things like links that were left out.
            let lost = t.total_files.saturating_sub(t.files) as usize;
            let bad = if lost > 0 { lost } else { t.problems.len() };
            let took = t.took.as_secs_f64();
            let moved = t.bytes.saturating_sub(t.before);
            c.title = if t.files < t.total_files {
                format!("Copied {} of {}", count(t.files), files(t.total_files))
            } else {
                format!("Copied {} {} {who}", files(t.total_files), if t.sending { "to" } else { "from" })
            }
            .into();
            c.status = if moved == 0 && t.bytes > 0 {
                "Everything was already there.".into()
            } else if took >= 1.0 && t.breaks == 0 {
                format!("{} in {}, {}/s on average", size(moved), duration(t.took), size((moved as f64 / took) as u64)).into()
            } else if took >= 1.0 {
                format!(
                    "{} in {}, with {}",
                    size(moved),
                    duration(t.took),
                    if t.breaks == 1 { "1 interruption".to_owned() } else { format!("{} interruptions", t.breaks) }
                )
                .into()
            } else {
                size(moved).into()
            };
            if bad > 0 {
                c.help = format!(
                    "{} not copied. The list shows why.",
                    if bad == 1 { "1 item was".to_owned() } else { format!("{} items were", count(bad as u64)) }
                )
                .into();
            }
            c.main_button = CLOSE.into();
            c.other_button = if t.files < t.total_files && t.can_retry {
                RETRY
            } else if t.folder.is_some() {
                OPEN
            } else {
                ""
            }
            .into();
        }
        Phase::Cancelled(s) => {
            c.title = s.clone().into();
            c.status = if t.bytes > 0 {
                "What was copied is kept, so sending it again continues where it stopped.".into()
            } else {
                t.title.clone().into()
            };
            c.main_button = CLOSE.into();
            c.other_button = if t.can_retry { RETRY } else { "" }.into();
        }
        Phase::Failed(f) => {
            let (title, help) = explain_fault(t, f.cause);
            c.title = title.into();
            c.status = f.text.clone().into();
            c.help = help.into();
            let (main, other) = match f.cause {
                Cause::Blocked if cfg!(windows) => (RETRY, FIREWALL),
                Cause::NoSpace | Cause::Folder if !t.sending => (FOLDER, DISMISS),
                Cause::Version | Cause::NothingToSend => (DISMISS, ""),
                Cause::Other => (if t.can_retry { RETRY } else { DISMISS }, LOG),
                _ => {
                    if t.can_retry {
                        (RETRY, DISMISS)
                    } else {
                        (DISMISS, "")
                    }
                }
            };
            c.main_button = main.into();
            c.other_button = other.into();
        }
    }
    c
}

/// The file list. Rows are read only when they are on screen, so 100,000 files are no problem.
struct Files {
    transfer: Arc<Transfer>,
    version: u32,
    /// Row numbers to show, or None for all of them.
    only: Option<Vec<u32>>,
    notify: ModelNotify,
}

impl Model for Files {
    type Data = FileItem;
    fn row_count(&self) -> usize {
        self.only.as_ref().map_or_else(|| self.transfer.list.lock().unwrap().rows.len(), Vec::len)
    }
    fn row_data(&self, i: usize) -> Option<FileItem> {
        let i = match &self.only {
            Some(o) => *o.get(i)? as usize,
            None => i,
        };
        let l = self.transfer.list.lock().unwrap();
        let r = l.rows.get(i)?;
        let share = if r.size == 0 { 0.0 } else { r.done as f32 / r.size as f32 };
        Some(FileItem {
            name: r.name.clone().into(),
            progress: share,
            state: match r.state {
                FileState::Waiting => 0,
                FileState::Copying => 1,
                FileState::Done => 2,
                FileState::Already => 3,
                FileState::Failed(_) => 4,
            },
            right: match &r.state {
                FileState::Copying => format!("{}%", (share * 100.0) as u32).into(),
                FileState::Already => "Already there".into(),
                FileState::Failed(why) => why.clone().into(),
                _ => size(r.size).into(),
            },
        })
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

const FILE_ROW: f32 = 30.0;

/// Keeps the file list on screen in step with the transfer `id`.
fn show_files(ui: &App, c: &mut Ctx, t: &Arc<Transfer>, running: bool) {
    let (version, changed, current, failed) = {
        let mut l = t.list.lock().unwrap();
        let failed = l.rows.iter().filter(|r| matches!(r.state, FileState::Failed(_))).count();
        (l.version, std::mem::take(&mut l.changed), l.current, failed)
    };
    let only_failed = ui.get_only_failed() && failed > 0;
    if ui.get_only_failed() != only_failed {
        ui.set_only_failed(only_failed);
    }
    let same = c.files.as_ref().is_some_and(|f| {
        Arc::ptr_eq(&f.transfer, t)
            && f.version == version
            && f.only.is_some() == only_failed
            && f.only.as_ref().is_none_or(|o| o.len() == failed)
    });
    if !same {
        let only = only_failed.then(|| {
            let l = t.list.lock().unwrap();
            (0..l.rows.len() as u32).filter(|&i| matches!(l.rows[i as usize].state, FileState::Failed(_))).collect()
        });
        let f = Rc::new(Files { transfer: t.clone(), version, only, notify: ModelNotify::default() });
        ui.set_files(ModelRc::from(f.clone()));
        c.scroll = ui.get_files_y();
        c.files = Some(f);
    } else if let Some(f) = c.files.as_ref().filter(|f| f.only.is_none()) {
        if changed.len() > 500 {
            f.notify.reset();
        } else {
            for r in changed {
                f.notify.row_changed(r as usize);
            }
        }
    }
    ui.set_failed_files(failed as i32);
    ui.set_can_follow(running && !only_failed);
    // Scrolling by hand stops the list from following the current file.
    if (ui.get_files_y() - c.scroll).abs() > 1.0 && ui.get_follow() {
        ui.set_follow(false);
    }
    if let (true, false, true, Some(r)) = (ui.get_follow(), only_failed, running, current) {
        let end = (t.list.lock().unwrap().rows.len() as f32 * FILE_ROW - ui.get_files_height()).max(0.0);
        c.scroll = -((r as f32 - 2.0) * FILE_ROW).clamp(0.0, end);
        ui.set_files_y(c.scroll);
    } else {
        c.scroll = ui.get_files_y();
    }
}

/// Changes rows in place, so buttons keep their focus and hover state.
fn update<T: Clone + PartialEq + 'static>(m: &VecModel<T>, new: Vec<T>) {
    if m.row_count() != new.len() {
        m.set_vec(new);
        return;
    }
    for (i, n) in new.into_iter().enumerate() {
        if m.row_data(i).as_ref() != Some(&n) {
            m.set_row_data(i, n);
        }
    }
}

fn refresh(ui: &App, ctx: &Shared) {
    let mut c = ctx.borrow_mut();
    c.ticks = c.ticks.wrapping_add(1);
    let s = match &c.engine {
        Some(e) => {
            let s = e.snapshot();
            let fresh = e.inner.config.lock().unwrap().clone();
            c.config = fresh;
            s
        }
        None => Snapshot { links: platform::links(), peers: vec![], transfers: vec![], requests: vec![], other_version: false },
    };
    if !c.peer.is_some_and(|p| s.peers.iter().any(|x| x.key == p)) {
        c.peer = s.peers.first().map(|p| p.key);
    }
    let mut give_now = std::mem::take(&mut c.dropped);
    if c.peer.is_some() {
        give_now.extend(std::mem::take(&mut c.waiting));
    }
    if !give_now.is_empty() {
        match (&c.engine, c.peer) {
            (Some(e), Some(p)) => drop(e.send(p, give_now)),
            _ => c.waiting.extend(give_now),
        }
    }

    // This PC
    let cable = s.links.iter().filter(|l| l.kind == LinkKind::Ethernet).max_by_key(|l| (l.up, l.speed));
    let plugged = cable.is_some_and(|l| l.up);
    ui.set_my_name(c.config.name.clone().into());
    ui.set_my_link(plugged);
    ui.set_my_note("This computer".into());
    ui.set_save_to(c.config.save_to.display().to_string().into());

    // The other PC
    let peer = s.peers.iter().find(|p| Some(p.key) == c.peer);
    ui.set_connected(peer.is_some());
    ui.set_peer_count(s.peers.len() as i32);
    ui.set_peer_name(peer.map(|p| p.name.clone()).unwrap_or_default().into());
    ui.set_peer_trusted(peer.is_some_and(|p| p.trusted));
    ui.set_peer_note(
        match (peer, s.peers.len()) {
            (Some(_), n) if n > 1 => format!("Click to switch, {n} computers found"),
            (Some(_), _) => "Other computer".into(),
            (None, _) => "Not found yet".to_owned(),
        }
        .into(),
    );
    ui.set_tip(
        match cable {
            Some(l) if l.up => "Your cable works. Still nothing? Allow Patchcord in the firewall on both computers.",
            Some(_) => "No signal yet. Push both ends of the cable in until they click.",
            None => "No Ethernet port found. Use a USB to Ethernet adapter, or put both computers on the same Wi-Fi.",
        }
        .into(),
    );
    let waiting = c.waiting.len() as u64;
    ui.set_waiting_files(if waiting == 0 {
        "".into()
    } else {
        format!("{waiting} {} ready to send when it appears", if waiting == 1 { "item" } else { "items" }).into()
    });
    ui.set_firewall_button(!ui.get_setup() && needs_firewall(&c.config));

    // The cable shows the transfer in progress.
    let live = s.transfers.iter().find(|t| t.phase == Phase::Active);
    ui.set_flowing(live.is_some());
    if let Some(t) = live {
        ui.set_incoming(!t.sending);
        ui.set_flow(if t.total_bytes == 0 { 0.0 } else { (t.bytes as f64 / t.total_bytes as f64) as f32 });
    }
    let (state, text, note) = match peer {
        Some(p) => {
            let v = speed(p.speed);
            let doing = live.map(|t| if t.sending { "Sending" } else { "Receiving" });
            match p.kind {
                LinkKind::Ethernet if p.speed > 0 && p.speed < 1_000_000_000 => {
                    (3, format!("Slow cable, {v}"), "Another cable may be faster".into())
                }
                LinkKind::Ethernet => (2, doing.unwrap_or("Connected by cable").into(), v),
                LinkKind::Wifi => (2, doing.unwrap_or("Connected by Wi-Fi").into(), "A cable is faster".into()),
                LinkKind::Other => (2, doing.unwrap_or("Connected").into(), v),
            }
        }
        None if plugged => (1, "Searching".into(), "Cable plugged in".into()),
        None => (0, "No cable".into(), String::new()),
    };
    ui.set_link_state(state);
    ui.set_cable_text(text.into());
    ui.set_cable_note(note.into());

    // Requests
    if let Some(r) = s.requests.first() {
        if c.asking != r.id {
            c.asking = r.id;
            ui.set_ask_folder(c.config.save_to.display().to_string().into());
            ui.window().set_minimized(false);
        }
    }
    let free = platform::free_space(std::path::Path::new(ui.get_ask_folder().as_str()));
    let asks = s
        .requests
        .iter()
        .map(|r| Ask {
            id: r.id as i32,
            sender: r.sender.clone().into(),
            title: r.title.clone().into(),
            size: format!("{}, {}", files(r.files), size(r.bytes)).into(),
            code: r.code.clone().into(),
            warning: match free {
                Some(f) if f < r.bytes => {
                    format!("This drive has {} free and needs {}. Choose a folder on another drive.", size(f), size(r.bytes))
                        .into()
                }
                _ => "".into(),
            },
        })
        .collect();
    update(&c.asks, asks);
    if ui.get_confirm_close() && s.transfers.iter().all(|t| t.phase.over()) {
        ui.set_confirm_close(false); // finished while the question was open
    }
    // The transfer in progress gets the big view. A result stays there until it is closed.
    let main = s
        .transfers
        .iter()
        .find(|t| !t.phase.over() && t.phase != Phase::Queued)
        .or_else(|| s.transfers.iter().find(|t| t.phase == Phase::Queued))
        .or_else(|| s.transfers.first().filter(|t| !c.seen.contains(&t.id) && t.phase != Phase::Cancelled(String::new())));
    ui.set_has_card(main.is_some());
    let mut window = "Patchcord".to_owned();
    if let Some(t) = main {
        if (c.still.0, c.still.1) != (t.id, t.moved) || t.phase != Phase::Active || !t.note.is_empty() {
            c.still = (t.id, t.moved, Instant::now());
        }
        let list = c.engine.as_ref().and_then(|e| e.transfer(t.id));
        let rows = list.as_ref().map_or(0, |l| l.list.lock().unwrap().rows.len());
        let show = rows > 1 && !matches!(t.phase, Phase::Failed(_)) || rows > 0 && !t.problems.is_empty();
        ui.set_card(card(t, plugged, peer.is_some(), c.still.2.elapsed(), show));
        if let (Some(l), true) = (&list, show) {
            show_files(ui, &mut c, l, !t.phase.over());
        }
        match &t.phase {
            Phase::Active | Phase::Reconnecting => {
                window = format!(
                    "{}% \u{2013} {}",
                    if t.total_bytes == 0 { 0 } else { t.bytes as u128 * 100 / t.total_bytes as u128 },
                    t.title
                );
                if c.ticks.is_multiple_of(5) {
                    let v = if t.phase == Phase::Active { t.speed as f32 } else { 0.0 };
                    c.speeds.push_back(v);
                    if c.speeds.len() > 60 {
                        c.speeds.pop_front();
                    }
                    let top = c.speeds.iter().cloned().fold(1.0, f32::max);
                    let new = c.speeds.iter().map(|v| v / top).collect();
                    update(&c.graph, new);
                }
            }
            p if p.over() => window = format!("{} \u{2013} Patchcord", if *p == Phase::Done { "Finished" } else { "Stopped" }),
            _ => c.speeds.clear(),
        }
    } else {
        c.files = None;
        c.speeds.clear();
        ui.set_follow(true);
        ui.set_only_failed(false);
    }
    ui.set_window_title(window.into());
    // Flash on the taskbar when something needs a look.
    let news = match (s.requests.first(), main) {
        (Some(r), _) => (r.id, true),
        (None, Some(t)) => (t.id, t.phase.over()),
        _ => c.flashed,
    };
    if news != c.flashed {
        c.flashed = news;
        if news.1 {
            if ui.get_failed_files() > 0 && ui.get_card().show_files {
                ui.set_only_failed(true); // show the reasons first
            }
            use slint::winit_030::winit::window::UserAttentionType::Informational;
            ui.window().with_winit_window(|w| w.request_user_attention(Some(Informational)));
        }
    }
    if s.other_version && peer.is_none() {
        ui.set_notice(
            "The other computer has a different version of Patchcord. Put the same version of Patchcord on both computers."
                .into(),
        );
    }
    update(&c.rows, s.transfers.iter().filter(|t| Some(t.id) != main.map(|m| m.id)).map(row).collect());
}
