//! The language's threads (docs/threads.md): green threads, several contexts of one VM taking
//! turns on the process's one thread, scheduled by the VM (M:1).
//!
//! The running thread's registers and frames are the VM's own (`Vm::regs`, `frames`: what
//! `tc` and compiled code use, unchanged); the others' wait in their [`Thread`], swapped in
//! when one gets the core ([`Vm::switch_to`]). A switch happens only where the VM is outside
//! `tc` and compiled code: a thread blocked (a sleep, a join, a lock taken, a wait; the
//! intrinsic faults [`Fault::Blocked`] and runs again when the scheduler finds it can go
//! on), its slice over (`SLICE` instructions, counted: the same in `tc` and `step`, so the
//! interleaving is the same either way and at any host slicing), a thread ended. Thread 1
//! is the main one, the looper's: its frames empty means the looper is idle.
//!
//! `Ferrite.Lock` (`lock (x) { }`) keeps its owner and count in its own fields; a thread that
//! waits for it is blocked on it, and runs again once it is free. Nothing here is atomic but
//! the intrinsics themselves, which are: one instruction of one thread.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use crate::{Fault, Frame, NO_RET, Slice, Vm};

/// A build without a budget (feature `preempted`): the host says when a slice is over
/// ([`SWITCH`]).
const PREEMPTED: bool = cfg!(feature = "preempted");

/// A preemption word (`Vm::switch`): set (non-zero) when the running thread's slice is over,
/// or its VM is to stop. A `preempted` build counts no instructions, so its runtime's ticker
/// sets the main VM's ([`SWITCH`]) every ~10 ms while there are threads (`Vm::on_threads`);
/// an isolate's is its `Link`'s, set by `Isolate.Stop()`. Read where `tc` branches back or
/// calls and where compiled code enters a loop's head or a method (ART's suspend check): they
/// leave as at a budget's end. Cleared when a thread gets its slice. A counting build never
/// reads it.
pub struct Switch {
    pub(crate) word: AtomicU32,
    /// the word compiled code reads instead (`aot::compile::Ctx::switch`, the VM's; null:
    /// none), so a loop's head reads it with one load
    in_code: AtomicPtr<AtomicU32>,
}

impl Switch {
    pub const fn new() -> Switch {
        Switch {
            word: AtomicU32::new(0),
            in_code: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    /// Set it, from any thread: seen where the running thread branches back or calls.
    pub fn raise(&self) {
        self.word.store(1, Ordering::Relaxed);
        let word = self.in_code.load(Ordering::Relaxed);
        if !word.is_null() {
            // SAFETY: a VM's compiled code's word (`code_reads`), the VM alive while it is
            // set (`forget_code` before an isolate's VM goes)
            unsafe { (*word).store(1, Ordering::Relaxed) };
        }
    }

    /// Its VM's compiled code is gone (an isolate's VM, ending): nothing written there.
    pub(crate) fn forget_code(&self) {
        self.in_code.store(core::ptr::null_mut(), Ordering::Relaxed);
    }

    pub(crate) fn clear(&self) {
        self.word.store(0, Ordering::Relaxed);
    }
}

impl Default for Switch {
    fn default() -> Switch {
        Switch::new()
    }
}

/// The main VM's word (the runtime's: its ticker sets it, `request_switch`).
pub static SWITCH: Switch = Switch::new();

/// The host asks for a switch: the running thread's slice is over (the runtime's ticker,
/// from its own thread).
pub fn request_switch() {
    SWITCH.raise();
}

/// Compiled code is entered with `word` its copy of the VM's `switch`.
#[cfg_attr(not(all(feature = "aot", target_arch = "arm")), allow(dead_code))]
pub(crate) fn code_reads(word: &AtomicU32, switch: &Switch) {
    word.store(switch.word.load(Ordering::Relaxed), Ordering::Relaxed);
    if PREEMPTED {
        switch.in_code.store(word as *const AtomicU32 as *mut AtomicU32, Ordering::Relaxed);
    }
}

/// Whether `vm` is asked to leave its slice (a `preempted` build's).
#[inline(always)]
pub(crate) fn switch_wanted(vm: &Vm) -> bool {
    PREEMPTED && vm.switch().word.load(Ordering::Relaxed) != 0
}

/// The main thread's id (`Thread.CurrentId()` on the looper).
pub(crate) const MAIN: u32 = 1;
/// Threads at most, the main one too.
pub(crate) const MAX_THREADS: usize = 64;
/// Instructions a thread runs before another that can run gets the core.
pub(crate) const SLICE: u64 = 10_000;

/// What a thread waits for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Block {
    None,
    /// `Thread.Yield()`, `Sleep(0)`: runs again after the others that can
    Yield,
    /// `Thread.Sleep`: till `Vm::now` reaches this
    Sleep(u64),
    /// `Thread.Join`: till thread `id` ends, or `until`
    Join { id: u32, until: u64 },
    /// `Lock.Enter`: till the lock is free
    Enter(u32),
    /// `Lock.Wait`: till pulsed or `until`, then the lock free again (its `count` given back)
    Wait { lock: u32, until: u64, count: u32, pulsed: bool, seq: u64 },
    /// an intrinsic's work on the host's thread (`offload`): till its `job` is done
    Job,
    /// an SQLite call: till another thread's off the VM's is back (`Sql::busy`)
    SqlBusy,
}

/// A thread of the language.
pub(crate) struct Thread {
    pub(crate) id: u32,
    /// its `Ferrite.Thread` object (0: the main thread)
    pub(crate) obj: u32,
    /// doesn't keep the process alive
    pub(crate) daemon: bool,
    pub(crate) block: Block,
    /// not started yet: the method its frame 0 runs (`Thread.Run` as its class has it)
    pub(crate) fresh: Option<u32>,
    /// its intrinsic's work on the host's thread (`Block::Job`)
    pub(crate) job: Option<alloc::sync::Arc<crate::offload::Pending>>,
    /// its registers and frames while another runs (while it runs: spares)
    regs: Vec<u32>,
    frames: Vec<Frame>,
    at: u32,
    thrown_at: (u32, u32),
}

impl Thread {
    fn new(id: u32, obj: u32, daemon: bool, max_frames: usize) -> Thread {
        Thread {
            id,
            obj,
            daemon,
            block: Block::None,
            fresh: None,
            job: None,
            regs: Vec::new(),
            frames: Vec::with_capacity(max_frames),
            at: 0,
            thrown_at: (crate::NONE, 0),
        }
    }
}

/// The threads and what the framework's classes for them are.
pub(crate) struct Threads {
    /// the main thread first
    pub(crate) list: Vec<Thread>,
    /// the running one's index
    pub(crate) cur: usize,
    /// `Vm::steps` at which the running thread's slice is over (none: `u64::MAX`)
    pub(crate) switch_at: u64,
    next_id: u32,
    wait_seq: u64,
    /// `Ferrite.Thread`, its `Run`'s vtable slot; `Ferrite.Lock`, its `owner` and `count`
    /// fields (NONE: not in the program)
    thread_class: u32,
    run_slot: u32,
    lock_class: u32,
    owner: u32,
    count: u32,
}

impl Threads {
    pub(crate) fn new(prog: &crate::Program) -> Threads {
        let none = crate::NONE;
        let thread_class = prog.class("Ferrite.Thread").unwrap_or(none);
        let run_slot = (thread_class != none)
            .then(|| prog.find_method(thread_class, "Run"))
            .flatten()
            .map(|m| &prog.methods[m as usize])
            .filter(|m| m.params.len() == 1 && m.vslot != crate::NONE)
            .map_or(none, |m| m.vslot);
        let lock_class = prog.class("Ferrite.Lock").unwrap_or(none);
        let field = |name| {
            (lock_class != none)
                .then(|| prog.find_field(lock_class, name))
                .flatten()
                .map_or(none, u32::from)
        };
        Threads {
            list: alloc::vec![Thread::new(MAIN, 0, false, 0)],
            cur: 0,
            switch_at: u64::MAX,
            next_id: MAIN + 1,
            wait_seq: 0,
            thread_class,
            run_slot,
            lock_class,
            owner: field("owner"),
            count: field("count"),
        }
    }

    /// Whether the scheduler has anything to do: other threads, or the one running blocked.
    #[inline]
    pub(crate) fn busy(&self) -> bool {
        self.list.len() > 1 || self.list[self.cur].block != Block::None
    }

    pub(crate) fn current_id(&self) -> u32 {
        self.list[self.cur].id
    }

    fn alive(&self, id: u32) -> bool {
        self.list.iter().any(|t| t.id == id)
    }

    /// Whether a thread that isn't a daemon is alive besides the main one.
    fn keeps_alive(&self) -> bool {
        self.list[1..].iter().any(|t| !t.daemon)
    }

    /// What the collector must keep of the threads not running: their frames' references
    /// (`refs` tells a method's reference registers), their objects, the locks they wait
    /// for.
    pub(crate) fn roots<'a>(
        &'a self,
        methods: &'a crate::Table<crate::Method>,
    ) -> impl Iterator<Item = u32> + 'a {
        let cur = self.cur;
        let frames = (self.list.iter().enumerate())
            .filter(move |&(i, _)| i != cur)
            .flat_map(move |(_, t)| {
                t.frames.iter().flat_map(move |f| {
                    let m = &methods[f.method as usize];
                    let base = f.base as usize;
                    (0..m.regs as usize)
                        .filter(|&r| m.is_ref_reg(r))
                        .map(move |r| t.regs[base + r])
                })
            });
        let own = self.list.iter().flat_map(|t| {
            let lock = match t.block {
                Block::Enter(l) | Block::Wait { lock: l, .. } => l,
                _ => 0,
            };
            [t.obj, lock]
        });
        frames.chain(own).filter(|&h| h != 0)
    }
}

/// `Lock.WaitOf`'s outcomes.
const TIMED_OUT: u32 = 0;
const PULSED: u32 = 1;
const NOT_OWNER: u32 = 2;

impl Vm {
    /// Give the core to thread `i`: the running one's registers and frames kept in its
    /// `Thread`, `i`'s made the VM's.
    pub(crate) fn switch_to(&mut self, i: usize) {
        let c = self.threads.cur;
        if i == c {
            return;
        }
        let t = &mut self.threads.list[c];
        core::mem::swap(&mut self.regs, &mut t.regs);
        core::mem::swap(&mut self.frames, &mut t.frames);
        (t.at, t.thrown_at) = (self.at, self.thrown_at);
        let t = &mut self.threads.list[i];
        core::mem::swap(&mut self.regs, &mut t.regs);
        core::mem::swap(&mut self.frames, &mut t.frames);
        (self.at, self.thrown_at) = (t.at, t.thrown_at);
        self.threads.cur = i;
    }

    /// The main thread's frame count, wherever its frames are.
    fn main_frames(&self) -> usize {
        if self.threads.cur == 0 { self.frames.len() } else { self.threads.list[0].frames.len() }
    }

    /// When thread `i` can run next (at most `now`: it can; `u64::MAX`: not by time alone).
    fn ready_at(&self, i: usize) -> u64 {
        let t = &self.threads.list[i];
        let free = |l: u32| self.lock_owner(l) == 0;
        match t.block {
            Block::None | Block::Yield => {}
            Block::Sleep(at) => return at,
            Block::Join { id, until } => return if self.threads.alive(id) { until } else { 0 },
            Block::Enter(l) => return if free(l) { 0 } else { u64::MAX },
            Block::Job => return if t.job.as_ref().is_none_or(|p| p.is_done()) { 0 } else { u64::MAX },
            Block::SqlBusy => return if self.sql.busy { u64::MAX } else { 0 },
            Block::Wait { lock, until, pulsed, .. } => {
                return if !pulsed && self.now < until {
                    until
                } else if free(lock) {
                    0
                } else {
                    u64::MAX
                };
            }
        }
        if i != 0 {
            return 0;
        }
        let len = self.main_frames();
        if len == 0 {
            return match self.main_next() {
                crate::Next::At(t) => t,
                crate::Next::Done => u64::MAX,
            };
        }
        // waiting in a Binder transaction: one that comes in is served on top of it
        if self.binder_waiting_at(len) && !self.has_incoming() {
            return u64::MAX;
        }
        0
    }

    /// Pick the thread that runs now: the running one while its slice lasts and it can,
    /// else the next that can after it (round the list). Err: none can (`Wait` till the
    /// earliest one can), or the program is done (the looper done, `Looper.Quit()`, and no
    /// thread but daemons left).
    pub(crate) fn schedule(&mut self) -> Result<(), Slice> {
        // (the host's clock as it runs, where it has one: a message, a sleep's end come due
        // while the threads run; the sim's stays the turn's)
        self.now = self.time_now();
        if self.main_frames() == 0
            && (self.quit || matches!(self.main_next(), crate::Next::Done) && !self.threads.keeps_alive())
        {
            return Err(Slice::Done);
        }
        let (n, cur) = (self.threads.list.len(), self.threads.cur);
        // (a job back already: its thread goes on with its turn)
        if matches!(self.threads.list[cur].block, Block::None | Block::Job)
            && self.steps < self.threads.switch_at
            && !switch_wanted(self)
            && self.ready_at(cur) <= self.now
        {
            return Ok(());
        }
        // the others first, the running one last
        for k in 1..=n {
            let i = (cur + k) % n;
            if self.ready_at(i) <= self.now {
                // (a yield's block is the intrinsic's to clear: it runs again)
                self.switch_to(i);
                self.threads.switch_at = if n > 1 { self.steps.saturating_add(SLICE) } else { u64::MAX };
                self.switch().clear();
                return Ok(());
            }
        }
        let at = (0..n).map(|i| self.ready_at(i)).min().unwrap_or(u64::MAX);
        Err(Slice::Wait(at))
    }

    /// Run the worker thread that has the core (`resume`'s): its frame 0 entered first if it
    /// hasn't started. Ok(true): it ended (gone; the main thread has the core).
    pub(crate) fn run_worker<H: crate::Host>(&mut self, host: &mut H) -> Result<bool, Fault> {
        let cur = self.threads.cur;
        if let Some(mi) = self.threads.list[cur].fresh.take() {
            let obj = self.threads.list[cur].obj;
            self.reserve(0, mi)?;
            self.regs[0] = obj;
            self.enter(mi, 0, 1, NO_RET);
        }
        self.can_block = true;
        let r = self.run(host, 0);
        self.can_block = false;
        if let Ok(true) = r {
            self.switch_to(0);
            self.threads.list.remove(cur);
            if self.threads.list.len() == 1 {
                // the main one alone: no slice to end (else its `slice_end` stays the old
                // one's and a counted run ends at once, every turn)
                self.threads.switch_at = u64::MAX;
            }
            self.threads_changed();
        }
        r
    }

    /// Thread `i` of the list as a report names it: `thread 2 "primes"` (its `Name`, if set).
    pub(crate) fn thread_label(&self, i: usize) -> String {
        let t = &self.threads.list[i];
        let name = self
            .prog
            .class("Ferrite.Thread")
            .and_then(|c| self.prog.find_field(c, "Name"))
            .and_then(|slot| self.heap.get(t.obj, slot as usize))
            .filter(|&h| h != 0)
            .and_then(|h| crate::read_str(&self.heap, h));
        match name {
            Some(n) => alloc::format!("thread {} \"{n}\"", t.id),
            None => alloc::format!("thread {}", t.id),
        }
    }

    /// The host told how many threads there are now (`on_threads`).
    fn threads_changed(&self) {
        if let Some(f) = self.on_threads {
            f(self.threads.list.len());
        }
    }

    /// How many threads the program has (the main one too).
    pub fn threads(&self) -> usize {
        self.threads.list.len()
    }

    /// `tc` or compiled code left at a [`SWITCH`] (`run_to`'s): whether the running one
    /// gives up the core now. Not where it can't (a native's call into the VM), nor with no
    /// other thread: the word cleared, it goes on.
    pub(crate) fn switch_now(&self, yields: bool) -> bool {
        if !switch_wanted(self) {
            return false;
        }
        if yields && self.threads.list.len() > 1 {
            return true;
        }
        self.switch().clear();
        false
    }

    /// The threads but the main one gone, the main one running (the program ends).
    pub(crate) fn end_threads(&mut self) {
        self.switch_to(0);
        let had = self.threads.list.len();
        self.threads.list.truncate(1);
        self.threads.list[0].block = Block::None;
        self.threads.switch_at = u64::MAX;
        if had > 1 {
            self.threads_changed();
        }
    }

    // --- Intrinsics ---

    /// The running thread blocked on `b`: the intrinsic runs again once it can go on. Inside
    /// a native's call into the VM (`invoke`) it can't wait: [`Fault::CantWait`].
    pub(crate) fn wait_for(&mut self, b: Block) -> Result<u32, Fault> {
        if !self.can_block {
            return Err(Fault::CantWait);
        }
        self.threads.list[self.threads.cur].block = b;
        Err(Fault::Blocked)
    }

    /// `Thread.StartOf(thread, daemon)`: a new thread running `thread.Run()`; its id (0:
    /// too many threads, or no `Thread.Run`).
    pub(crate) fn thread_start(&mut self, obj: u32, daemon: bool) -> Result<u32, Fault> {
        let class = self.heap.class_of(obj).ok_or(Fault::NullReference)?;
        let t = &self.threads;
        if t.run_slot == crate::NONE || !self.prog.is_instance(class, t.thread_class) {
            return Err(Fault::InvalidCast);
        }
        if t.list.len() >= MAX_THREADS {
            return Ok(0);
        }
        let mi = self.method_in_slot(obj, self.threads.run_slot);
        let id = self.threads.next_id;
        self.threads.next_id = id.wrapping_add(1).max(MAIN + 1);
        let mut thread = Thread::new(id, obj, daemon, self.limits.max_frames);
        thread.fresh = Some(mi);
        self.threads.list.push(thread);
        // the running thread's slice ends now that another can run
        self.threads.switch_at = self.threads.switch_at.min(self.steps.saturating_add(SLICE));
        // (the run going on checks `slice_end`, set as it began)
        self.slice_end = self.slice_end.min(self.threads.switch_at);
        self.threads_changed();
        Ok(id)
    }

    /// When a time `ms` milliseconds from now is (`ms` < 0: never).
    fn deadline(&self, ms: i32) -> u64 {
        if ms < 0 { u64::MAX } else { self.time_now().saturating_add(ms as u64 * 1000) }
    }

    /// `Thread.Sleep(ms)`: blocked till then (0 or less: a yield).
    pub(crate) fn thread_sleep(&mut self, ms: i32) -> Result<u32, Fault> {
        let deadline = self.deadline(ms.max(0));
        let t = &mut self.threads.list[self.threads.cur];
        if matches!(t.block, Block::Sleep(_) | Block::Yield) {
            // (woken: its time came)
            t.block = Block::None;
            return Ok(0);
        }
        self.wait_for(if ms <= 0 { Block::Yield } else { Block::Sleep(deadline) })
    }

    /// `Thread.JoinOf(id, ms)`: whether thread `id` has ended, waiting `ms` at most for it
    /// (< 0: as long as it takes). A thread that joins itself: false at once.
    pub(crate) fn thread_join(&mut self, id: u32, ms: i32) -> Result<u32, Fault> {
        let until = self.deadline(ms);
        let cur = self.threads.cur;
        if let Block::Join { .. } = self.threads.list[cur].block {
            self.threads.list[cur].block = Block::None;
            return Ok(!self.threads.alive(id) as u32);
        }
        if !self.threads.alive(id) {
            return Ok(1);
        }
        if ms == 0 || id == self.threads.current_id() {
            return Ok(0);
        }
        self.wait_for(Block::Join { id, until })
    }

    /// `Thread.AliveOf(id)`.
    pub(crate) fn thread_alive(&self, id: u32) -> u32 {
        self.threads.alive(id) as u32
    }

    /// `lock`, if it is a `Ferrite.Lock`.
    fn lock_of(&self, lock: u32) -> Result<u32, Fault> {
        let class = self.heap.class_of(lock).ok_or(Fault::NullReference)?;
        let t = &self.threads;
        if t.owner == crate::NONE || t.count == crate::NONE || !self.prog.is_instance(class, t.lock_class) {
            return Err(Fault::InvalidCast);
        }
        Ok(lock)
    }

    /// The thread that holds `lock` (0: none).
    fn lock_owner(&self, lock: u32) -> u32 {
        self.heap.get(lock, self.threads.owner as usize).unwrap_or(0)
    }

    fn set_lock(&mut self, lock: u32, owner: u32, count: u32) {
        self.heap.set(lock, self.threads.owner as usize, owner);
        self.heap.set(lock, self.threads.count as usize, count);
    }

    /// `Lock.EnterOf(lock, wait)`: the lock taken by the running thread (again: counted);
    /// held by another: blocked till it is free (`wait`), else false.
    pub(crate) fn lock_enter(&mut self, lock: u32, wait: bool) -> Result<u32, Fault> {
        let lock = self.lock_of(lock)?;
        let (cur, me) = (self.threads.cur, self.threads.current_id());
        if self.threads.list[cur].block == Block::Enter(lock) {
            self.threads.list[cur].block = Block::None;
        }
        let owner = self.lock_owner(lock);
        let count = self.heap.get(lock, self.threads.count as usize).unwrap_or(0);
        if owner == 0 || owner == me {
            self.set_lock(lock, me, if owner == 0 { 1 } else { count.wrapping_add(1) });
            return Ok(1);
        }
        if !wait {
            return Ok(0);
        }
        self.wait_for(Block::Enter(lock))
    }

    /// `Lock.ExitOf(lock)`: false if the running thread doesn't hold it.
    pub(crate) fn lock_exit(&mut self, lock: u32) -> Result<u32, Fault> {
        let lock = self.lock_of(lock)?;
        if self.lock_owner(lock) != self.threads.current_id() {
            return Ok(0);
        }
        let count = self.heap.get(lock, self.threads.count as usize).unwrap_or(1);
        let left = count.saturating_sub(1);
        self.set_lock(lock, if left == 0 { 0 } else { self.threads.current_id() }, left);
        Ok(1)
    }

    /// `Lock.HeldOf(lock)`: whether the running thread holds it.
    pub(crate) fn lock_held(&self, lock: u32) -> Result<u32, Fault> {
        let lock = self.lock_of(lock)?;
        Ok((self.lock_owner(lock) == self.threads.current_id()) as u32)
    }

    /// `Lock.WaitOf(lock, ms)`: the lock let go (whatever its count) till another thread
    /// pulses it or `ms` pass, then taken again: [`PULSED`], [`TIMED_OUT`], or
    /// [`NOT_OWNER`] at once.
    pub(crate) fn lock_wait(&mut self, lock: u32, ms: i32) -> Result<u32, Fault> {
        let lock = self.lock_of(lock)?;
        let (cur, me) = (self.threads.cur, self.threads.current_id());
        if let Block::Wait { lock: l, count, pulsed, .. } = self.threads.list[cur].block
            && l == lock
        {
            if self.lock_owner(lock) != 0 {
                return Err(Fault::Blocked);
            }
            self.threads.list[cur].block = Block::None;
            self.set_lock(lock, me, count);
            return Ok(if pulsed { PULSED } else { TIMED_OUT });
        }
        if self.lock_owner(lock) != me {
            return Ok(NOT_OWNER);
        }
        if !self.can_block {
            return Err(Fault::CantWait);
        }
        let count = self.heap.get(lock, self.threads.count as usize).unwrap_or(1);
        self.set_lock(lock, 0, 0);
        let (until, seq) = (self.deadline(ms), self.threads.wait_seq);
        self.threads.wait_seq += 1;
        self.wait_for(Block::Wait { lock, until, count, pulsed: false, seq })
    }

    /// `Lock.PulseOf(lock, all)`: the thread waiting on it longest (`all`: every one) told
    /// to go on once it can take the lock; false if the running thread doesn't hold it.
    pub(crate) fn lock_pulse(&mut self, lock: u32, all: bool) -> Result<u32, Fault> {
        let lock = self.lock_of(lock)?;
        if self.lock_owner(lock) != self.threads.current_id() {
            return Ok(0);
        }
        loop {
            let first = (self.threads.list.iter_mut())
                .filter_map(|t| match &mut t.block {
                    Block::Wait { lock: l, pulsed, seq, .. } if *l == lock && !*pulsed => Some((*seq, pulsed)),
                    _ => None,
                })
                .min_by_key(|(seq, _)| *seq);
            let Some((_, pulsed)) = first else { break };
            *pulsed = true;
            if !all {
                break;
            }
        }
        Ok(1)
    }
}
