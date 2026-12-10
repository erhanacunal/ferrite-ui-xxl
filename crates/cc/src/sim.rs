//! The board on the host: apps as processes (a VM each, run in turn on one
//! thread), the window manager (`ferrite_wm`), each window's frames played
//! into its pixels by gfx's software player and the screen composed from
//! them (`ferrite_wm::compose`), all by a clock of its own: the same
//! inputs give the same pixels, for golden tests (`tests/golden.rs`) and
//! `fr sim` (a window on the host's screen).
//!
//! What the board does, as `bsp/exynos4412`'s `main.rs` (a process's
//! slices, its mail, its window's state), `display.rs` (a frame each
//! vsync) and `BoardSystem` (`Ferrite.System`) do it, without the board's
//! parts (the FIMD's windows, the GPU): every frame is composed whole.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use ferrite_format::{Module, window};
use ferrite_gfx::{List, Picture, Scratch, Surface};
use ferrite_abi::msg::Event;
use ferrite_vm::System as _;
use ferrite_vm::{Bases, Fault, FaultAt, Heap, Host, Limits, Native, Natives, PackageInfo, Slice, Vm};
use ferrite_wm::{Anim, Manager, Scene};

use crate::package::{Libraries, build_package, requires_ids};

/// The board's panel and status bar.
pub const WIDTH: i32 = 1280;
pub const HEIGHT: i32 = 800;
pub const BAR_HEIGHT: i32 = 32;
/// Between two vsyncs (the board's panel: 58 Hz; here 60).
pub const FRAME_US: u64 = 16_667;
/// Where no window is (the board's `display::BACKGROUND`).
pub const BACKGROUND: u32 = 0x10_1018;
/// The status bar and the launcher: run by [`Sim::boot`].
pub const STATUS_BAR: &str = "ferrite.statusbar";
pub const LAUNCHER: &str = "ferrite.launcher";

/// Most instructions a process runs at one time before the others' turn.
const SLICE: u64 = 1 << 20;
/// A busy process's pace on the sim's clock: a turn it spent computing (`Slice::Yield`)
/// takes its instructions' time (its isolates' too) at this many a µs (else the clock would creep a µs at a
/// time while a worker computes, the frames starved)
const STEPS_PER_US: u64 = 100;
/// `Ferrite.Input.Insets`.
const INSETS: i32 = -6;
/// `Ferrite.Input.Notice`: for the user, the text; arg its kind.
const NOTICE: i32 = -7;
/// The sim's battery: its level now.
const SIM_BATTERY: u32 = 76;

/// A day of samples every 5 minutes: charging up to full, then on the
/// battery for 8 hours down to [`SIM_BATTERY`].
fn sim_battery_history() -> String {
    let mut out: Vec<String> = Vec::new();
    for i in 0..192 {
        // 16 h: from 35 % charging (2 hours to full), then full
        let level = (35 + i * 65 / 24).min(100);
        out.push(format!("{level}+"));
    }
    for i in 0..96 {
        out.push(format!("{}", 100 - (i * (100 - SIM_BATTERY) / 95)));
    }
    out.join(",")
}

/// The sim's USERDATA (KiB): its size, what is used besides the
/// packages and their files (the journal, others'), the system's files.
const SIM_STORAGE_KB: u64 = 4 * 1024 * 1024;
const SIM_USED_KB: u64 = 1_310_720;
const SIM_SYSTEM_KB: u64 = 18_250;

/// `Ferrite.Input.PackagesChanged`: to every process, a package's id.
const PACKAGES_CHANGED: i32 = -8;
/// `Ferrite.Input.NoticeError`: a title and the reason (an error dialog).
const NOTICE_ERROR: i32 = 1;
/// `Ferrite.Input.NotificationsChanged`: to every process, arg how many.
const NOTIFICATIONS_CHANGED: i32 = -10;
/// `Ferrite.Input.NotificationOpened`: to its app, arg its id.
const NOTIFICATION_OPENED: i32 = -11;
/// `Ferrite.Input.CollapsePanels`: to the status bar, its panel to close.
const COLLAPSE_PANELS: i32 = -12;
const POWER_MENU: i32 = -13;

/// Where the apps come from (`Ferrite.PackageManager`'s packages).
pub trait Packages {
    /// Package `id` and what it requires, dependencies first.
    fn modules(&self, id: &str) -> Result<Vec<Module>, String>;
    /// Every package, in order (its pids not filled in).
    fn infos(&self) -> Vec<PackageInfo>;
    /// Removes package `id` (the checks done: installed, not required).
    fn remove(&mut self, id: &str);
}

/// Packages compiled from their directories (the framework from `lib`):
/// the system image's, but those named [`Dirs::installed`].
pub struct Dirs {
    framework: Module,
    /// (id, module, label), in order
    built: Vec<(String, Module, Option<String>)>,
    installed: Vec<String>,
}

impl Dirs {
    /// The framework built from `lib`, the packages from `dirs`.
    pub fn new(lib: &Path, dirs: &[PathBuf]) -> Result<Dirs, String> {
        let framework = build_package(lib, None)?.0;
        let libs = Libraries {
            framework: framework.clone(),
            dirs: &[],
        };
        let mut built = Vec::new();
        for d in dirs {
            let (m, man) = build_package(d, Some(&libs))?;
            built.push((man.id, m, man.label));
        }
        Ok(Dirs {
            framework,
            built,
            installed: Vec::new(),
        })
    }

    /// Packages `ids` as installed ones (removable), not the image's.
    pub fn installed(mut self, ids: &[&str]) -> Dirs {
        self.installed = ids.iter().map(|s| s.to_string()).collect();
        self
    }

    /// The framework and the example packages of this repository.
    pub fn examples(ids: &[&str]) -> Result<Dirs, String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dirs: Vec<PathBuf> = ids.iter().map(|d| root.join("examples").join(d)).collect();
        Dirs::new(&root.join("lib"), &dirs)
    }
}

impl Packages for Dirs {
    fn modules(&self, id: &str) -> Result<Vec<Module>, String> {
        let (_, m, _) = (self.built.iter().find(|b| b.0 == id))
            .ok_or_else(|| format!("package {id} is not installed"))?;
        let mut out = vec![self.framework.clone()];
        for r in requires_ids(m) {
            if r != self.framework.str(self.framework.name) {
                let dep = self.built.iter().find(|b| b.0 == r);
                out.push(dep.ok_or_else(|| format!("{id} requires {r}"))?.1.clone());
            }
        }
        out.push(m.clone());
        Ok(out)
    }

    fn infos(&self) -> Vec<PackageInfo> {
        let all = std::iter::once(&self.framework).chain(self.built.iter().map(|b| &b.1));
        all.map(|m| {
            let mut p = PackageInfo::of(m, m.write().len() as u64);
            p.installed = self.installed.contains(&p.id);
            p.system = !p.installed;
            p
        })
        .collect()
    }

    fn remove(&mut self, id: &str) {
        self.built.retain(|b| b.0 != id);
        self.installed.retain(|x| x != id);
    }
}

/// A process: its app's VM and its window.
struct Proc {
    pid: u32,
    app: String,
    kind: u16,
    vm: Vm,
    mail: VecDeque<(i32, i32, Option<String>)>,
    /// messages with a region (`Process.SendShared`): handed over as they are, not as bytes
    shared: VecDeque<(i32, i32, Option<String>, ferrite_vm::memory::Region)>,
    /// Binder's for it (transactions, replies, deaths)
    binder: VecDeque<ferrite_abi::binder::Event>,
    /// its HTTP requests' outcomes come (`crate::net`): mail too
    net: Vec<(u32, ferrite_net::Outcome)>,
    /// when it is to run again (MAX: when mail comes)
    wake: u64,
    /// its newest frame, not played yet
    frame: Option<List>,
    /// it has shown one: it has a window
    window: bool,
    /// its window's pixels (its kind's size) and the player's cache
    pixels: Vec<u32>,
    scratch: Scratch,
    /// its frames as words, as the board's go ([`ferrite_gfx::wire`]):
    /// the process's side, the display's
    encoder: ferrite_gfx::wire::Encoder,
    decoder: ferrite_gfx::wire::Decoder,
    shown: bool,
    inset: i32,
    /// it doesn't run: an app while the recent apps show (the board's
    /// `procs::set_frozen`)
    frozen: bool,
}

/// A process that has ended: (pid, app, result).
pub type Ended = (u32, String, String);

/// The board on the host.
pub struct Sim {
    /// its clock, µs
    pub now: u64,
    pub wm: Manager,
    procs: Vec<Proc>,
    pub ended: Vec<Ended>,
    /// for the user, to the app in front at the next frame
    notices: Vec<String>,
    packages: Box<dyn Packages>,
    /// the framework linked once, every process on it (the board's)
    bases: Bases,
    last_pid: u32,
    next_vsync: u64,
    scene: Scene,
    screen: Vec<u32>,
    scratch: Scratch,
    /// what the apps printed, `[pid] ...`
    pub log: Vec<String>,
    /// print the log as it comes (`fr sim`)
    pub echo: bool,
}

impl Sim {
    pub fn new(packages: Box<dyn Packages>) -> Sim {
        // the apps' files: in memory, none yet (`fr sim --data` changes it)
        crate::files::use_memory();
        system_view(|s| {
            s.brightness = SIM_BRIGHTNESS;
            s.wifi = Some(SIM_NETWORKS[0].0.into());
            s.wifi_failed = false;
            s.wifi_off = false;
            s.power = None;
            s.scans = 1;
            s.now = 0;
            s.wall_offset = SIM_TIME * 1_000_000;
            s.time_manual = false;
            s.time_auto = true;
            s.zone = SIM_ZONE;
            s.hour24 = true;
            s.dns = "auto".into();
            s.battery_percent = true;
            s.screen_timeout = 300;
            s.volume = 50;
            s.stay_awake = true;
            s.mixer.stop_all();
            s.mixed_at = 0;
            s.clip = None;
            s.sounds.clear();
            s.last_sound = 0;
            s.notes = Default::default();
        });
        Sim {
            now: 0,
            wm: Manager::new(WIDTH, HEIGHT, BAR_HEIGHT),
            procs: Vec::new(),
            ended: Vec::new(),
            notices: Vec::new(),
            packages,
            bases: Bases::default(),
            last_pid: 0,
            next_vsync: 0,
            scene: Scene::default(),
            screen: vec![BACKGROUND | 0xff00_0000; (WIDTH * HEIGHT) as usize],
            scratch: Scratch::default(),
            log: Vec::new(),
            echo: false,
        }
    }

    /// Setting `key` as an app reads it (`Settings.Get`).
    pub fn setting(&self, key: &str) -> Option<String> {
        ferrite_vm::System::setting(&SIM_SYSTEM, key)
    }

    /// A fact as an app reads it (`Device.Info`).
    pub fn setting_info(&self, key: &str) -> Option<String> {
        ferrite_vm::System::info(&SIM_SYSTEM, key)
    }

    /// As the board boots: the status bar, the launcher, then `apps`.
    pub fn boot(&mut self, apps: &[&str]) -> Result<(), String> {
        for id in [STATUS_BAR, LAUNCHER].iter().chain(apps) {
            self.start(id)?;
        }
        Ok(())
    }

    /// Starts package `id`: its pid.
    pub fn start(&mut self, id: &str) -> Result<u32, String> {
        let pid = self.last_pid + 1;
        self.spawn(pid, id)?;
        Ok(pid)
    }

    fn spawn(&mut self, pid: u32, id: &str) -> Result<(), String> {
        self.last_pid = self.last_pid.max(pid);
        let mods = self.packages.modules(id)?;
        crate::package::no_natives(&mods)?;
        let mut prog = self.bases.link(mods, &mut Console::default())?;
        // (what the user allowed it)
        let info = self.packages.infos().into_iter().find(|p| p.id == id);
        prog.grant(system_view(|s| info.map_or(0, |p| decided(s, &p).0)));
        let mut vm = Vm::new(prog, Limits::default());
        vm.pid = pid;
        vm.system = Some(&SIM_CLIENT);
        vm.shares = Some(&SIM_SHARES);
        vm.files = Some(&SIM_CLIENT);
        let grants = (id.to_string(), vm.prog().permissions);
        system_view(|s| (s.caller, s.grants) = (pid, grants));
        vm.now = self.now;
        let kind = vm.prog().window;
        let (w, h) = self.wm.size(kind);
        vm.screen = (w as u32, h as u32);
        vm.start().map_err(|f| fault_text(&vm, f))?;
        for line in system_view(|s| core::mem::take(&mut s.log)) {
            self.say(format!("[{pid}] {line}"));
        }
        self.procs.push(Proc {
            pid,
            app: id.into(),
            kind,
            vm,
            mail: VecDeque::new(),
            shared: VecDeque::new(),
            binder: VecDeque::new(),
            net: Vec::new(),
            wake: self.now,
            frame: None,
            window: false,
            pixels: vec![0; (w * h) as usize],
            scratch: Scratch::default(),
            encoder: Default::default(),
            decoder: Default::default(),
            shown: true,
            inset: 0,
            frozen: false,
        });
        Ok(())
    }

    /// The running processes: (pid, app).
    pub fn processes(&self) -> Vec<(u32, String)> {
        self.procs.iter().map(|p| (p.pid, p.app.clone())).collect()
    }

    /// The pid of the newest process of package `app`.
    pub fn pid(&self, app: &str) -> Option<u32> {
        self.procs.iter().rev().find(|p| p.app == app).map(|p| p.pid)
    }

    /// A message for process `pid`'s looper (None: the app in front).
    pub fn send(&mut self, pid: Option<u32>, what: i32, arg: i32, text: Option<&str>) -> bool {
        let Some(pid) = pid.or(self.wm.focus()) else {
            return false;
        };
        match self.procs.iter_mut().find(|p| p.pid == pid) {
            Some(p) => {
                p.mail.push_back((what, arg, text.map(String::from)));
                true
            }
            None => false,
        }
    }

    /// A touch on the screen (`what` -2 down, -3 move, -4 up): to the
    /// window under it, as the board's panel does.
    pub fn touch(&mut self, what: i32, x: i32, y: i32) {
        if let Some((pid, x, y)) = self.wm.touch(what, x, y, 0) {
            let arg = x.clamp(0, 4095) | y.clamp(0, 4095) << 12;
            self.send(Some(pid), what, arg, None);
        }
    }

    /// A tap at (`x`, `y`): down, a frame, up, a frame.
    pub fn tap(&mut self, x: i32, y: i32) {
        self.touch(-2, x, y);
        self.run_for(FRAME_US);
        self.touch(-4, x, y);
        self.run_for(FRAME_US);
    }

    /// A finger from (`x0`, `y0`) to (`x1`, `y1`) in `steps` frames.
    pub fn drag(&mut self, (x0, y0): (i32, i32), (x1, y1): (i32, i32), steps: i32) {
        self.touch(-2, x0, y0);
        for i in 1..=steps.max(1) {
            self.run_for(FRAME_US);
            let at = |a: i32, b: i32| a + (b - a) * i / steps.max(1);
            self.touch(-3, at(x0, x1), at(y0, y1));
        }
        self.run_for(FRAME_US);
        self.touch(-4, x1, y1);
        self.run_for(FRAME_US);
    }

    /// The home screen (the status bar's Home): the bar's panel closed.
    pub fn home(&mut self) {
        self.collapse_panels();
        self.wm.home();
    }

    /// The status bar told to close its panel, if it is open (the home key,
    /// the recent apps, back).
    fn collapse_panels(&mut self) -> bool {
        let open = self.wm.bar_open();
        if open {
            let bar = self.wm.bar();
            self.send(bar, COLLAPSE_PANELS, 0, None);
        }
        open
    }

    /// The power key held: the status bar's power menu (`Input.PowerMenu`).
    pub fn power_menu(&mut self) {
        let bar = self.wm.bar();
        if bar.is_some() {
            self.send(bar, POWER_MENU, 0, None);
        }
    }

    /// What an app asked of the power (`PowerManager`): Some(true) off,
    /// Some(false) a restart; the sim does neither.
    pub fn power_asked(&self) -> Option<bool> {
        system_view(|s| s.power)
    }

    /// Android's back key (a phone's): the status bar's panel closed if it
    /// is open, else out of the recent apps to the app that was in front,
    /// else `Input.KeyBack` to the app in front (`Window.Back`).
    pub fn back(&mut self) {
        if self.collapse_panels() {
            return;
        }
        if self.wm.recents() {
            self.recents();
        } else {
            self.send(None, -1, ferrite_wm::keys::BACK, None);
        }
    }

    /// The recent apps, or back from them (the status bar's Recents).
    pub fn recents(&mut self) {
        self.collapse_panels();
        if self.wm.recents() {
            if let Some(top) = self.wm.focus() {
                self.wm.raise(top, Anim::Scale);
            }
        } else {
            self.wm.show_recents();
        }
    }

    /// Runs `us` of the clock: the processes when due, a frame each vsync.
    pub fn run_for(&mut self, us: u64) {
        let end = self.now + us;
        loop {
            self.run_due();
            if self.now >= self.next_vsync {
                self.frame();
                self.next_vsync = self.now + FRAME_US;
            }
            let wake = self.procs.iter().filter(|p| !p.frozen).map(|p| p.wake).min().unwrap_or(u64::MAX);
            let next = wake.max(self.now + 1).min(self.next_vsync);
            if next > end {
                self.now = end;
                for p in &mut self.procs {
                    p.vm.now = end;
                }
                return;
            }
            self.now = next;
        }
    }

    /// Runs until no transition moves (at most `us`).
    pub fn settle(&mut self, us: u64) {
        let end = self.now + us;
        self.run_for(FRAME_US);
        while self.now < end && (self.scene.animating || self.wm.animating()) {
            self.run_for(FRAME_US);
        }
        // the frame after it
        self.run_for(FRAME_US);
    }

    /// The processes due now (or with mail), until none is.
    fn run_due(&mut self) {
        // the network's answers, by the real clock: to their processes
        for d in crate::net::take(None) {
            if let Some(p) = self.procs.iter_mut().find(|p| p.pid == d.pid) {
                p.net.push((d.id, d.outcome));
            }
        }
        for _ in 0..64 {
            let due: Vec<usize> = (0..self.procs.len())
                .filter(|&i| {
                    let p = &self.procs[i];
                    !p.frozen && (p.wake <= self.now || !p.mail.is_empty() || !p.net.is_empty() || !p.shared.is_empty() || !p.binder.is_empty())
                })
                .collect();
            if due.is_empty() {
                return;
            }
            for i in due.into_iter().rev() {
                self.run_one(i);
            }
            self.ask();
        }
    }

    /// Process `i`'s turn: its mail, then a slice.
    fn run_one(&mut self, i: usize) {
        system_view(|s| {
            s.packages = self.packages.infos();
            s.running = self.procs.iter().map(|p| (p.pid, p.app.clone())).collect();
            s.next_pid = self.last_pid + 1;
            s.now = self.now;
            s.caller = self.procs[i].pid;
            s.grants = (self.procs[i].app.clone(), self.procs[i].vm.prog().permissions);
            // the sounds as far as now
            let frames = (self.now.saturating_sub(s.mixed_at) * u64::from(ferrite_audio::RATE) / 1_000_000) as usize;
            if frames > 0 {
                s.mixer.advance(frames);
                s.mixed_at += frames as u64 * 1_000_000 / u64::from(ferrite_audio::RATE);
            }
        });
        let now = self.now;
        let p = &mut self.procs[i];
        p.vm.now = now;
        p.vm.vsync = self.next_vsync.saturating_sub(FRAME_US);
        p.vm.frame_us = FRAME_US;
        // what came for it, as bytes (as the board's mail)
        let events: Vec<Event> = (p.mail.drain(..))
            .map(|(what, arg, text)| Event::Message(what, arg, text, now))
            .chain(p.net.drain(..).map(|(id, outcome)| Event::Http(id, outcome)))
            .chain(p.binder.drain(..).map(Event::Binder))
            .collect();
        for (what, arg, text, region) in p.shared.drain(..) {
            p.vm.deliver_with(what, arg, text.as_deref(), now, Some(region));
        }
        if !events.is_empty() {
            for e in Event::decode_all(&Event::encode_all(&events)).unwrap_or_default() {
                match e {
                    Event::Message(what, arg, text, at) => {
                        p.vm.deliver_at(what, arg, text.as_deref(), at);
                    }
                    Event::Http(id, outcome) => {
                        p.vm.http_done(id, outcome);
                    }
                    Event::Binder(e) => p.vm.binder_event(e),
                    Event::Window(..) | Event::Shared(..) => {}
                }
            }
        }
        let mut console = Console { now };
        // (its isolates' too: run in turns here)
        let before = p.vm.steps + p.vm.isolate_steps;
        let r = p.vm.resume(&mut console, SLICE);
        let ran = p.vm.steps + p.vm.isolate_steps - before;
        let mut bad = None;
        if let Some(f) = p.vm.take_frame() {
            match p.decoder.decode(&p.encoder.encode(&f)) {
                Ok(f) => {
                    p.frame = Some(f);
                    p.window = true;
                }
                Err(e) => bad = Some(format!("its frame refused: {e:?}")),
            }
        }
        let pid = p.pid;
        for line in system_view(|s| core::mem::take(&mut s.log)) {
            self.say(format!("[{pid}] {line}"));
        }
        let p = &mut self.procs[i];
        let mut trace = String::new();
        let result = match r {
            _ if let Some(b) = bad => b,
            Ok(Slice::Yield) => {
                p.wake = now + ran / STEPS_PER_US;
                return;
            }
            Ok(Slice::Wait(t)) => {
                p.wake = t;
                return;
            }
            Ok(Slice::Done) => "ok".to_string(),
            Err(f) => {
                trace = p.vm.fault_trace(f);
                fault_text(&p.vm, f)
            }
        };
        self.end(i, result);
        // (an uncaught exception's stack trace)
        for line in trace.lines() {
            self.say(format!("[{pid}] {line}"));
        }
    }

    fn end(&mut self, i: usize, result: String) {
        let p = self.procs.remove(i);
        system_view(|s| {
            s.mixer.stop_owner(p.pid);
            s.sounds.retain(|_, v| v.0 != p.pid);
            s.running.retain(|r| r.0 != p.pid);
            let out = s.binder.ended(p.pid);
            binder_deliver(s, out);
        });
        self.say(format!("[{}] {} ended: {result}", p.pid, p.app));
        // stopped by a fault or an exception: the app in front is told
        // (the next frame, the window manager without its window)
        if result != "ok" && result != "killed" {
            self.notices.push(p.vm.stopped_notice(&p.app, &result));
        }
        self.ended.push((p.pid, p.app, result));
    }

    /// Ends package `id`'s processes.
    fn stop_package(&mut self, id: &str) {
        while let Some(i) = self.procs.iter().position(|p| p.app == id) {
            self.end(i, "killed".into());
        }
    }

    fn say(&mut self, line: String) {
        if self.echo {
            println!("{line}");
        }
        self.log.push(line);
    }

    /// What the processes asked of the system (`Ferrite.System`).
    fn ask(&mut self) {
        for a in system_view(|s| std::mem::take(&mut s.asks)) {
            match a {
                Ask::Start(pid, id) => match self.spawn(pid, &id) {
                    Ok(()) => self.wm.expect(pid, Anim::Scale),
                    Err(e) => self.say(format!("[{pid}] {e}")),
                },
                Ask::Front(pid) => {
                    self.wm.raise(pid, Anim::Scale);
                }
                Ask::Home => self.home(),
                Ask::ToBack(pid) => {
                    if self.wm.focus() == Some(pid) {
                        self.home();
                    }
                }
                Ask::Recents => self.recents(),
                Ask::Send(pid, what, arg, text) => {
                    self.send(Some(pid), what, arg, text.as_deref());
                }
                Ask::SendShared(pid, what, arg, text, region) => {
                    if let Some(p) = self.procs.iter_mut().find(|p| p.pid == pid) {
                        p.shared.push_back((what, arg, text, region));
                    }
                }
                Ask::Binder(pid, e) => match self.procs.iter_mut().find(|p| p.pid == pid) {
                    Some(p) => p.binder.push_back(e),
                    None => system_view(|s| {
                        if let ferrite_abi::binder::Event::Transaction { txn, oneway: false, .. } = e {
                            let out = s.binder.undeliverable(txn);
                            binder_deliver(s, out);
                        }
                    }),
                },
                Ask::Stop(id) => self.stop_package(&id),
                Ask::Broadcast(what, arg) => {
                    let pids: Vec<u32> = self.procs.iter().map(|p| p.pid).collect();
                    for pid in pids {
                        self.send(Some(pid), what, arg, None);
                    }
                }
                Ask::Opened(app, id) => {
                    let pid = match self.procs.iter().rev().find(|p| p.app == app) {
                        Some(p) => {
                            let pid = p.pid;
                            self.wm.raise(pid, Anim::Scale);
                            Some(pid)
                        }
                        None => {
                            let pid = self.last_pid + 1;
                            match self.spawn(pid, &app) {
                                Ok(()) => {
                                    self.wm.expect(pid, Anim::Scale);
                                    Some(pid)
                                }
                                Err(e) => {
                                    self.say(format!("[{pid}] {e}"));
                                    None
                                }
                            }
                        }
                    };
                    if let Some(pid) = pid {
                        self.send(Some(pid), NOTIFICATION_OPENED, id, None);
                    }
                }
                Ask::Bar(pid, px) => {
                    if self.wm.bar() == Some(pid) {
                        self.wm.expand_bar(px);
                    }
                }
                Ask::Uninstall(id) => {
                    self.stop_package(&id);
                    self.packages.remove(&id);
                    crate::files::clear_app(&id);
                    self.say(format!("{id}: uninstalled"));
                    let pids: Vec<u32> = self.procs.iter().map(|p| p.pid).collect();
                    for pid in pids {
                        self.send(Some(pid), PACKAGES_CHANGED, 1, Some(&id));
                    }
                }
            }
        }
    }

    /// A vsync: the windows to the window manager, its scene, each
    /// window's newest frame played, the screen composed.
    fn frame(&mut self) {
        let live: Vec<(u32, u16)> = (self.procs.iter())
            .filter(|p| p.window)
            .map(|p| (p.pid, p.kind))
            .collect();
        self.wm.sync(&live);
        for pid in self.wm.take_closed() {
            if let Some(i) = self.procs.iter().position(|p| p.pid == pid) {
                self.end(i, "killed".into());
            }
        }
        if let Some(front) = self.wm.focus() {
            for text in core::mem::take(&mut self.notices) {
                self.send(Some(front), NOTICE, NOTICE_ERROR, Some(&text));
            }
        }
        let scene = self.wm.scene(self.now);
        let inset = self.wm.inset_top();
        let seen: Vec<u32> = scene.pids().collect();
        let recents = self.wm.recents();
        for p in &mut self.procs {
            // the apps frozen while the recent apps show
            p.frozen = recents && p.window && p.kind == window::APP;
            // its window on the screen or not, and what covers its top
            let shown = !p.window || seen.contains(&p.pid);
            if shown != p.shown {
                p.shown = shown;
                p.vm.hold_frames(!shown);
            }
            let top = if p.kind == window::STATUS_BAR { 0 } else { inset };
            if top != p.inset {
                p.inset = top;
                p.vm.insets[1] = top as u32;
                p.mail.push_back((INSETS, top, None));
            }
            if let Some(f) = p.frame.take() {
                let (w, h) = self.wm.size(p.kind);
                let (w, h) = (w as usize, h as usize);
                if let Some(mut s) = Surface::new(&mut p.pixels, w, h, w) {
                    f.play_with(&mut s, &mut p.scratch);
                }
            }
        }
        let list = ferrite_wm::compose(&scene.layers, BACKGROUND, WIDTH, HEIGHT);
        let procs = &self.procs;
        let wm = &self.wm;
        let pictures = |id: u32| {
            let p = procs.iter().find(|p| p.pid == id && p.window)?;
            let (w, h) = wm.size(p.kind);
            Picture::new(&p.pixels, w as usize, h as usize, w as usize, true)
        };
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        if let Some(mut s) = Surface::new(&mut self.screen, w, h, w) {
            list.play_over(&mut s, &mut self.scratch, &pictures);
        }
        self.scene = scene;
    }

    /// The screen as last composed: `WIDTH` x `HEIGHT`, XRGB.
    /// The instructions process `pid` has run (0: no such process).
    pub fn steps(&self, pid: u32) -> u64 {
        self.procs.iter().find(|p| p.pid == pid).map_or(0, |p| p.vm.steps)
    }

    pub fn screen(&self) -> &[u32] {
        &self.screen
    }

    /// The scene last shown.
    pub fn scene(&self) -> &Scene {
        &self.scene
    }

    /// Process `pid`'s window: its pixels (as last played), width, height.
    pub fn window(&self, pid: u32) -> Option<(&[u32], usize, usize)> {
        let p = self.procs.iter().find(|p| p.pid == pid && p.window)?;
        let (w, h) = self.wm.size(p.kind);
        Some((&p.pixels, w as usize, h as usize))
    }
}

/// What `Ferrite.System` asked, done after the slice.
enum Ask {
    Start(u32, String),
    Front(u32),
    Home,
    /// the launcher in front if app `pid` is in front
    ToBack(u32),
    Recents,
    Send(u32, i32, i32, Option<String>),
    SendShared(u32, i32, i32, Option<String>, ferrite_vm::memory::Region),
    /// Binder's for process `pid`
    Binder(u32, ferrite_abi::binder::Event),
    /// a package's processes ended
    Stop(String),
    /// those, and the package removed (its own files too)
    Uninstall(String),
    /// a message to every process (Android's broadcasts)
    Broadcast(i32, i32),
    /// the user opened app `.0`'s notification `.1`: the app in front (started if it doesn't
    /// run), told
    Opened(String, i32),
    /// the status bar `.0`'s window shown `.1` px down
    Bar(u32, i32),
}

/// The networks the sim's WiFi finds: name, dBm, channel, secure,
/// supported. Each one's password is [`SIM_PASSWORD`].
const SIM_NETWORKS: [(&str, i32, u8, bool, bool); 4] = [
    ("Ferrite Sim", -52, 6, true, true),
    ("Workshop", -63, 1, true, true),
    ("Guest", -71, 11, false, false),
    ("Office 5G", -80, 36, true, true),
];
const SIM_PASSWORD: &str = "ferrite123";

/// The wall clock when a sim starts: 2026-11-26 09:41:00 UTC (seconds
/// since 2000), and its zone (UTC+03:00).
const SIM_TIME: i64 = 849_001_260;
const SIM_ZONE: i32 = 180;

/// `Settings.Brightness` when a sim starts.
const SIM_BRIGHTNESS: u8 = 50;

/// What `Ferrite.System` sees of the sim running on this thread.
#[derive(Default)]
struct SystemView {
    /// the packages (`Packages::infos`)
    packages: Vec<PackageInfo>,
    /// `Settings.Brightness`, 0..=100 (the sim has no GPU: "gpu" is off)
    brightness: u8,
    /// the WiFi: the saved network (None: none), whether the last join
    /// failed, scans done
    wifi: Option<String>,
    wifi_failed: bool,
    /// `Settings.WifiEnabled` off: the network kept, not joined
    wifi_off: bool,
    /// `PowerManager`'s last ask (true: off), not done
    power: Option<bool>,
    scans: u32,
    /// the sim's clock (µs) as the process running now has it; the wall
    /// clock's offset from it (µs since 2000 UTC); the time's settings
    now: u64,
    wall_offset: i64,
    time_manual: bool,
    time_auto: bool,
    zone: i32,
    hour24: bool,
    /// `Settings.Dns` ("auto" or addresses)
    dns: String,
    /// `Settings.BatteryPercent`
    battery_percent: bool,
    /// `Settings.ScreenTimeout` (seconds, 0: never; the sim's screen
    /// doesn't sleep)
    screen_timeout: u32,
    /// `Settings.Volume`
    volume: u8,
    /// `Settings.StayAwake`
    stay_awake: bool,
    /// `Ferrite.Sound`: what plays, mixed for nothing (no output), as far
    /// as `mixed_at` (the clock's µs)
    mixer: ferrite_audio::Mixer,
    /// the processes' sounds (`System::sound_load`): id → (pid, frames)
    sounds: std::collections::BTreeMap<u32, (u32, std::sync::Arc<ferrite_audio::Pcm>)>,
    last_sound: u32,
    /// the process running now: who a call through [`SIM_CLIENT`] is from;
    /// its app and its permissions (what its calls may ask, `sys::permit`)
    caller: u32,
    grants: (String, u32),
    /// what the user decided of the installed packages' permissions: id →
    /// (allowed, asked); the image's have theirs (the board's `apps::granted`)
    decided: std::collections::BTreeMap<String, (u32, u32)>,
    /// its `Ferrite.Debug` lines this turn (`System::log`)
    log: Vec<String>,
    mixed_at: u64,
    /// `Ferrite.Clipboard` (every app's)
    clip: Option<String>,
    running: Vec<(u32, String)>,
    next_pid: u32,
    asks: Vec<Ask>,
    /// Binder's services, handles and transactions (the board's kernel's the same)
    binder: ferrite_abi::binder::Registry,
    /// `Ferrite.Notifications`: the ones shown
    notes: ferrite_vm::notify::Notifications,
}

impl SystemView {
    /// Process `pid`'s app.
    fn app_of(&self, pid: u32) -> Option<String> {
        self.running.iter().find(|r| r.0 == pid).map(|r| r.1.clone())
    }

    /// Every process told the notifications changed.
    fn notes_changed(&mut self) {
        self.asks.push(Ask::Broadcast(NOTIFICATIONS_CHANGED, self.notes.len() as i32));
    }
}

/// Package `p`'s permissions the user allowed, and those asked about: an image's all it
/// asks for.
fn decided(s: &SystemView, p: &PackageInfo) -> (u32, u32) {
    match p.system {
        true => (p.permissions, p.permissions),
        false => s.decided.get(&p.id).copied().unwrap_or_default(),
    }
}

/// What Binder's registry says to deliver: to the processes that run (a transaction to one
/// that doesn't: its caller answered `Dead`).
fn binder_deliver(s: &mut SystemView, out: ferrite_abi::binder::Out) {
    use ferrite_abi::binder::Event;
    for (to, e) in out {
        if s.running.iter().any(|r| r.0 == to) {
            s.asks.push(Ask::Binder(to, e));
        } else if let Event::Transaction { txn, oneway: false, .. } = e {
            let out = s.binder.undeliverable(txn);
            binder_deliver(s, out);
        }
    }
}

thread_local! {
    static SYSTEM: RefCell<SystemView> = RefCell::default();
}

fn system_view<R>(f: impl FnOnce(&mut SystemView) -> R) -> R {
    SYSTEM.with(|s| f(&mut s.borrow_mut()))
}

/// `Ferrite.SharedMemory` between the sim's processes: regions in the heap, handed over.
struct SimShares;

static SIM_SHARES: SimShares = SimShares;

impl ferrite_vm::memory::Shares for SimShares {
    fn create(&self, len: usize) -> Option<std::sync::Arc<dyn ferrite_vm::memory::Memory>> {
        Some(std::sync::Arc::new(ferrite_vm::memory::HeapMemory::new(len)))
    }

    fn send(
        &self,
        to: u32,
        what: i32,
        arg: i32,
        text: Option<&str>,
        memory: &std::sync::Arc<dyn ferrite_vm::memory::Memory>,
        writable: bool,
    ) -> bool {
        system_view(|s| {
            let known = s.running.iter().any(|r| r.0 == to);
            if known {
                let region = ferrite_vm::memory::Region { memory: memory.clone(), writable };
                s.asks.push(Ask::SendShared(to, what, arg, text.map(String::from), region));
            }
            known
        })
    }
}

/// `Ferrite.System` in the sim: asks it of the sim on this thread.
struct SimSystem;

static SIM_SYSTEM: SimSystem = SimSystem;

/// What the sim's processes ask, as the board's: in bytes ([`ferrite_vm::sys`]), served for the
/// process running now.
static SIM_CLIENT: ferrite_vm::sys::Client = ferrite_vm::sys::Client(sim_call);

fn sim_call(call: &[u8]) -> Vec<u8> {
    let (pid, (app, permissions)) = system_view(|s| (s.caller, s.grants.clone()));
    ferrite_vm::sys::serve_permitted(&SIM_SYSTEM, Some(&crate::files::HOST_FILES), pid, &app, permissions, call)
}

impl ferrite_vm::System for SimSystem {
    fn binder(&self, pid: u32, call: ferrite_abi::binder::Call) -> ferrite_abi::msg::Answer {
        use ferrite_abi::binder::Call;
        use ferrite_abi::msg::Answer;
        system_view(|s| match call {
            Call::AddService(name, id) => Answer::Bool(s.binder.add_service(pid, &name, id)),
            Call::GetService(name) => Answer::OptU32(s.binder.get_service(pid, &name)),
            Call::Transact { target, code, data, refs, oneway } => {
                match s.binder.transact(pid, target, code, data, &refs, oneway) {
                    Ok((txn, out)) => {
                        binder_deliver(s, out);
                        Answer::I64(i64::from(txn))
                    }
                    Err(e) => Answer::I64(i64::from(e)),
                }
            }
            Call::Reply(txn, outcome) => {
                let out = s.binder.reply(pid, txn, outcome);
                binder_deliver(s, out);
                Answer::Unit
            }
            Call::Release(h, n) => {
                let out = s.binder.release(pid, h, n);
                binder_deliver(s, out);
                Answer::Unit
            }
        })
    }

    fn packages(&self) -> Vec<String> {
        system_view(|s| s.packages.iter().map(|p| p.id.clone()).collect())
    }

    fn package(&self, id: &str) -> Option<PackageInfo> {
        system_view(|s| {
            let mut p = s.packages.iter().find(|p| p.id == id)?.clone();
            p.pids = (s.running.iter()).filter(|r| r.1 == id).map(|r| r.0).collect();
            (p.granted, p.asked) = decided(s, &p);
            Some(p)
        })
    }

    /// As the board's (`apps::uninstall`): done after the slice.
    fn uninstall(&self, id: &str) -> Result<(), String> {
        system_view(|s| {
            let p = (s.packages.iter().find(|p| p.id == id)).ok_or(format!("{id} is not installed"))?;
            if !p.installed {
                return Err(format!("{id} is part of the system"));
            }
            if let Some(user) = (s.packages.iter()).find(|q| q.requires.iter().any(|r| r.0 == id)) {
                return Err(format!("{} requires it", user.id));
            }
            s.packages.retain(|p| p.id != id);
            s.running.retain(|r| r.1 != id);
            s.decided.remove(id);
            if s.notes.cancel(id, None) {
                s.notes_changed();
            }
            s.asks.push(Ask::Uninstall(id.into()));
            Ok(())
        })
    }

    /// As the board's (`apps::set_permission`): an installed package's, its processes
    /// stopped.
    fn set_permission(&self, id: &str, bit: u32, allowed: bool) -> bool {
        let asks = system_view(|s| (s.packages.iter().find(|p| p.id == id)).filter(|p| !p.system).map(|p| p.permissions));
        if bit.count_ones() != 1 || asks.unwrap_or(0) & bit == 0 {
            return false;
        }
        system_view(|s| {
            let e = s.decided.entry(id.into()).or_insert((0, 0));
            e.1 |= bit;
            if allowed { e.0 |= bit } else { e.0 &= !bit }
        });
        self.stop(id);
        true
    }

    /// As the board's: its notifications go too (Android's force stop).
    fn stop(&self, id: &str) -> u32 {
        system_view(|s| {
            if s.notes.cancel(id, None) {
                s.notes_changed();
            }
            let n = s.running.iter().filter(|r| r.1 == id).count();
            if n > 0 {
                s.running.retain(|r| r.1 != id);
                s.asks.push(Ask::Stop(id.into()));
            }
            n as u32
        })
    }

    fn start(&self, id: &str) -> Option<u32> {
        system_view(|s| {
            if let Some(&(pid, _)) = s.running.iter().rev().find(|r| r.1 == id) {
                s.asks.push(Ask::Front(pid));
                return Some(pid);
            }
            if !s.packages.iter().any(|p| p.id == id && p.launchable()) {
                return None;
            }
            let pid = s.next_pid;
            s.next_pid += 1;
            s.running.push((pid, id.into()));
            s.asks.push(Ask::Start(pid, id.into()));
            Some(pid)
        })
    }

    fn front(&self, pid: u32) -> bool {
        system_view(|s| {
            let known = s.running.iter().any(|r| r.0 == pid);
            if known {
                s.asks.push(Ask::Front(pid));
            }
            known
        })
    }

    fn home(&self) {
        system_view(|s| s.asks.push(Ask::Home));
    }

    fn recents(&self) {
        system_view(|s| s.asks.push(Ask::Recents));
    }

    fn to_back(&self, pid: u32) -> bool {
        system_view(|s| {
            s.asks.push(Ask::ToBack(pid));
            true
        })
    }

    /// The sim's device: a WiFi that finds [`SIM_NETWORKS`] and joins
    /// one at once (with [`SIM_PASSWORD`]).
    fn info(&self, key: &str) -> Option<String> {
        system_view(|s| {
            let on = s.wifi.as_deref().filter(|_| !s.wifi_off);
            let found = on.and_then(|n| SIM_NETWORKS.iter().find(|k| k.0 == n));
            let joined = found.filter(|_| !s.wifi_failed);
            Some(match key {
                "wifi" => match (on, joined) {
                    (None, _) => "off".into(),
                    (Some(_), None) => "failed".into(),
                    _ => "connected".into(),
                },
                "wifi.available" => "yes".into(),
                "wifi.ssid" => s.wifi.clone()?,
                "wifi.error" if s.wifi_failed && !s.wifi_off => "Couldn't connect: check the password".into(),
                "wifi.scanning" => "no".into(),
                "wifi.scans" => s.scans.to_string(),
                "wifi.networks" => SIM_NETWORKS
                    .iter()
                    .map(|n| format!("{}\t{}\t{}\t{}\t{}\n", n.0, n.1, n.2, n.3 as u8, n.4 as u8))
                    .collect(),
                "wifi.ip" => joined.map(|_| "10.0.2.15".to_string())?,
                "wifi.signal" => joined.map(|n| n.1.to_string())?,
                "wifi.channel" => joined.map(|n| n.2.to_string())?,
                "wifi.mac" => "02:00:00:00:00:01".into(),
                "hostname" => "sim".into(),
                "wifi.dns" if s.dns == "auto" => joined.map(|_| "10.0.2.3".to_string())?,
                "wifi.dns" => s.dns.clone(),
                "time.source" => if s.time_manual { "manual" } else { "network" }.into(),
                // KiB: a 4 GiB USERDATA; the installed packages and the
                // apps' files take of it
                "storage.total" => SIM_STORAGE_KB.to_string(),
                "storage.free" => {
                    let apps: u64 = (s.packages.iter())
                        .filter(|p| p.installed)
                        .map(|p| p.size + crate::files::list(&p.id).len() as u64 * 4096)
                        .sum();
                    (SIM_STORAGE_KB - SIM_USED_KB - apps / 1024).to_string()
                }
                "storage.system" => SIM_SYSTEM_KB.to_string(),
                // a battery going down a point every 20 minutes since it
                // was unplugged, full, 8 hours ago
                "battery.level" => SIM_BATTERY.to_string(),
                "battery.mv" => "3870".into(),
                "battery.status" => "discharging".into(),
                "battery.interval" => "5".into(),
                "battery.history" => sim_battery_history(),
                "statusbar.height" => BAR_HEIGHT.to_string(),
                "device.model" => "Ferrite sim".into(),
                "device.cpu" => "The host's".into(),
                "device.mhz" => "1000".into(),
                "device.gpu" => "None (the software player)".into(),
                "device.firmware" => "sim".into(),
                "device.uptime" => (s.now / 1_000_000).to_string(),
                "memory.total" => (1024 * 1024).to_string(),
                "memory.heap" => (900 * 1024).to_string(),
                "memory.used" => (24 * 1024).to_string(),
                _ => return None,
            })
        })
    }

    fn setting(&self, key: &str) -> Option<String> {
        match key {
            "brightness" => Some(system_view(|s| s.brightness).to_string()),
            "gpu" => Some("off".into()),
            "gpu.available" => Some("no".into()),
            "time.auto" => Some(on_off(system_view(|s| s.time_auto))),
            "time.24h" => Some(on_off(system_view(|s| s.hour24))),
            "battery.percent" => Some(on_off(system_view(|s| s.battery_percent))),
            "time.zone" => Some(system_view(|s| s.zone).to_string()),
            "screen.timeout" => Some(system_view(|s| s.screen_timeout).to_string()),
            "volume" => Some(system_view(|s| s.volume).to_string()),
            "screen.stay_awake" => Some(on_off(system_view(|s| s.stay_awake))),
            "wifi.enabled" => Some(on_off(system_view(|s| !s.wifi_off))),
            "net.dns" => Some(system_view(|s| s.dns.clone())),
            _ => None,
        }
    }

    fn wall_offset_us(&self) -> i64 {
        system_view(|s| s.wall_offset)
    }

    fn clipboard(&self) -> Option<String> {
        system_view(|s| s.clip.clone())
    }

    fn sound_load(&self, pid: u32, pcm: ferrite_audio::Pcm) -> u32 {
        system_view(|s| {
            s.last_sound += 1;
            s.sounds.insert(s.last_sound, (pid, std::sync::Arc::new(pcm)));
            s.last_sound
        })
    }

    fn sound_unload(&self, pid: u32, sound: u32) {
        system_view(|s| {
            if s.sounds.get(&sound).is_some_and(|v| v.0 == pid) {
                s.sounds.remove(&sound);
            }
        });
    }

    fn sound_play(&self, pid: u32, sound: u32, volume: f32, looping: bool) -> u32 {
        system_view(|s| match s.sounds.get(&sound) {
            Some((owner, pcm)) if *owner == pid => s.mixer.play(pid, pcm.clone(), volume, looping),
            _ => 0,
        })
    }

    fn log(&self, _pid: u32, text: &str) {
        system_view(|s| s.log.push(text.into()));
    }

    fn send(&self, to: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
        system_view(|s| {
            let known = s.running.iter().any(|r| r.0 == to);
            if known {
                s.asks.push(Ask::Send(to, what, arg, text.map(String::from)));
            }
            known
        })
    }

    fn sound_stop(&self, pid: u32, id: u32) {
        system_view(|s| s.mixer.stop(pid, id));
    }

    fn notify(&self, pid: u32, id: i32, title: &str, text: &str) -> bool {
        system_view(|s| {
            let Some(app) = s.app_of(pid) else { return false };
            let when = ((s.now as i64 + s.wall_offset) / 1_000_000).clamp(0, u32::MAX as i64) as u32;
            let n = ferrite_vm::Notification { app, id, title: title.into(), text: text.into(), when };
            let shown = s.notes.post(n);
            if shown {
                s.notes_changed();
            }
            shown
        })
    }

    fn cancel_notification(&self, pid: u32, id: Option<i32>) {
        system_view(|s| {
            if let Some(app) = s.app_of(pid)
                && s.notes.cancel(&app, id)
            {
                s.notes_changed();
            }
        });
    }

    fn notifications(&self) -> Vec<ferrite_vm::Notification> {
        system_view(|s| s.notes.list())
    }

    fn open_notification(&self, app: &str, id: i32) -> bool {
        system_view(|s| {
            let there = s.notes.take(app, id).is_some();
            if there {
                s.asks.push(Ask::Opened(app.into(), id));
                s.notes_changed();
            }
            there
        })
    }

    fn dismiss_notification(&self, app: &str, id: i32) {
        system_view(|s| {
            if s.notes.take(app, id).is_some() {
                s.notes_changed();
            }
        });
    }

    /// Neither off nor a restart: what was asked kept for a test
    /// ([`Sim::power_asked`]); false, as nothing will happen.
    fn power(&self, _pid: u32, off: bool) -> bool {
        system_view(|s| s.power = Some(off));
        false
    }

    fn expand_bar(&self, pid: u32, rows: u32) -> bool {
        let px = rows.min(1 << 16) as i32;
        system_view(|s| s.asks.push(Ask::Bar(pid, px)));
        true
    }

    /// Over the host's network (`crate::net`), by the real clock: an app
    /// that uses it isn't the same twice.
    fn http_start(&self, pid: u32, id: u32, request: ferrite_net::Request) -> bool {
        crate::net::start(pid, id, request);
        true
    }

    fn sound_playing(&self, id: u32) -> bool {
        system_view(|s| s.mixer.playing(id))
    }

    fn set_clipboard(&self, text: &str) -> bool {
        system_view(|s| s.clip = Some(text.into()));
        true
    }

    fn set_setting(&self, key: &str, value: &str) -> bool {
        match (key, value) {
            ("brightness", v) => match v.parse::<u8>() {
                Ok(b) if b <= 100 => {
                    system_view(|s| s.brightness = b);
                    true
                }
                _ => false,
            },
            ("gpu", "off") => true,
            ("time.auto", v @ ("on" | "off")) => {
                system_view(|s| {
                    s.time_auto = v == "on";
                    // the network's time: the sim's own again
                    if s.time_auto {
                        s.wall_offset = SIM_TIME * 1_000_000;
                        s.time_manual = false;
                    }
                });
                true
            }
            // (as the board: "auto", or 1 to 3 IPv4 addresses)
            ("net.dns", v) => {
                let v = v.trim();
                let ok = v == "auto"
                    || v.split([',', ' ']).filter(|p| !p.is_empty()).count() <= 3
                        && v.split([',', ' '])
                            .filter(|p| !p.is_empty())
                            .all(|p| p.parse::<std::net::Ipv4Addr>().is_ok());
                if ok && !v.is_empty() {
                    system_view(|s| s.dns = v.into());
                }
                ok && !v.is_empty()
            }
            ("time.24h", v @ ("on" | "off")) => {
                system_view(|s| s.hour24 = v == "on");
                true
            }
            ("screen.stay_awake", v @ ("on" | "off")) => {
                system_view(|s| s.stay_awake = v == "on");
                true
            }
            ("wifi.enabled", v @ ("on" | "off")) => {
                system_view(|s| s.wifi_off = v == "off");
                true
            }
            ("battery.percent", v @ ("on" | "off")) => {
                system_view(|s| s.battery_percent = v == "on");
                true
            }
            ("volume", v) => match v.parse::<u8>() {
                Ok(b) if b <= 100 => {
                    system_view(|s| s.volume = b);
                    true
                }
                _ => false,
            },
            ("screen.timeout", v) => match v.parse::<u32>() {
                Ok(t) if t == 0 || (10..=3600).contains(&t) => {
                    system_view(|s| s.screen_timeout = t);
                    true
                }
                _ => false,
            },
            ("time.zone", v) => match v.parse::<i32>() {
                Ok(z) if (-720..=840).contains(&z) && z % 15 == 0 => {
                    system_view(|s| s.zone = z);
                    true
                }
                _ => false,
            },
            ("time", v) => match v.parse::<i64>() {
                Ok(t) if (631_152_000..3_155_760_000).contains(&t) => {
                    system_view(|s| {
                        s.wall_offset = t * 1_000_000 - s.now as i64;
                        s.time_manual = true;
                    });
                    true
                }
                _ => false,
            },
            ("wifi.scan", _) => {
                system_view(|s| s.scans += 1);
                true
            }
            ("wifi.connect", v) => match v.split_once('\n') {
                Some((ssid, password)) if (8..=63).contains(&password.len()) => {
                    system_view(|s| {
                        let known = SIM_NETWORKS.iter().any(|n| n.0 == ssid && n.4);
                        s.wifi = Some(ssid.into());
                        s.wifi_off = false;
                        s.wifi_failed = !known || password != SIM_PASSWORD;
                    });
                    true
                }
                _ => false,
            },
            ("wifi.forget", _) => system_view(|s| {
                s.wifi_failed = false;
                s.wifi.take().is_some()
            }),
            _ => false,
        }
    }
}

/// The natives of the sim's processes: `Ferrite.Debug`'s, to the system ([`System::log`]).
#[derive(Default)]
struct Console {
    now: u64,
}

const PRINT: u32 = 1;
const LOG: u32 = 2;
const MICROS: u32 = 3;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            ("Ferrite.Debug", "Micros") => Some(Native::open(MICROS)),
            _ => None,
        }
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            PRINT => {
                SIM_CLIENT.log(0, &(args[0] as i32).to_string());
                Ok(0)
            }
            LOG => {
                let text = match args[0] {
                    0 => Some(String::new()),
                    h => ferrite_vm::read_str(heap, h),
                };
                SIM_CLIENT.log(0, &text.ok_or(Fault::BadAccess)?);
                Ok(0)
            }
            MICROS => Ok(self.now as u32),
            _ => Err(Fault::Native(id)),
        }
    }
}

fn fault_text(vm: &Vm, f: FaultAt) -> String {
    vm.fault_text(f)
}

/// `pixels` (`width` x `height`, XRGB) as a 32-bit BMP.
pub fn bmp(pixels: &[u32], width: usize, height: usize) -> Vec<u8> {
    let data = (width * height * 4) as u32;
    let mut out = Vec::with_capacity(54 + data as usize);
    out.extend_from_slice(b"BM");
    for v in [54 + data, 0, 54, 40, width as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    // negative height: rows top-down
    out.extend_from_slice(&(-(height as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    for v in [0, data, 2835, 2835, 0, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for p in &pixels[..width * height] {
        out.extend_from_slice(&(p | 0xff00_0000).to_le_bytes());
    }
    out
}

/// A hash of `pixels`' colours (not their alpha bytes): FNV-1a, 64 bits.
pub fn hash(pixels: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in pixels {
        for b in (p & 0xff_ffff).to_le_bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

fn on_off(b: bool) -> String {
    String::from(if b { "on" } else { "off" })
}
