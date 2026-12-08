//! Isolates (docs/threads.md, step 12; Dart's isolates, web workers): a class of the app run
//! by a VM of its own, its own heap, looper and green threads, the program shared (read only
//! after `Vm::new`). Nothing else is shared: messages are copied both ways (`what`, `arg`,
//! `text`), a `SharedMemory` given with one is the same bytes on both sides.
//!
//! A [`Link`] joins an isolate to the VM that started it: a queue each way behind a spin lock
//! (held for a push or a take, never across a call), the isolate's end, its preemption word
//! (`Isolate.Stop()` sets it), a word its host waits on. Where it runs is the host's
//! ([`Runner`]: a thread of its own, on another core, running a [`Job`]); without one, the
//! parent's `resume` runs it in turn (`Kid::here`), so the sim, `fr run` and the tests stay
//! deterministic.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::memory::Region;
use crate::threads::Switch;
use crate::{Fault, Host, Message, Slice, Vm, Work};

/// Isolates a VM may have at once (running, or their end not told yet).
pub const MAX: usize = 8;
/// Notes a queue holds at most (a full one refuses: `Send` is false).
const QUEUE: usize = 1024;
/// Instructions an isolate run in turn runs each time its parent resumes.
const TURN: u64 = 20_000;
/// A runner's `resume` budget (a `preempted` build has none).
const RUN: u64 = 1_000_000;

/// The framework's class (`lib/Isolate.fr`).
pub(crate) const ISOLATE: &str = "Ferrite.Isolate";

/// A message between an isolate and its parent.
pub struct Note {
    pub what: i32,
    pub arg: i32,
    pub text: Option<String>,
    pub region: Option<Region>,
}

/// What the two sides share (module docs).
pub struct Link {
    busy: AtomicBool,
    inner: UnsafeCell<Inner>,
    /// asked to stop (`Isolate.Stop()`, its parent ended)
    stop: AtomicBool,
    /// the isolate's preemption word (`Vm::switch`): raised to stop it where it runs
    pub(crate) switch: Switch,
    /// bumped by everything the isolate's host waits for (a message for it, a stop): its
    /// host waits while it is unchanged (a futex's word on the board)
    pub word: AtomicU32,
    /// tells the parent's host something came for it (its looper may sleep: the board's
    /// `POKE`); none: it looks each turn
    wake_parent: Option<fn()>,
    /// who runs the isolate, to wake it where it waits on `word`; none: its parent runs it
    runner: Option<&'static dyn Runner>,
}

#[derive(Default)]
struct Inner {
    down: VecDeque<Note>,
    up: VecDeque<Note>,
    /// how it ended (empty: Main and its looper done; else its fault), once it has
    ended: Option<String>,
}

// SAFETY: `inner` is reached only through `with`, holding `busy`; what it holds is `Send`
// (strings, regions: `Arc<dyn Memory + Send + Sync>`).
unsafe impl Sync for Link {}
unsafe impl Send for Link {}

impl Link {
    fn new(runner: Option<&'static dyn Runner>, wake_parent: Option<fn()>) -> Link {
        Link {
            busy: AtomicBool::new(false),
            inner: UnsafeCell::new(Inner::default()),
            stop: AtomicBool::new(false),
            switch: Switch::new(),
            word: AtomicU32::new(0),
            wake_parent,
            runner,
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        while self.busy.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        // SAFETY: `busy` taken: the only reference until it is let go.
        let r = f(unsafe { &mut *self.inner.get() });
        self.busy.store(false, Ordering::Release);
        r
    }

    /// The isolate's host is to look (a message, a stop).
    fn bump(&self) {
        self.word.fetch_add(1, Ordering::Release);
        if let Some(r) = self.runner {
            r.wake(&self.word);
        }
    }

    /// A message for the isolate: whether it was taken (not once it has ended, nor with its
    /// queue full).
    fn send_down(&self, note: Note) -> bool {
        let taken = self.with(|i| {
            if i.ended.is_some() || i.down.len() >= QUEUE {
                return false;
            }
            i.down.push_back(note);
            true
        });
        if taken {
            self.bump();
        }
        taken
    }

    /// A message for the parent: whether it was taken.
    fn send_up(&self, note: Note) -> bool {
        let taken = self.with(|i| {
            if i.up.len() >= QUEUE {
                return false;
            }
            i.up.push_back(note);
            true
        });
        if taken && let Some(w) = self.wake_parent {
            w();
        }
        taken
    }

    /// The isolate ended so: its VM's compiled code no longer written to (the VM goes after
    /// this), what was still coming for it dropped.
    fn end(&self, result: String) {
        self.with(|i| {
            self.switch.forget_code();
            if i.ended.is_none() {
                i.ended = Some(result);
            }
            i.down.clear();
        });
        self.bump();
        if let Some(w) = self.wake_parent {
            w();
        }
    }

    /// Whether it has ended.
    pub fn ended(&self) -> bool {
        self.with(|i| i.ended.is_some())
    }

    /// `Isolate.Stop()`: it stops where it runs (its word raised under the lock: not once
    /// it has ended, when its VM may be gone).
    fn ask_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.with(|i| {
            if i.ended.is_none() {
                self.switch.raise();
            }
        });
        self.bump();
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// Who runs isolates on threads of their own (the host's, `Vm::runner`).
pub trait Runner: Sync {
    /// Runs `job` somewhere ([`Job::run`]), or gives it back (the parent runs it in turn).
    fn run(&self, job: Job) -> Result<(), Job>;

    /// `word` changed: the isolate waiting on it (`Job::run`'s `wait`) is to look.
    fn wake(&self, word: &AtomicU32);
}

/// An isolate for a [`Runner`]: its VM, started already.
pub struct Job {
    vm: Box<Vm>,
    link: Arc<Link>,
}

impl Job {
    /// The isolate's VM, to set up for where it runs (`time_us`, `aot`, ...) before `run`.
    pub fn vm(&mut self) -> &mut Vm {
        &mut self.vm
    }

    /// Runs the isolate until its looper is done, it faults, or it is stopped: `wait(word,
    /// seen, until)` while it has nothing to run, to return once `word` isn't `seen` or the
    /// VM's clock (`time_us`) reaches `until` (`u64::MAX`: no time). Then its end is told
    /// and its VM goes.
    pub fn run<H: Host>(self, host: &mut H, mut wait: impl FnMut(&AtomicU32, u32, u64)) {
        let Job { mut vm, link } = self;
        let result = loop {
            let seen = link.word.load(Ordering::Acquire);
            if let Some(t) = vm.time_us {
                vm.now = vm.now.max(t());
            }
            match vm.resume(host, RUN) {
                Ok(Slice::Yield) => {}
                Ok(Slice::Wait(until)) => wait(&link.word, seen, until),
                Ok(Slice::Done) => break String::new(),
                Err(f) => break end_text(&vm, f),
            }
        };
        link.end(result);
        drop(vm);
    }
}

/// How an isolate that faulted ended (`Isolate.OnExit`'s error).
fn end_text(vm: &Vm, f: crate::FaultAt) -> String {
    match f.fault {
        Fault::Stopped => "stopped".into(),
        _ => vm.fault_text(f),
    }
}

/// An isolate a VM started (`Vm::kids`).
pub(crate) struct Kid {
    /// its number in this VM (`Isolate.id`), from 1
    id: u32,
    /// its `Ferrite.Isolate` object: a root until its end is told
    obj: u32,
    link: Arc<Link>,
    /// run by this VM's `resume` in turn (no `Runner`, or it gave it back)
    here: Option<Box<Vm>>,
    /// its end queued to be told (`Isolate.Exited`): it goes when that runs
    told: bool,
}

/// What an isolate's message to its parent is (`Work::Isolate`).
pub(crate) enum Came {
    Note(Note),
    /// it ended: None fine, else its fault
    End(Option<String>),
}

impl Vm {
    /// The preemption word it reads (`threads::Switch`).
    #[inline(always)]
    pub(crate) fn switch(&self) -> &Switch {
        // SAFETY: `threads::SWITCH`, or its link's, in the `Arc` it holds (`parent`)
        unsafe { &*self.switch }
    }

    /// Whether it is to stop: the host's `stop`, or an isolate's parent asked.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.is_some_and(|f| f()) || self.parent.as_ref().is_some_and(|l| l.stopping())
    }

    /// Whether it is an isolate (what it can't do: `Fault::InIsolate`).
    pub fn in_isolate(&self) -> bool {
        self.parent.is_some()
    }

    /// `Isolate.Start`: class `name` of the program run by an isolate, `obj` its
    /// `Ferrite.Isolate`: its id, 0 when it can't be (no such class, not one with a
    /// constructor and `Main`, too many).
    pub(crate) fn isolate_start(&mut self, obj: u32, name: &str) -> u32 {
        let Some(class) = self.prog.class(name) else {
            return 0;
        };
        if self.kids.len() >= MAX {
            return 0;
        }
        let link = Arc::new(Link::new(self.runner, if self.runner.is_some() { self.wake } else { None }));
        let mut vm = Box::new(Vm::on(self.prog.clone(), self.limits));
        vm.clock = self.clock;
        vm.clock_per_us = self.clock_per_us;
        vm.time_us = self.time_us;
        vm.now = self.now;
        vm.frame_us = self.frame_us;
        vm.pid = self.pid;
        vm.system = self.system;
        vm.files = self.files;
        vm.shares = self.shares;
        vm.screen = self.screen;
        vm.density = self.density;
        vm.insets = self.insets;
        vm.threaded = self.threaded;
        vm.switch = &link.switch;
        vm.parent = Some(link.clone());
        if vm.start_class(class).is_err() {
            return 0;
        }
        let here = match self.runner {
            Some(r) => r.run(Job { vm, link: link.clone() }).err().map(|j| j.vm),
            None => Some(vm),
        };
        if here.is_some() {
            self.isolates_next = 0;
        }
        self.kids_last += 1;
        self.kids.push(Kid {
            id: self.kids_last,
            obj,
            link,
            here,
            told: false,
        });
        self.kids_last
    }

    fn kid(&self, id: u32) -> Option<&Kid> {
        self.kids.iter().find(|k| k.id == id)
    }

    /// `Isolate.Send`: whether it was taken.
    pub(crate) fn isolate_send(&mut self, id: u32, note: Note) -> bool {
        let Some(k) = self.kid(id) else {
            return false;
        };
        let (taken, here) = (k.link.send_down(note), k.here.is_some());
        if taken && here {
            self.isolates_next = 0;
        }
        taken
    }

    pub(crate) fn isolate_stop(&mut self, id: u32) {
        if let Some(k) = self.kid(id) {
            k.link.ask_stop();
            if k.here.is_some() {
                self.isolates_next = 0;
            }
        }
    }

    pub(crate) fn isolate_alive(&self, id: u32) -> bool {
        self.kid(id).is_some_and(|k| !k.link.ended())
    }

    /// `Isolate.SendToParent`: whether it was taken (false: not an isolate).
    pub(crate) fn send_to_parent(&mut self, note: Note) -> bool {
        self.parent.as_ref().is_some_and(|l| l.send_up(note))
    }

    /// Its isolates stopped (it ends): those it ran in turn gone, the others' runners told.
    pub(crate) fn stop_isolates(&mut self) {
        for k in core::mem::take(&mut self.kids) {
            k.link.ask_stop();
            if let Some(vm) = k.here {
                k.link.end("stopped".into());
                drop(vm);
            }
        }
    }

    /// `resume`'s first: an isolate takes what its parent sent (Err: it is to stop); then
    /// its own isolates run in turn and what they sent is queued for the looper. When one
    /// of those wants to run next (`now` or before: at once; u64::MAX: when something
    /// comes).
    pub(crate) fn isolates_turn<H: Host>(&mut self, host: &mut H) -> Result<u64, Fault> {
        if let Some(link) = &self.parent {
            if link.stopping() {
                return Err(Fault::Stopped);
            }
            let notes = link.with(|i| core::mem::take(&mut i.down));
            for n in notes {
                self.deliver_with(n.what, n.arg, n.text.as_deref(), self.now, n.region);
            }
        }
        if self.kids.is_empty() {
            return Ok(u64::MAX);
        }
        let mut kids = core::mem::take(&mut self.kids);
        let mut next = u64::MAX;
        for k in kids.iter_mut() {
            if let Some(vm) = k.here.as_mut() {
                vm.now = vm.now.max(self.now);
                let before = vm.steps + vm.isolate_steps;
                let r = vm.resume(host, TURN);
                self.isolate_steps += vm.steps + vm.isolate_steps - before;
                let end = match r {
                    Ok(Slice::Yield) => {
                        next = 0;
                        None
                    }
                    Ok(Slice::Wait(t)) => {
                        next = next.min(t);
                        None
                    }
                    Ok(Slice::Done) => Some(String::new()),
                    Err(f) => Some(end_text(vm, f)),
                };
                if let Some(end) = end {
                    k.link.end(end);
                    k.here = None;
                }
            }
            if k.told {
                continue;
            }
            let (notes, ended) = k.link.with(|i| (core::mem::take(&mut i.up), i.ended.clone()));
            for n in notes {
                self.queue_from(k.obj, Came::Note(n));
            }
            if let Some(e) = ended {
                k.told = true;
                self.queue_from(k.obj, Came::End((!e.is_empty()).then_some(e)));
            }
        }
        // (one started meanwhile: none, `resume` runs no code here)
        self.kids = kids;
        Ok(next)
    }

    fn queue_from(&mut self, obj: u32, came: Came) {
        self.posted += 1;
        self.messages.push(Message {
            due: self.now,
            seq: self.posted,
            frame: false,
            work: Work::Isolate(obj, Box::new(came)),
        });
    }

    /// Its isolates' objects (roots: their messages come to them).
    pub(crate) fn isolate_roots(kids: &[Kid]) -> impl Iterator<Item = u32> + '_ {
        kids.iter().map(|k| k.obj)
    }

    /// How many of its isolates run (not ended yet).
    pub fn isolates(&self) -> usize {
        self.kids.iter().filter(|k| !k.link.ended()).count()
    }

    /// Whether it has isolates (it lives on while it does).
    pub(crate) fn has_isolates(&self) -> bool {
        !self.kids.is_empty()
    }

    /// What `resume` gives back: no wait past when its isolates run in turn want to run
    /// again (`isolates_next`: by their last turn, sooner for one started or sent to
    /// meanwhile).
    pub(crate) fn with_isolates(&self, slice: Slice) -> Slice {
        let next = self.isolates_next;
        match slice {
            Slice::Wait(_) if next <= self.now => Slice::Yield,
            Slice::Wait(t) => Slice::Wait(t.min(next)),
            s => s,
        }
    }

    /// Frame 0 for what isolate `obj` sent: its `Receive(what, arg, text)` (a region taken
    /// by `Isolate.Received()`), or `Exited(error)` (the isolate then forgotten).
    pub(crate) fn enter_isolate(&mut self, obj: u32, came: Came) -> Result<bool, Fault> {
        self.event = None;
        self.received = None;
        let class = self.prog.class(ISOLATE).ok_or(Fault::BadAccess)?;
        let (name, args, region) = match came {
            Came::Note(n) => {
                let text = match n.text {
                    Some(t) => self.new_string(t.as_bytes())?,
                    None => 0,
                };
                ("Receive", [obj, n.what as u32, n.arg as u32, text], n.region)
            }
            Came::End(e) => {
                let text = match e {
                    Some(t) => self.new_string(t.as_bytes())?,
                    None => 0,
                };
                // forgotten: `obj` a root in the frame from here on
                self.kids.retain(|k| k.obj != obj);
                ("Exited", [obj, text, 0, 0], None)
            }
        };
        self.received = region;
        let mi = self.prog.find_method(class, name).ok_or(Fault::BadAccess)?;
        let argc = self.prog.methods[mi as usize].params.len().min(args.len());
        self.reserve(0, mi)?;
        self.regs[..argc].copy_from_slice(&args[..argc]);
        self.enter(mi, 0, argc, crate::NO_RET);
        Ok(true)
    }
}
