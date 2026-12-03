//! Processes in user mode (docs/plan.md, "Processes isolated by the MMU", step 2): a program
//! of the image (`user/`, built by `build.rs` into `PROGRAMS`) run unprivileged in an address
//! space of its own, on CPU1-2 beside the VMs' processes, in the same table (`procs`: pids,
//! `fr ps`, `fr stop`).
//!
//! - **Pages** come from a pool taken from the heap in 16 MiB pieces ([`Page`]); a process's
//!   [`Space`] owns those it maps, and gives them back when it ends.
//! - **Loading**: the program's ELF (`ferrite_abi::elf`) mapped where its segments say (code
//!   read and run, data read and write, never both), a stack under `STACK_TOP`, the shared page
//!   (the clocks, [`publish_clocks`]) read only at `SHARED_VA`.
//! - **Running**: its task enters user mode until a call, an interrupt or a fault; the calls
//!   are `ferrite_abi::call`'s. The kernel touches a process's memory only by the physical
//!   page its table maps ([`Space::copy_in`] / [`Space::copy_out`]: what the process itself
//!   could read, or write).
//! - **Time**: the core's MCT local timer ticks every 2 ms while a process is in user mode
//!   ([`on_interrupt`]), so one that never calls is taken off the core after its slice, as a
//!   VM's after its instructions.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::num::NonZeroU8;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use embassy_executor::Spawner;
use embassy_time::Instant;
use ferrite_abi::msg::{Answer, Boot, Call, Event};
use ferrite_abi::{self as abi, Clocks, Error, Shared, call, elf, prot};

use crate::hal::user::{self, Access, AddressSpace, Context, Exit, FaultKind};
use crate::hal::{Gic, LocalTimer, Mct, SpinLock, cpu, mmu, soc};
use crate::out::say;
use crate::process::{wake, yield_now};
use crate::{clock, procs};

include!(concat!(env!("OUT_DIR"), "/programs.rs"));

const PAGE: usize = abi::PAGE_SIZE;
const _: () = assert!(PAGE == user::PAGE_SIZE);
const _: () = assert!(abi::USER_START == mmu::USER_START && abi::USER_END == mmu::USER_END);

/// A turn in user mode: ~5 ms (the VMs' `procs::SLICE`).
const SLICE_US: u64 = 5_000;
/// The tick while user code runs.
const TICK_US: u32 = 2_000;
/// What a `LOG` call may print at once.
const LOG_MAX: usize = 4096;

// The page pool.

/// The pool grows by this much at a time, from the heap, and gives a piece back once none of
/// its pages is in use (a process's memory is the kernel's heap's again after it).
const POOL_PIECE: usize = 16 << 20;
/// And to this much at most.
const POOL_MAX: usize = 512 << 20;

/// A piece of the pool: where it starts, its free pages.
struct Piece {
    at: usize,
    free: Vec<usize>,
}

struct Pool {
    /// by address
    pieces: Vec<Piece>,
}

static POOL: SpinLock<Pool> = SpinLock::new(Pool { pieces: Vec::new() });

const PIECE_PAGES: usize = POOL_PIECE / PAGE;

impl Pool {
    /// A free page: of the piece most in use that has one (so that the others empty), else of
    /// a new piece.
    fn take(&mut self) -> Option<usize> {
        let best = (self.pieces.iter_mut())
            .filter(|p| !p.free.is_empty())
            .min_by_key(|p| p.free.len());
        if let Some(p) = best {
            return p.free.pop();
        }
        if self.pieces.len() * POOL_PIECE >= POOL_MAX {
            return None;
        }
        let layout = Layout::from_size_align(POOL_PIECE, PAGE).unwrap();
        // SAFETY: a non-zero size; freed with the same layout in `give`.
        let at = unsafe { alloc::alloc::alloc(layout) } as usize;
        if at == 0 {
            return None;
        }
        let mut free = Vec::new();
        if free.try_reserve_exact(PIECE_PAGES).is_err() {
            // SAFETY: just allocated with `layout`, no one's.
            unsafe { alloc::alloc::dealloc(at as *mut u8, layout) };
            return None;
        }
        free.extend((0..PIECE_PAGES).rev().map(|i| at + i * PAGE));
        let i = self.pieces.partition_point(|p| p.at < at);
        self.pieces.insert(i, Piece { at, free });
        self.pieces[i].free.pop()
    }

    /// Page `page` free again; its piece back to the heap if it is all free.
    fn give(&mut self, page: usize) {
        let i = self.pieces.partition_point(|p| p.at <= page) - 1;
        let piece = &mut self.pieces[i];
        debug_assert!(page < piece.at + POOL_PIECE);
        piece.free.push(page);
        if piece.free.len() == PIECE_PAGES {
            let piece = self.pieces.remove(i);
            let layout = Layout::from_size_align(POOL_PIECE, PAGE).unwrap();
            // SAFETY: allocated by `take` with this layout; none of its pages is in use.
            unsafe { alloc::alloc::dealloc(piece.at as *mut u8, layout) };
        }
    }
}

/// A zeroed page of the pool, owned: back to the pool when dropped.
struct Page(usize);

impl Page {
    fn new() -> Option<Page> {
        let at = POOL.lock().take()?;
        // SAFETY: a page of the pool, no one's now.
        unsafe { core::ptr::write_bytes(at as *mut u8, 0, PAGE) };
        Some(Page(at))
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        POOL.lock().give(self.0);
    }
}

/// The pool's pages: in use, in all.
pub fn pool_pages() -> (usize, usize) {
    let pool = POOL.lock();
    let all = pool.pieces.len() * PIECE_PAGES;
    (all - pool.pieces.iter().map(|p| p.free.len()).sum::<usize>(), all)
}

// The shared page: the clocks.

/// Its physical address (0: not made yet).
static SHARED: AtomicUsize = AtomicUsize::new(0);
static SHARED_MADE: SpinLock<Option<Page>> = SpinLock::new(None);

fn shared_page() -> Option<usize> {
    let mut made = SHARED_MADE.lock();
    if made.is_none() {
        let page = Page::new()?;
        SHARED.store(page.0, Ordering::Release);
        *made = Some(page);
        drop(made);
        publish_clocks();
    }
    Some(SHARED.load(Ordering::Acquire))
}

/// The clocks into the shared page, if there is one: CPU0, at each vsync (one writer).
pub fn publish_clocks() {
    let at = SHARED.load(Ordering::Acquire);
    if at == 0 {
        return;
    }
    let c = Clocks {
        frame_us: procs::FRAME_US.load(Ordering::Relaxed),
        vsync_us: procs::VSYNC_US.load(Ordering::Acquire),
        wall_offset_us: clock::offset_us(),
    };
    // SAFETY: the shared page, never freed; processes only read it.
    unsafe { Shared::write(at as *mut Shared, c) };
}

// ASIDs.

static ASIDS: SpinLock<[bool; 256]> = SpinLock::new([false; 256]);

struct Asid(NonZeroU8);

impl Asid {
    fn new() -> Option<Asid> {
        let mut a = ASIDS.lock();
        let i = (1..256).find(|&i| !a[i])?;
        a[i] = true;
        Some(Asid(NonZeroU8::new(i as u8).unwrap()))
    }
}

impl Drop for Asid {
    fn drop(&mut self) {
        ASIDS.lock()[self.0.get() as usize] = false;
    }
}

// A process's memory.

/// A process's address space and the pages it owns.
struct Space {
    // (in this order: the table's entries gone and its TLB entries forgotten before the pages
    // go back to the pool and the ASID to others)
    table: AddressSpace,
    pages: BTreeMap<usize, Page>,
    _asid: Asid,
    /// Bytes mapped by `MAP`.
    mapped: usize,
}

fn access(p: u32) -> Option<Access> {
    match p {
        prot::READ => Some(Access::READ),
        prot::WRITE => Some(Access::WRITE),
        prot::EXEC => Some(Access::EXEC),
        _ => None,
    }
}

/// `len` bytes at `va`: whole pages of the window, not the shared page.
fn pages(va: usize, len: usize) -> Result<core::ops::Range<usize>, Error> {
    let end = va.checked_add(len).ok_or(Error::Invalid)?;
    let ok = va.is_multiple_of(PAGE)
        && len.is_multiple_of(PAGE)
        && len > 0
        && va >= abi::USER_START
        && end <= abi::SHARED_VA;
    if ok { Ok(va..end) } else { Err(Error::Invalid) }
}

impl Space {
    fn new() -> Option<Space> {
        let asid = Asid::new()?;
        let mut table = AddressSpace::new(asid.0);
        let shared = shared_page()?;
        // SAFETY: the shared page is the kernel's for good; processes may only read it.
        unsafe { table.map(abi::SHARED_VA, shared, Access::READ) }.ok()?;
        Some(Space { table, pages: BTreeMap::new(), _asid: asid, mapped: 0 })
    }

    /// Fresh pages over `range` (none mapped there yet), with `access`; all or none.
    fn map_new(&mut self, range: core::ops::Range<usize>, access: Access) -> Result<(), Error> {
        if range.clone().step_by(PAGE).any(|va| self.pages.contains_key(&va)) {
            return Err(Error::Exists);
        }
        for va in range.clone().step_by(PAGE) {
            let Some(page) = Page::new() else {
                self.unmap(range.start..va);
                return Err(Error::NoMemory);
            };
            // SAFETY: a fresh page of the pool, this process's from now (`pages` owns it).
            if unsafe { self.table.map(va, page.0, access) }.is_err() {
                self.unmap(range.start..va);
                return Err(Error::Invalid);
            }
            self.pages.insert(va, page);
        }
        Ok(())
    }

    fn unmap(&mut self, range: core::ops::Range<usize>) {
        for va in range.step_by(PAGE) {
            if self.pages.remove(&va).is_some() {
                self.table.unmap(va);
            }
        }
    }

    /// What `va..va + len` holds, if the process can read all of it.
    fn copy_in(&self, va: usize, len: usize) -> Result<Vec<u8>, Error> {
        let mut out = Vec::with_capacity(len);
        let mut at = va;
        while out.len() < len {
            let (pa, _) = self.table.translate(at).ok_or(Error::Fault)?;
            let n = (PAGE - at % PAGE).min(len - out.len());
            // SAFETY: a page this process maps (the pool's or the shared one: DRAM, the
            // identity mapping's), `n` bytes within it.
            out.extend_from_slice(unsafe { core::slice::from_raw_parts(pa as *const u8, n) });
            at += n;
        }
        Ok(out)
    }

    /// `data` written at `va`, if the process could write all of it itself.
    fn copy_out(&self, va: usize, data: &[u8]) -> Result<(), Error> {
        let mut spans = Vec::new();
        let (mut at, mut done) = (va, 0);
        while done < data.len() {
            let (pa, a) = self.table.translate(at).ok_or(Error::Fault)?;
            if !a.write {
                return Err(Error::Fault);
            }
            let n = (PAGE - at % PAGE).min(data.len() - done);
            spans.push((pa, done, n));
            at += n;
            done += n;
        }
        for (pa, from, n) in spans {
            // SAFETY: as `copy_in`'s, a page the process may write.
            unsafe { core::ptr::copy_nonoverlapping(data[from..].as_ptr(), pa as *mut u8, n) };
        }
        Ok(())
    }

    /// The program in `file` mapped, its stack too: where it starts.
    fn load(&mut self, file: &[u8]) -> Result<u32, String> {
        let program = elf::parse(file).map_err(|e| format!("not a program: {e:?}"))?;
        for s in program.segments() {
            let s = s.map_err(|e| format!("not a program: {e:?}"))?;
            if s.write && s.exec {
                return Err(format!("a segment at {:#x} both written and run", s.vaddr));
            }
            let start = s.vaddr as usize & !(PAGE - 1);
            let end = (s.vaddr as usize + s.memsz as usize).next_multiple_of(PAGE);
            if s.memsz == 0 {
                continue;
            }
            let range = pages(start, end - start)
                .ok()
                .filter(|r| r.end <= abi::STACK_TOP - abi::STACK_SIZE - PAGE)
                .ok_or_else(|| format!("a segment at {:#x} outside the program's place", s.vaddr))?;
            let a = if s.exec { Access::EXEC } else if s.write { Access::WRITE } else { Access::READ };
            self.map_new(range.clone(), a).map_err(|e| format!("segment at {:#x}: {e:?}", s.vaddr))?;
            // its bytes, by the physical pages (written by the kernel whatever the access)
            let bytes = s.bytes(program.file());
            let mut done = 0;
            while done < bytes.len() {
                let at = s.vaddr as usize + done;
                let pa = self.pages[&(at & !(PAGE - 1))].0 + at % PAGE;
                let n = (PAGE - at % PAGE).min(bytes.len() - done);
                // SAFETY: a page just mapped for this segment, `n` bytes within it.
                unsafe { core::ptr::copy_nonoverlapping(bytes[done..].as_ptr(), pa as *mut u8, n) };
                done += n;
            }
            if s.exec {
                for va in range.step_by(PAGE) {
                    user::sync_code(self.pages[&va].0, PAGE);
                }
            }
        }
        let stack = abi::STACK_TOP - abi::STACK_SIZE..abi::STACK_TOP;
        self.map_new(stack, Access::WRITE).map_err(|e| format!("stack: {e:?}"))?;
        Ok(program.entry)
    }
}

// The tick.

/// Per core: its local timer runs (it ticks for user code only).
static TICKING: [AtomicBool; soc::CPU_COUNT] = [const { AtomicBool::new(false) }; soc::CPU_COUNT];
static TICK_READY: [AtomicBool; soc::CPU_COUNT] = [const { AtomicBool::new(false) }; soc::CPU_COUNT];

fn tick_on() {
    let core = cpu::id();
    if !TICK_READY[core].swap(true, Ordering::Relaxed) {
        // (a PPI: enabled by the core it is for)
        Gic::new().enable(soc::MCT_LOCAL_IRQ);
    }
    if !TICKING[core].swap(true, Ordering::Relaxed) {
        LocalTimer::this_cpu().start_periodic(soc::MCT_CLOCK_HZ / 1_000_000 * TICK_US);
    }
}

fn tick_off() {
    let core = cpu::id();
    if TICKING[core].swap(false, Ordering::Relaxed) {
        LocalTimer::this_cpu().stop();
        LocalTimer::this_cpu().clear_interrupt();
    }
}

/// The board's `handle_irq`: the tick of CPU1-3 (CPU0's is the sampler's). Whether it was.
pub fn on_interrupt(id: u16) -> bool {
    if id != soc::MCT_LOCAL_IRQ || cpu::id() == 0 {
        return false;
    }
    LocalTimer::this_cpu().clear_interrupt();
    true
}

// Running one.

/// Process `pid`: program `name` loaded on this core and its task spawned. Or why not.
pub fn spawn(spawner: Spawner, pid: u32, name: &str, at: usize) -> Result<(), String> {
    let t = Instant::now();
    let file = PROGRAMS
        .iter()
        .find(|(n, _)| *n == name)
        .ok_or_else(|| format!("no program {name}"))?
        .1;
    let mut space = Space::new().ok_or("no address space")?;
    let entry = space.load(file)?;
    let context = Context::new(entry, abi::STACK_TOP as u32);
    say!(
        "[{pid}] {name} loaded on CPU{} in {} us: {} pages",
        cpu::id(),
        t.elapsed().as_micros(),
        space.pages.len()
    );
    let p = Box::new(Proc { pid, name: name.into(), space, context, busy_us: 0, calls: [(0, 0); 16], vm: None });
    spawner.spawn(task(p, at).map_err(|_| String::from("too many processes"))?);
    Ok(())
}

/// Process `pid`: app `app` run by the runtime (`RUNTIME`, `user/rt`) in user mode on this
/// core, its task spawned: what it is to run ready for its `BOOT` (its modules, the framework's
/// base as an image, its window). Or why not.
pub fn spawn_vm(spawner: Spawner, pid: u32, app: &str, at: usize) -> Result<(), String> {
    let t = Instant::now();
    let mods = crate::apps::modules(app, None)?;
    let first = mods.first().ok_or("no modules")?;
    let (image, stamp) = crate::apps::base_image(first)?;
    // (the window and the permissions its manifest asks: the link in the process checks them
    // too, but it is the process's)
    let app_mod = mods.last().ok_or("no modules")?;
    let (kind, permissions) = (app_mod.window, app_mod.permissions);
    {
        use ferrite_format::{permissions as p, window};
        if permissions & !p::ALL != 0
            || window::name(kind).is_none()
            || kind != window::APP && permissions & p::WINDOWS == 0
        {
            return Err(format!("{app}: its window or permissions refused"));
        }
    }
    procs::set_permissions(pid, permissions);
    let (w, h) = crate::display::window_size(kind);
    let d = crate::display::DENSITY;
    procs::set_kind(pid, kind);
    let boot = Boot {
        pid,
        app: app.into(),
        screen: ((w / d) as u32, (h / d) as u32),
        density: d as u32,
        modules: mods.iter().map(|m| m.write()).collect(),
        image: Some((*image).clone()),
        stamp,
    };
    let mut space = Space::new().ok_or("no address space")?;
    let entry = space.load(RUNTIME)?;
    let context = Context::new(entry, abi::STACK_TOP as u32);
    say!(
        "[{pid}] {app}: the runtime loaded on CPU{} in {} us: {} pages",
        cpu::id(),
        t.elapsed().as_micros(),
        space.pages.len()
    );
    let vm = VmProc {
        boot: Some(boot.encode()),
        decoder: Default::default(),
        kept: None,
        seen: u32::MAX,
        steps: 0,
        permissions,
        ended: None,
    };
    let p = Box::new(Proc { pid, name: app.into(), space, context, busy_us: 0, calls: [(0, 0); 16], vm: Some(Box::new(vm)) });
    spawner.spawn(task(p, at).map_err(|_| String::from("too many processes"))?);
    crate::process::RUNNING.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

struct Proc {
    pid: u32,
    name: String,
    space: Space,
    context: Context,
    /// its time in user mode and in the kernel's answers to its calls
    busy_us: u64,
    /// its calls by number: how many, the MCT's counts in their answers
    calls: [(u32, u64); 16],
    /// a VM's process (the runtime): what the kernel keeps of it
    vm: Option<Box<VmProc>>,
}

/// What the kernel keeps of a VM's process ([`spawn_vm`]).
struct VmProc {
    /// what it is to run (`msg::Boot`'s bytes), until it asks
    boot: Option<Vec<u8>>,
    /// what it has of its frames' lists and images
    decoder: ferrite_gfx::wire::Decoder,
    /// an answer that didn't fit where it asked, for `TAKE`
    kept: Option<Vec<u8>>,
    /// its mail's count seen (`procs::take`)
    seen: u32,
    /// the instructions it has run, as it says (`MAIL`)
    steps: u64,
    /// its app's permissions (its manifest's): what its calls may ask
    permissions: u32,
    /// how it said it ended (`msg::Call::Ended`)
    ended: Option<(String, u64)>,
}

/// What a call leaves the task to do.
enum Then {
    Go,
    Yield,
    Sleep(u64),
    Exit(i32),
    /// the process stopped by the kernel: why
    Fail(String),
}

#[embassy_executor::task(pool_size = 8)]
async fn task(mut p: Box<Proc>, at: usize) {
    let mct = Mct::new();
    let us = |c: u64| c / (soc::MCT_CLOCK_HZ as u64 / 1_000_000);
    let mut turn = mct.count();
    let result = loop {
        if procs::frozen(p.pid) {
            tick_off();
            procs::wait(p.pid, Some(u64::MAX));
            wake(p.pid, u64::MAX).await;
            procs::wait(p.pid, None);
            turn = mct.count();
            continue;
        }
        tick_on();
        p.space.table.activate();
        let t0 = mct.count();
        let exit = user::enter(&mut p.context);
        let now = mct.count();
        p.busy_us += us(now - t0);
        let then = match exit {
            Exit::Interrupt => {
                if us(now - turn) >= SLICE_US || procs::woken(at, us(now)) {
                    Then::Yield
                } else {
                    Then::Go
                }
            }
            Exit::Call => {
                let n = (p.context.r[7] as usize).min(15);
                let then = answer(&mut p);
                let t = mct.count() - now;
                p.busy_us += us(t);
                p.calls[n].0 += 1;
                p.calls[n].1 += t;
                then
            }
            Exit::Fault(f) => {
                let kind = match f.kind {
                    FaultKind::Undefined => "undefined instruction",
                    FaultKind::Prefetch => "prefetch abort",
                    FaultKind::Data if f.write() => "data abort (write)",
                    FaultKind::Data => "data abort (read)",
                };
                break format!(
                    "{kind} at {:#010x}, address {:#010x}, status {:#x}",
                    f.pc,
                    f.address,
                    f.fault_status()
                );
            }
        };
        match then {
            Then::Go => continue,
            Then::Exit(code) => break format!("exit {code}"),
            Then::Fail(why) => break why,
            Then::Yield | Then::Sleep(_) => {}
        }
        tick_off();
        if procs::progress(p.pid, p.vm.as_ref().map_or(0, |v| v.steps), p.busy_us) {
            break String::from("killed");
        }
        match then {
            Then::Sleep(t) => {
                procs::wait(p.pid, Some(t));
                wake(p.pid, t).await;
                procs::wait(p.pid, None);
            }
            _ => yield_now().await,
        }
        turn = mct.count();
    };
    tick_off();
    let (pid, name, busy) = (p.pid, p.name.clone(), p.busy_us);
    let pages = p.space.pages.len();
    let calls: String = (p.calls.iter().enumerate())
        .filter(|(_, c)| c.0 > 0)
        .map(|(n, c)| format!(" {n}: {} in {} us", c.0, c.1 / (soc::MCT_CLOCK_HZ as u64 / 1_000_000)))
        .collect();
    say!("[{pid}] its calls (number: how many, the kernel's time):{calls}");
    // a VM's: how it said it ended (unless it was stopped); the user told of a fault (the
    // VM's, or the process's own: an abort, a panic's exit)
    let (mut steps, mut notice) = (0, None);
    let mut result = result;
    if let Some(vm) = p.vm.take() {
        if let (Some((r, s)), true) = (vm.ended, result == "exit 0") {
            (result, steps) = (r, s);
        }
        if result != "ok" && result != "killed" {
            notice = Some(procs::stopped_notice(&name, &result));
        }
        crate::process::forget_sounds(pid);
        crate::process::RUNNING.fetch_sub(1, Ordering::Relaxed);
    }
    drop(p);
    let (used, all) = pool_pages();
    say!("[{pid}] {name} ended: {result} [{busy} us in user mode, {pages} pages; pool {used} of {all} in use]");
    procs::ended(pid, steps, result);
    if let Some(n) = notice {
        procs::notice(n);
    }
}

/// An answer of bytes: copied to `at` if it fits in `cap` bytes, else kept for `TAKE`; its
/// length (or why not).
fn reply(space: &Space, vm: &mut VmProc, bytes: Vec<u8>, at: usize, cap: usize) -> u32 {
    let len = bytes.len();
    if len <= cap {
        if let Err(e) = space.copy_out(at, &bytes) {
            return e as i32 as u32;
        }
    } else {
        vm.kept = Some(bytes);
    }
    len as u32
}

/// The most bytes a `CALL` asks with (a file written whole is at most 1 MiB; a sound's frames
/// more), and a frame's words.
const CALL_MAX: usize = 32 << 20;
const SHOW_MAX: usize = 96 << 20;

/// A VM process's call (`CALL`, `TAKE`, `SHOW`, `MAIL`, `BOOT`): r0, r1, and what next; None:
/// not one of those.
fn answer_vm(p: &mut Proc, n: u32) -> Option<(u32, Then)> {
    let r = p.context.r;
    let (a0, a1, a2, a3) = (r[0] as usize, r[1] as usize, r[2] as usize, r[3] as usize);
    let pid = p.pid;
    let name = p.name.clone();
    let space = &p.space;
    let vm = p.vm.as_deref_mut()?;
    let err = |e: Error| e as i32 as u32;
    Some(match n {
        call::BOOT => {
            let boot = vm.boot.take().unwrap_or_default();
            (reply(space, vm, boot, a2, a3), Then::Go)
        }
        call::CALL => {
            if a1 > CALL_MAX {
                return Some((err(Error::Invalid), Then::Go));
            }
            let bytes = match space.copy_in(a0, a1) {
                Ok(b) => b,
                Err(e) => return Some((err(e), Then::Go)),
            };
            // (what its app's permissions allow: `permit`; its files its own app's)
            let answer = match Call::decode(&bytes) {
                Some(Call::Ended(result, steps)) => {
                    vm.ended = Some((result, steps));
                    Answer::Unit
                }
                Some(c) => match ferrite_vm::sys::permit(c, &name, vm.permissions) {
                    Ok(c) => ferrite_vm::sys::serve_call(&crate::SYSTEM, Some(&crate::process::FILES), pid, c),
                    Err(a) => a,
                },
                None => Answer::Unit,
            }
            .encode();
            (reply(space, vm, answer, a2, a3), Then::Go)
        }
        call::TAKE => match vm.kept.take() {
            Some(b) if b.len() == a1 => match space.copy_out(a0, &b) {
                Ok(()) => (0, Then::Go),
                Err(e) => (err(e), Then::Go),
            },
            _ => (err(Error::Invalid), Then::Go),
        },
        call::MAIL => {
            vm.steps = u64::from(r[0]) | u64::from(r[1]) << 32;
            let mail = procs::take(pid, &mut vm.seen);
            let events: Vec<Event> = (mail.state.map(|(shown, top)| Event::Window(shown, top)).into_iter())
                .chain(mail.msgs.into_iter().map(|m| match m.http {
                    Some((id, outcome)) => Event::Http(id, outcome),
                    None => Event::Message(m.what, m.arg, m.text, m.at),
                }))
                .collect();
            let bytes = if events.is_empty() { Vec::new() } else { Event::encode_all(&events) };
            (reply(space, vm, bytes, a2, a3), Then::Go)
        }
        call::SHOW => {
            let Some(len) = a1.checked_mul(4).filter(|&l| l <= SHOW_MAX) else {
                return Some((0, Then::Fail(String::from("its frame too large"))));
            };
            let bytes = match space.copy_in(a0, len) {
                Ok(b) => b,
                Err(e) => return Some((err(e), Then::Go)),
            };
            let words: Vec<u32> =
                bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
            drop(bytes);
            match vm.decoder.decode(&words) {
                Ok(frame) => {
                    procs::show(pid, frame);
                    (0, Then::Go)
                }
                Err(e) => (0, Then::Fail(format!("its frame refused: {e:?}"))),
            }
        }
        _ => return None,
    })
}

/// The call in `p`'s registers answered (r0, r1): what next.
fn answer(p: &mut Proc) -> Then {
    let r = p.context.r;
    let (a0, a1, a2) = (r[0] as usize, r[1] as usize, r[2]);
    let ok = |x: Result<(), Error>| match x {
        Ok(()) => 0,
        Err(e) => e as i32 as u32,
    };
    if let Some((r0, then)) = answer_vm(p, r[7]) {
        p.context.r[0] = r0;
        return then;
    }
    let (mut r0, mut r1, mut then) = (0, r[1], Then::Go);
    match r[7] {
        call::EXIT => then = Then::Exit(r[0] as i32),
        call::LOG => {
            r0 = ok((|| {
                if a1 > LOG_MAX {
                    return Err(Error::Invalid);
                }
                let bytes = p.space.copy_in(a0, a1)?;
                let text = String::from_utf8_lossy(&bytes);
                for line in text.lines() {
                    say!("[{}] {line}", p.pid);
                }
                Ok(())
            })());
        }
        call::TIME => {
            let t = Instant::now().as_micros();
            (r0, r1) = (t as u32, (t >> 32) as u32);
        }
        call::SLEEP => then = Then::Sleep(u64::from(r[0]) | u64::from(r[1]) << 32),
        call::YIELD => then = Then::Yield,
        call::MAP => {
            r0 = ok((|| {
                let range = pages(a0, a1)?;
                let access = access(a2).ok_or(Error::Invalid)?;
                if p.space.mapped + a1 > abi::MAP_LIMIT {
                    return Err(Error::NoMemory);
                }
                p.space.map_new(range, access)?;
                p.space.mapped += a1;
                Ok(())
            })());
        }
        call::UNMAP => {
            r0 = ok((|| {
                let range = pages(a0, a1)?;
                if !range.clone().step_by(PAGE).all(|va| p.space.pages.contains_key(&va)) {
                    return Err(Error::Invalid);
                }
                p.space.unmap(range);
                p.space.mapped = p.space.mapped.saturating_sub(a1);
                Ok(())
            })());
        }
        call::PROTECT => {
            r0 = ok((|| {
                let range = pages(a0, a1)?;
                let access = access(a2).ok_or(Error::Invalid)?;
                if !range.clone().step_by(PAGE).all(|va| p.space.pages.contains_key(&va)) {
                    return Err(Error::Invalid);
                }
                for va in range.step_by(PAGE) {
                    if access.exec {
                        // what was written is what runs, on every core
                        user::sync_code(p.space.pages[&va].0, PAGE);
                    }
                    p.space.table.protect(va, access).map_err(|_| Error::Invalid)?;
                }
                Ok(())
            })());
        }
        _ => r0 = Error::NoCall as i32 as u32,
    }
    p.context.r[0] = r0;
    p.context.r[1] = r1;
    then
}

/// The programs `POST /api/exec` can run.
pub fn names() -> impl Iterator<Item = &'static str> {
    PROGRAMS.iter().map(|(n, _)| *n)
}

/// Whether `name` is one.
pub fn exists(name: &str) -> bool {
    names().any(|n| n == name)
}
