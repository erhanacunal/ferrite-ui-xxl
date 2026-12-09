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
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::num::NonZeroU8;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use embassy_executor::{SendSpawner, Spawner};
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use ferrite_abi::msg::{Answer, Boot, Call, Event};
use ferrite_abi::{self as abi, Clocks, Error, Shared, call, elf, prot};

use crate::hal::user::{self, Access, AddressSpace, Context, Exit, FaultKind};
use crate::hal::{LocalTimer, Mct, SpinLock, cpu, mmu, soc};
use crate::out::say;
use crate::process::{wake, yield_now};
use crate::{clock, procs};

include!(concat!(env!("OUT_DIR"), "/programs.rs"));

const PAGE: usize = abi::PAGE_SIZE;
const _: () = assert!(PAGE == user::PAGE_SIZE);
const _: () = assert!(abi::USER_START == mmu::USER_START && abi::USER_END == mmu::USER_END);

/// A VM's process that runs this long (its own time in user mode) with mail waiting for it,
/// without asking for its mail or waiting, isn't responding (Android's ANR, its input's 5 s):
/// its looper is stuck (a native that never returns, a handler that never ends), and the
/// kernel ends it. With no mail waiting a long computation is left alone (its VM looks at its
/// mail only when it would wait: no instruction budget, it is preempted by the tick).
const ANR_US: u64 = 5_000_000;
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

/// A shared region (`SHARE_NEW`): its pages, kept while a process has a handle to it or maps
/// one of them.
pub struct Region {
    pages: Vec<Arc<Page>>,
}

impl Region {
    fn new(len: usize) -> Option<Region> {
        let mut pages = Vec::with_capacity(len / PAGE);
        for _ in 0..len / PAGE {
            pages.push(Arc::new(Page::new()?));
        }
        Some(Region { pages })
    }

    fn len(&self) -> usize {
        self.pages.len() * PAGE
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
    pages: BTreeMap<usize, Held>,
    _asid: Asid,
    /// Bytes mapped by `MAP`.
    mapped: usize,
}

/// A page of a process: its own, or shared with the zygote and the zygote's other copies
/// (step 7): mapped read-only while shared even if the process may write it, copied at its
/// first write ([`Space::write_fault`]); or a shared region's ([`Region`]), the same page
/// in every process that maps it, never copied.
struct Held {
    page: Arc<Page>,
    /// what the process may do with it
    access: Access,
    /// a region's page: whether the process may write it (`PROTECT` can't make it more)
    region: Option<bool>,
}

impl Held {
    fn new(page: Page, access: Access) -> Held {
        Held { page: Arc::new(page), access, region: None }
    }

    /// Copied at its first write: another process has it, not as a region.
    fn shared(&self) -> bool {
        self.region.is_none() && Arc::strong_count(&self.page) > 1
    }

    /// What its table entry allows: no writing while it is shared.
    fn mapped(&self) -> Access {
        match self.access.write && self.shared() {
            true => Access::READ,
            false => self.access,
        }
    }

    fn pa(&self) -> usize {
        self.page.0
    }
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
            self.pages.insert(va, Held::new(page, access));
        }
        Ok(())
    }

    fn unmap(&mut self, range: core::ops::Range<usize>) {
        for va in range.step_by(PAGE) {
            // (out of the table, and so of every core's TLB, before the page goes back to the
            // pool: another of its threads may run on another core)
            if self.pages.contains_key(&va) {
                self.table.unmap(va);
                self.pages.remove(&va);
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

    /// `data` written at `va`, if the process could write all of it itself (a shared page
    /// copied first, as its own write would).
    fn copy_out(&mut self, va: usize, data: &[u8]) -> Result<(), Error> {
        let mut spans = Vec::new();
        let (mut at, mut done) = (va, 0);
        while done < data.len() {
            if self.table.translate(at).is_some_and(|(_, a)| !a.write) {
                self.write_fault(at);
            }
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

    /// A write to `va` the table refused: if the process may write the page, it is made its
    /// own (copied if another still has it) and writable; whether it was so.
    fn write_fault(&mut self, va: usize) -> bool {
        let va = va & !(PAGE - 1);
        let Some(held) = self.pages.get_mut(&va) else {
            return false;
        };
        if !held.access.write {
            return false;
        }
        if held.shared() {
            let Some(copy) = Page::new() else {
                return false;
            };
            // SAFETY: two pages of the pool, the new one no one's yet.
            unsafe { core::ptr::copy_nonoverlapping(held.pa() as *const u8, copy.0 as *mut u8, PAGE) };
            self.table.unmap(va);
            // SAFETY: the copy is this process's alone from now (`pages` owns it).
            if unsafe { self.table.map(va, copy.0, held.access) }.is_err() {
                return false;
            }
            held.page = Arc::new(copy);
        } else if self.table.protect(va, held.access).is_err() {
            return false;
        }
        true
    }

    /// A copy of the zygote's: its pages shared (read-only until written), in an address
    /// space of its own.
    fn fork(z: &Zygote) -> Option<Space> {
        let mut s = Space::new()?;
        for (&va, h) in &z.pages {
            let held = Held { page: h.page.clone(), access: h.access, region: h.region };
            // SAFETY: the zygote's page, never written again but by a copy of it.
            unsafe { s.table.map(va, held.pa(), held.mapped()) }.ok()?;
            s.pages.insert(va, held);
        }
        s.mapped = z.mapped;
        Some(s)
    }

    /// Pages that are its alone.
    fn own(&self) -> usize {
        self.pages.values().filter(|h| !h.shared()).count()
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
                let pa = self.pages[&(at & !(PAGE - 1))].pa() + at % PAGE;
                let n = (PAGE - at % PAGE).min(bytes.len() - done);
                // SAFETY: a page just mapped for this segment, `n` bytes within it.
                unsafe { core::ptr::copy_nonoverlapping(bytes[done..].as_ptr(), pa as *mut u8, n) };
                done += n;
            }
            if s.exec {
                for va in range.step_by(PAGE) {
                    user::sync_code(self.pages[&va].pa(), PAGE);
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

/// User code may read and program its core's performance counters (`PMUSERENR.EN`, set as
/// it is entered): `POST /api/counters?on=1`; off at boot. A process sees the counts of
/// whatever ran on its core meanwhile too (`examples/counters`).
pub static COUNTERS: AtomicBool = AtomicBool::new(false);

fn tick_on() {
    let on = COUNTERS.load(Ordering::Relaxed) as u32;
    // SAFETY: PMUSERENR (PL1 only): whether PL0 may reach the performance monitors
    unsafe { core::arch::asm!("mcr p15, 0, {}, c9, c14, 0", in(reg) on) };
    let core = cpu::id();
    if !TICK_READY[core].swap(true, Ordering::Relaxed) {
        // (by the core it is for: the tablet's a PPI, the phone's an SPI routed here)
        crate::hal::tick_enable();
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

/// The board's `handle_irq`: the tick of CPU1-3 (CPU0's is the sampler's, or the audio's).
/// Whether it was.
pub fn on_interrupt(id: u16) -> bool {
    if cpu::id() == 0 || id != crate::hal::tick_irq() {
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
    let p = Box::new(Proc::new(pid, name.into(), space, context, None));
    spawner.spawn(task(Start::Run(p), at).map_err(|_| String::from("too many processes"))?);
    Ok(())
}

/// The zygote (docs/plan.md, step 7; Android's): the runtime with the framework linked and
/// nothing of an app's, frozen at its `ZYGOTE` call; an app's process is a copy of it
/// ([`Space::fork`]): its pages shared until written, its start without loading the runtime
/// or linking the framework. Kept while the framework is the one of its module's key.
struct Zygote {
    key: u64,
    pages: BTreeMap<usize, Held>,
    /// at its `ZYGOTE` call, r0 its answer to a copy (0)
    context: Context,
    mapped: usize,
}

enum ZygoteState {
    None,
    /// being made, for the framework of this key
    Starting(u64),
    Ready(Arc<Zygote>),
    /// it didn't come up for this key: apps start without it
    Failed(u64),
}

static ZYGOTE: SpinLock<ZygoteState> = SpinLock::new(ZygoteState::None);

/// An app's process to start: who, its app, its window, its modules (the framework's first).
struct Launch {
    pid: u32,
    app: String,
    permissions: u32,
    screen: (u32, u32),
    density: u32,
    mods: Vec<ferrite_format::Module>,
}

/// How a task's process comes to be.
enum Start {
    /// loaded
    Run(Box<Proc>),
    /// a copy of the zygote of the framework of this key, once it is ready (else loaded)
    Launch(Launch, u64),
}

/// Process `pid`: app `app` run by the runtime (`RUNTIME`, `user/rt`) in user mode on this
/// core, its task spawned: a copy of the zygote (made first if this framework has none),
/// else the runtime loaded and the framework linked in it (step 5's way). Or why not.
pub fn spawn_vm(spawner: Spawner, pid: u32, app: &str, at: usize) -> Result<(), String> {
    let mods = crate::apps::modules_to_run(app)?;
    // (the window and the permissions its manifest asks: the link in the process checks them
    // too, but it is the process's)
    let app_mod = mods.last().ok_or("no modules")?;
    // (only as far as the user allowed them: `apps::granted`)
    let (kind, asked) = (app_mod.window, app_mod.permissions);
    let permissions = asked & crate::apps::granted(app);
    {
        use ferrite_format::{permissions as p, window};
        if asked & !p::ALL != 0
            || window::name(kind).is_none()
            || kind != window::APP && asked & p::WINDOWS == 0
        {
            return Err(format!("{app}: its window or permissions refused"));
        }
    }
    procs::set_permissions(pid, permissions);
    let (w, h) = crate::display::window_size(kind);
    let d = crate::display::DENSITY;
    procs::set_kind(pid, kind);
    let key = ferrite_vm::Bases::key(&mods[0]);
    let launch = Launch {
        pid,
        app: app.into(),
        permissions,
        screen: ((w / d) as u32, (h / d) as u32),
        density: d as u32,
        mods,
    };
    let start_zygote = {
        let mut z = ZYGOTE.lock();
        match &*z {
            ZygoteState::Ready(zy) if zy.key == key => false,
            ZygoteState::Starting(k) | ZygoteState::Failed(k) if *k == key => false,
            _ => {
                *z = ZygoteState::Starting(key);
                true
            }
        }
    };
    if start_zygote && let Err(e) = spawn_zygote(spawner, key, &launch.mods[0], at) {
        say!("zygote: {e}; the apps start without it");
        *ZYGOTE.lock() = ZygoteState::Failed(key);
    }
    spawner.spawn(task(Start::Launch(launch, key), at).map_err(|_| String::from("too many processes"))?);
    Ok(())
}

/// The zygote of framework module `first` (its key `key`) loaded, its task spawned on this
/// core: pid 0, never a window; its `BOOT` names only the framework (and its base's image).
fn spawn_zygote(spawner: Spawner, key: u64, first: &ferrite_format::Module, at: usize) -> Result<(), String> {
    let (image, stamp) = crate::apps::base_image(first)?;
    let boot = Boot {
        pid: 0,
        app: String::new(),
        screen: (0, 0),
        density: crate::display::DENSITY as u32,
        modules: alloc::vec![first.write()],
        image: Some((*image).clone()),
        stamp,
        granted: 0,
    };
    let mut space = Space::new().ok_or("no address space")?;
    let entry = space.load(RUNTIME)?;
    let context = Context::new(entry, abi::STACK_TOP as u32);
    let vm = VmProc::new(boot, 0, Some(key));
    let p = Box::new(Proc::new(0, "zygote".into(), space, context, Some(vm)));
    spawner.spawn(task(Start::Run(p), at).map_err(|_| String::from("too many processes"))?);
    Ok(())
}

/// App `l`'s process as a copy of zygote `z` (None: no memory).
fn fork(l: &Launch, z: &Zygote) -> Option<Box<Proc>> {
    let t = Instant::now();
    let space = Space::fork(z)?;
    let boot = Boot {
        pid: l.pid,
        app: l.app.clone(),
        screen: l.screen,
        density: l.density,
        modules: l.mods[1..].iter().map(|m| m.write()).collect(),
        image: None,
        stamp: String::from(crate::version::get()),
        granted: l.permissions,
    };
    say!(
        "[{}] {}: a copy of the zygote on CPU{} in {} us: {} pages shared",
        l.pid,
        l.app,
        cpu::id(),
        t.elapsed().as_micros(),
        space.pages.len()
    );
    let vm = VmProc::new(boot, l.permissions, None);
    Some(Box::new(Proc::new(l.pid, l.app.clone(), space, z.context.clone(), Some(vm))))
}

/// App `l`'s process with the runtime loaded and the framework linked in it (step 5's way).
fn load_vm(l: &Launch) -> Result<Box<Proc>, String> {
    let t = Instant::now();
    let (image, stamp) = crate::apps::base_image(&l.mods[0])?;
    let boot = Boot {
        pid: l.pid,
        app: l.app.clone(),
        screen: l.screen,
        density: l.density,
        modules: l.mods.iter().map(|m| m.write()).collect(),
        image: Some((*image).clone()),
        stamp,
        granted: l.permissions,
    };
    let mut space = Space::new().ok_or("no address space")?;
    let entry = space.load(RUNTIME)?;
    let context = Context::new(entry, abi::STACK_TOP as u32);
    say!(
        "[{}] {}: the runtime loaded on CPU{} in {} us: {} pages",
        l.pid,
        l.app,
        cpu::id(),
        t.elapsed().as_micros(),
        space.pages.len()
    );
    let vm = VmProc::new(boot, l.permissions, None);
    Ok(Box::new(Proc::new(l.pid, l.app.clone(), space, context, Some(vm))))
}

/// App `l`'s process: a copy of the zygote of framework `key` once it is up (waiting for it
/// meanwhile), else loaded.
async fn launch(l: Launch, key: u64) -> Result<Box<Proc>, String> {
    loop {
        let z = match &*ZYGOTE.lock() {
            ZygoteState::Ready(z) if z.key == key => Some(z.clone()),
            ZygoteState::Starting(k) if *k == key => None,
            _ => return load_vm(&l),
        };
        match z {
            Some(z) => return fork(&l, &z).ok_or(()).or_else(|()| load_vm(&l)),
            None => Timer::after(Duration::from_millis(1)).await,
        }
    }
}

/// A process: what its runners share (docs/threads.md, step 11). Its home runner, [`task`],
/// on its core; once it has a second thread a [`helper`] on the other process core, so two
/// of its threads run at once. The lock is held while a thread's exit is answered, never while
/// user code runs; a runner waits for it without spinning (an answer may take milliseconds: a
/// frame decoded).
struct Process {
    p: Mutex<CriticalSectionRawMutex, Proc>,
    /// the home runner, idle, to look again ([`Proc::kick`])
    wake_home: Signal<CriticalSectionRawMutex, ()>,
    /// the helper, idle, to look again
    wake_helper: Signal<CriticalSectionRawMutex, ()>,
}

/// A process's helper: a runner on the other process core.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Helper {
    /// none yet: one thread so far
    None,
    /// a second thread came: to be spawned
    Wanted,
    On,
    /// none could be (its tasks all in use): its threads take turns on its core
    Off,
}

struct Proc {
    pid: u32,
    name: String,
    space: Space,
    /// the current thread (`tid`)'s registers while a runner answers its exit (under the
    /// lock); none while `running` is false. A thread in user mode has its registers in its
    /// runner, its place in `others` (`State::Running`).
    context: Context,
    tid: u32,
    /// the current thread is detached
    detached: bool,
    /// `POKE`d while its first thread wasn't asleep: its next `SLEEP` returns at once
    poked: bool,
    /// whether there is a current thread (`context`, `tid`)
    running: bool,
    /// its other threads, in the order they take turns
    others: VecDeque<Thread>,
    helper: Helper,
    /// the home runner waits (none of its threads it may run): until then (MAX: no time)
    home_idle: Option<u64>,
    /// the helper waits: until then
    helper_idle: Option<u64>,
    /// the helper's end of the process (a fault, an `EXIT`): why; the home runner ends it
    end: Option<String>,
    /// the process ends: the helper leaves
    ending: bool,
    /// lines its `LOG` calls asked for, printed once the lock is let go (the console may
    /// take milliseconds)
    log: Vec<String>,
    /// its handles to shared regions (`SHARE_NEW`, received): each with whether it may write
    regions: Vec<Option<(Arc<Region>, bool)>>,
    /// its time in user mode and in the kernel's answers to its calls
    busy_us: u64,
    /// its calls by number: how many, the MCT's counts in their answers
    calls: [(u32, u64); CALLS],
    /// a VM's process (the runtime): what the kernel keeps of it
    vm: Option<Box<VmProc>>,
    /// its threads' file calls in flight (`State::File`): by thread, the storage's job
    files: Vec<(u32, crate::storage::Op<Vec<u8>>)>,
}

/// Calls counted by number.
const CALLS: usize = 32;

/// A thread of a process that isn't running (docs/plan.md, step 11).
struct Thread {
    tid: u32,
    context: Context,
    state: State,
    /// nobody joins it: forgotten when it ends
    detached: bool,
}

/// What a thread that doesn't run waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// its turn
    Run,
    /// in user mode on a core: its registers with its runner
    Running,
    /// `SLEEP` until then (the first thread: or its mail)
    Sleep(u64),
    /// `WAIT` at a word until woken or then; since when (the first thread's: not responding)
    Wait { addr: usize, until: u64, since: u64 },
    /// `JOIN`: that thread's end; since when
    Join { tid: u32, since: u64 },
    /// ended with this code, until joined
    Ended(i32),
    /// an op on connection `conn` (`net`): its result's; a `RECV`'s bytes to `buf`; a
    /// `CONNECT`'s (a failed one lets the connection go); since when
    Net { conn: usize, buf: usize, connect: bool, since: u64 },
    /// a VM's file call (its job in `Proc::files`): the answer to `at` (`cap` bytes, else
    /// kept for `TAKE`); since when
    File { at: usize, cap: usize, since: u64 },
}

impl Proc {
    fn new(pid: u32, name: String, space: Space, context: Context, vm: Option<VmProc>) -> Proc {
        Proc {
            pid,
            name,
            space,
            context,
            tid: 0,
            detached: false,
            poked: false,
            running: true,
            others: VecDeque::new(),
            helper: Helper::None,
            home_idle: None,
            helper_idle: None,
            end: None,
            ending: false,
            log: Vec::new(),
            regions: Vec::new(),
            busy_us: 0,
            calls: [(0, 0); CALLS],
            vm: vm.map(Box::new),
            files: Vec::new(),
        }
    }

    /// The running thread stops running (to wait for `state`, or its turn over): to the
    /// back of the line.
    fn park(&mut self, state: State) {
        debug_assert!(self.running);
        let context = core::mem::replace(&mut self.context, Context::new(0, 0));
        self.others.push_back(Thread { tid: self.tid, context, state, detached: self.detached });
        self.running = false;
    }

    /// What waited until `now` runs again (r0: a `WAIT`'s timeout, a `SLEEP`'s 0).
    fn ripen(&mut self, now: u64) {
        for t in &mut self.others {
            match t.state {
                State::Sleep(at) if at <= now => {
                    (t.state, t.context.r[0]) = (State::Run, 0);
                }
                State::Wait { until, .. } if until <= now => {
                    (t.state, t.context.r[0]) = (State::Run, Error::TimedOut as i32 as u32);
                }
                State::Net { conn, buf, connect, .. } => {
                    if let Some(done) = crate::net::conn_take(conn, self.pid) {
                        if connect && matches!(done, crate::net::Done::Failed(_)) {
                            crate::net::conn_close(conn, self.pid);
                        }
                        t.state = State::Run;
                        t.context.r[0] = match done {
                            crate::net::Done::Connected => conn as u32,
                            crate::net::Done::Sent(n) => n as u32,
                            crate::net::Done::Got(bytes) => match self.space.copy_out(buf, &bytes) {
                                Ok(()) => bytes.len() as u32,
                                Err(e) => e as i32 as u32,
                            },
                            crate::net::Done::Failed(e) => e as i32 as u32,
                        };
                    }
                }
                State::File { at, cap, .. } => {
                    let Some(i) = self.files.iter().position(|f| f.0 == t.tid) else { continue };
                    let Some(bytes) = self.files[i].1.take() else { continue };
                    self.files.swap_remove(i);
                    t.state = State::Run;
                    t.context.r[0] = match self.vm.as_deref_mut() {
                        Some(vm) => reply(&mut self.space, vm, t.tid, bytes, at, cap),
                        None => Error::Invalid as i32 as u32,
                    };
                }
                _ => {}
            }
        }
    }

    /// The first thread that may run (`first`: its first thread too, the home runner's),
    /// current; whether there was one.
    fn pick(&mut self, first: bool) -> bool {
        debug_assert!(!self.running);
        let Some(i) = self.others.iter().position(|t| t.state == State::Run && (first || t.tid != 0)) else {
            return false;
        };
        let t = self.others.remove(i).expect("found");
        (self.context, self.tid, self.detached, self.running) = (t.context, t.tid, t.detached, true);
        true
    }

    /// The current thread to user mode: its registers to its runner, its place `Running`.
    fn take_out(&mut self) -> (Context, u32) {
        debug_assert!(self.running);
        let context = core::mem::replace(&mut self.context, Context::new(0, 0));
        let t = Thread { tid: self.tid, context: Context::new(0, 0), state: State::Running, detached: self.detached };
        self.others.push_back(t);
        self.running = false;
        (context, self.tid)
    }

    /// Thread `tid` back from user mode with `context`: current (detached meanwhile, maybe).
    fn put_back(&mut self, context: Context, tid: u32) {
        debug_assert!(!self.running);
        let i = (self.others.iter())
            .position(|t| t.tid == tid && t.state == State::Running)
            .expect("a running thread has its place");
        let t = self.others.remove(i).expect("found");
        (self.context, self.tid, self.detached, self.running) = (context, tid, t.detached, true);
    }

    /// Its threads for the list of processes (`fr ps`): the kernel's (not ended), its VM's
    /// and its isolates (as the runtime says).
    fn threads(&self) -> [u32; 3] {
        let kernel = self.others.iter().filter(|t| !matches!(t.state, State::Ended(_))).count() + self.running as usize;
        let (vm, isolates) = self.vm.as_ref().map_or((0, 0), |v| v.threads);
        [kernel as u32, vm, isolates]
    }

    /// Until when the helper waits: its threads' sleeps and waits (the first thread's, and
    /// what its mail ends, are the home runner's).
    fn helper_until(&self) -> u64 {
        let ends = self.others.iter().filter(|t| t.tid != 0).filter_map(|t| match t.state {
            State::Sleep(at) => Some(at),
            State::Wait { until, .. } => Some(until),
            _ => None,
        });
        ends.min().unwrap_or(u64::MAX)
    }

    /// After its threads changed: which idle runner is to look again (the home's, the
    /// helper's): one with a thread it may run now, or one waiting longer than a wait that
    /// is its to end.
    fn kick(&self) -> (bool, bool) {
        if self.home_idle.is_none() && self.helper_idle.is_none() {
            return (false, false);
        }
        let ready = |first: bool| self.others.iter().any(|t| t.state == State::Run && (first || t.tid != 0));
        let home = self.home_idle.is_some_and(|u| ready(true) || self.wait_until().0 < u);
        let helper = self.helper_idle.is_some_and(|u| ready(false) || self.helper_until() < u);
        (home, helper)
    }

    /// While none runs: until when it waits (MAX: no time), and whether its mail wakes it (its
    /// first thread sleeps); the first thread waiting for another past [`ANR_US`] counts.
    fn wait_until(&self) -> (u64, bool) {
        let (mut until, mut mail) = (u64::MAX, false);
        for t in &self.others {
            match t.state {
                State::Sleep(at) => {
                    until = until.min(at);
                    mail |= t.tid == 0;
                }
                State::Wait { until: u, since, .. } => {
                    until = until.min(u);
                    if t.tid == 0 {
                        until = until.min(since.saturating_add(ANR_US));
                    }
                }
                State::Join { since, .. } if t.tid == 0 => until = until.min(since.saturating_add(ANR_US)),
                // (woken by `procs::poke` when it is done)
                State::Net { since, .. } | State::File { since, .. } => {
                    mail = true;
                    if t.tid == 0 {
                        until = until.min(since.saturating_add(ANR_US));
                    }
                }
                _ => {}
            }
        }
        (until, mail)
    }

    /// Its first thread waiting for another (a word, a join) past [`ANR_US`] at `now`: why
    /// it isn't responding.
    fn stuck(&self, now: u64) -> Option<String> {
        let t = self.others.iter().find(|t| t.tid == 0 && self.vm.as_ref().is_some_and(|v| v.zygote.is_none()))?;
        let since = match t.state {
            State::Wait { since, .. }
            | State::Join { since, .. }
            | State::Net { since, .. }
            | State::File { since, .. } => since,
            _ => return None,
        };
        (now.saturating_sub(since) >= ANR_US).then(|| {
            format!(
                "not responding: {} s waiting for another thread (at {:#010x}{})",
                ANR_US / 1_000_000,
                t.context.pc,
                in_library(self, t.context.pc)
            )
        })
    }

    /// Woken by its mail: its first thread, if it sleeps, runs.
    fn mail_came(&mut self) {
        for t in &mut self.others {
            if t.tid == 0 && matches!(t.state, State::Sleep(_)) {
                (t.state, t.context.r[0]) = (State::Run, 0);
            }
        }
    }
}

/// What the kernel keeps of a VM's process ([`spawn_vm`]).
struct VmProc {
    /// what it is to run (`msg::Boot`'s bytes), until it asks
    boot: Option<Vec<u8>>,
    /// what it has of its frames' lists and images
    decoder: ferrite_gfx::wire::Decoder,
    /// answers that didn't fit where they were asked, for `TAKE`: by thread (its threads
    /// ask at once: the VM's, its work's off it)
    kept: Vec<(u32, Vec<u8>)>,
    /// its mail's count seen (`procs::take`)
    seen: u32,
    /// the instructions it has run, as it says (`MAIL`)
    steps: u64,
    /// its app's permissions (its manifest's): what its calls may ask
    permissions: u32,
    /// how it said it ended (`msg::Call::Ended`)
    ended: Option<(String, u64)>,
    /// the zygote of the framework of this key
    zygote: Option<u64>,
    /// its time in user mode with mail waiting since it last asked for its mail or waited: past
    /// [`ANR_US`], it isn't responding
    quiet_us: u64,
    /// where its native libraries are, as it says (`msg::Call::Libraries`): a fault's place
    /// named by them
    libraries: Vec<(String, u32, u32)>,
    /// its VM's threads and isolates, as it says (`msg::Call::Threads`)
    threads: (u32, u32),
}

impl VmProc {
    fn new(boot: Boot, permissions: u32, zygote: Option<u64>) -> VmProc {
        VmProc {
            boot: Some(boot.encode()),
            decoder: Default::default(),
            kept: Vec::new(),
            seen: u32::MAX,
            steps: 0,
            permissions,
            ended: None,
            zygote,
            quiet_us: 0,
            libraries: Vec::new(),
            threads: (1, 0),
        }
    }
}

/// Where `pc` is, if in one of the process's native libraries: " (libx.so + 0x...)".
fn in_library(p: &Proc, pc: u32) -> String {
    let libs = p.vm.as_ref().map_or(&[][..], |v| &v.libraries[..]);
    match libs.iter().find(|(_, start, end)| (*start..*end).contains(&pc)) {
        Some((name, start, _)) => format!(" ({name} + {:#x})", pc - start),
        None => String::new(),
    }
}

/// What a call leaves the runner to do.
enum Then {
    Go,
    Yield,
    Sleep(u64),
    Exit(i32),
    /// the process stopped by the kernel: why
    Fail(String),
    /// the zygote ready to be copied
    Zygote,
    /// the thread that called waits (parked): another runs, or the process waits
    Block,
}

/// What a runner does after its thread's exit is answered.
enum Step {
    /// the thread runs on
    Go,
    /// its turn over (its slice, another process woken here): the core to the others first
    Yield,
    /// it waits (parked) or ended: another thread, if one may run
    Next,
    /// the process ends: why
    End(String),
}

/// The current thread of `p` came back from user mode (`exit`), entered at MCT count `t0`,
/// back at `now`, the lock taken at `got` (a call's time counted from there), its turn
/// begun at `turn`; its runner on core `at` (of `procs::CORES`).
fn handle(p: &mut Proc, exit: Exit, mct: &Mct, (t0, now, got, turn): (u64, u64, u64, u64), at: usize) -> Step {
    let us = |c: u64| c / (soc::MCT_CLOCK_HZ as u64 / 1_000_000);
    let zygote = p.vm.as_ref().is_some_and(|v| v.zygote.is_some());
    p.busy_us += us(now - t0);
    // (the first thread's: the one that looks at the mail)
    if let Some(vm) = p.vm.as_deref_mut().filter(|_| p.tid == 0) {
        match procs::pending(p.pid) {
            true => vm.quiet_us += us(now - t0),
            false => vm.quiet_us = 0,
        }
    }
    let then = match exit {
        Exit::Interrupt if p.tid == 0 && p.vm.as_ref().is_some_and(|v| v.zygote.is_none() && v.quiet_us > ANR_US) => {
            return Step::End(format!(
                "not responding: {} s with mail it doesn't look at (at {:#010x}{})",
                ANR_US / 1_000_000,
                p.context.pc,
                in_library(p, p.context.pc)
            ));
        }
        Exit::Interrupt => {
            let over = us(now - turn) >= SLICE_US || procs::woken(at, us(now));
            return if over || !zygote && procs::frozen(p.pid) { Step::Yield } else { Step::Go };
        }
        Exit::Call => {
            let n = (p.context.r[7] as usize).min(CALLS - 1);
            let then = answer(p);
            let t = mct.count() - got;
            p.busy_us += us(t);
            p.calls[n].0 += 1;
            p.calls[n].1 += t;
            then
        }
        Exit::Fault(f) if retry(p, &f) => return Step::Go,
        Exit::Fault(f) => {
            let kind = match f.kind {
                FaultKind::Undefined => "undefined instruction",
                FaultKind::Prefetch => "prefetch abort",
                FaultKind::Data if f.write() => "data abort (write)",
                FaultKind::Data => "data abort (read)",
            };
            let thread = if p.tid == 0 { String::new() } else { format!(" in thread {}", p.tid) };
            return Step::End(format!(
                "{kind}{thread} at {:#010x}{}, address {:#010x}, status {:#x}",
                f.pc,
                in_library(p, f.pc),
                f.address,
                f.fault_status()
            ));
        }
    };
    match then {
        Then::Go => Step::Go,
        Then::Exit(code) => Step::End(format!("exit {code}")),
        Then::Fail(why) => Step::End(why),
        Then::Zygote => Step::End(String::from("zygote")),
        Then::Block => Step::Next,
        Then::Sleep(_) if p.tid == 0 && p.poked => {
            p.poked = false;
            Step::Go
        }
        Then::Sleep(t) => {
            p.park(State::Sleep(t));
            Step::Next
        }
        Then::Yield => Step::Yield,
    }
}

/// A fault the process's map as it is now doesn't explain (another of its threads, on the
/// other core, changed it meanwhile: a page being copied at its first write, mapped), or a
/// write to a page it shares (made its own: [`Space::write_fault`]): the instruction is to
/// run again. Only a translation or permission fault (not an alignment's, a domain's).
fn retry(p: &mut Proc, f: &user::Fault) -> bool {
    let status = f.fault_status();
    if !matches!(status, 0x05 | 0x07 | 0x0D | 0x0F) {
        return false;
    }
    let va = f.address as usize;
    let now = p.space.table.translate(va).map(|(_, a)| a);
    match f.kind {
        FaultKind::Data if f.write() => now.is_some_and(|a| a.write) || p.space.write_fault(va),
        FaultKind::Data => now.is_some(),
        FaultKind::Prefetch => now.is_some_and(|a| a.exec),
        FaultKind::Undefined => false,
    }
}

/// Per core of `procs::CORES`: its executor, where a process's helper is spawned.
static SPAWNERS: SpinLock<[Option<SendSpawner>; 2]> = SpinLock::new([None; 2]);
const _: () = assert!(procs::CORES.len() == 2);

/// Core `at`'s (of `procs::CORES`) executor: its control task's, at its start.
pub fn set_spawner(at: usize, spawner: SendSpawner) {
    SPAWNERS.lock()[at] = Some(spawner);
}

/// The helper of the process, wanted ([`Helper::Wanted`]), spawned on the core other than
/// `at`, else none.
fn start_helper(p: &mut Proc, process: &Arc<Process>, at: usize) {
    let other = 1 - at;
    let spawner = SPAWNERS.lock()[other];
    let spawned = spawner.is_some_and(|s| match helper(process.clone(), other) {
        Ok(token) => {
            s.spawn(token);
            true
        }
        Err(_) => false,
    });
    p.helper = if spawned { Helper::On } else { Helper::Off };
    if !spawned {
        say!("[{}] no helper on CPU{}: its threads take turns on its core", p.pid, procs::CORES[other]);
    }
}

/// The idle runners [`Proc::kick`] names, woken.
fn kick(p: &Proc, process: &Process) {
    let (home, helper) = p.kick();
    if home {
        process.wake_home.signal(());
    }
    if helper {
        process.wake_helper.signal(());
    }
}

/// A process's home runner, on its core `at` (of `procs::CORES`): its threads in turn (the
/// first only here), what waits ripened, its mail, its end.
#[embassy_executor::task(pool_size = 17)]
async fn task(start: Start, at: usize) {
    let p = match start {
        Start::Run(p) => p,
        Start::Launch(l, key) => {
            let pid = l.pid;
            match launch(l, key).await {
                Ok(p) => p,
                Err(e) => {
                    say!("[{pid}] {e}");
                    procs::ended(pid, 0, e);
                    return;
                }
            }
        }
    };
    let zygote = p.vm.as_ref().and_then(|v| v.zygote);
    if zygote.is_none() && p.vm.is_some() {
        crate::process::RUNNING.fetch_add(1, Ordering::Relaxed);
    }
    let pid = p.pid;
    let process = Arc::new(Process { p: Mutex::new(*p), wake_home: Signal::new(), wake_helper: Signal::new() });
    let born = Instant::now();
    let mct = Mct::new();
    let mut turn = mct.count();
    let result = 'run: loop {
        if zygote.is_none() && procs::frozen(pid) {
            tick_off();
            procs::wait(pid, Some(u64::MAX));
            wake(pid, u64::MAX).await;
            procs::wait(pid, None);
            turn = mct.count();
            continue;
        }
        let mut p = process.p.lock().await;
        p.home_idle = None;
        if let Some(why) = p.end.take() {
            break why;
        }
        // (no thread is current while the lock is free, but the first at the start)
        let now = Instant::now().as_micros();
        p.ripen(now);
        if procs::pending(pid) {
            p.mail_came();
        }
        if !p.running && !p.pick(true) {
            // its threads all wait, or run on the helper: until one may run here (its time,
            // its mail, the helper's kick)
            if let Some(why) = p.stuck(now) {
                break why;
            }
            if p.others.iter().all(|t| matches!(t.state, State::Ended(_))) {
                break String::from("its threads all ended");
            }
            tick_off();
            if zygote.is_none() && procs::progress(pid, p.vm.as_ref().map_or(0, |v| v.steps), p.busy_us) {
                break String::from("killed");
            }
            procs::set_threads(pid, p.threads());
            let (until, mail) = p.wait_until();
            p.home_idle = Some(until);
            kick(&p, &process);
            drop(p);
            if mail {
                // (its mail, the first thread woken above, or a connection's op done:
                // `ripen`)
                procs::wait(pid, Some(until));
                select(wake(pid, until), process.wake_home.wait()).await;
                procs::wait(pid, None);
            } else {
                // (a kill seen within 100 ms: `progress` above)
                let t = until.min(now + 100_000);
                let _ = with_deadline(Instant::from_micros(t), process.wake_home.wait()).await;
            }
            turn = mct.count();
            continue;
        }
        // the current thread runs until it waits, its turn is over or the process ends
        loop {
            tick_on();
            p.space.table.activate();
            let (mut context, tid) = p.take_out();
            let log = core::mem::take(&mut p.log);
            drop(p);
            log.iter().for_each(|l| say!("{l}"));
            let t0 = mct.count();
            let exit = user::enter(&mut context);
            let now = mct.count();
            p = process.p.lock().await;
            let got = mct.count();
            p.put_back(context, tid);
            if let Some(why) = p.end.take() {
                break 'run why;
            }
            let step = handle(&mut p, exit, &mct, (t0, now, got, turn), at);
            if p.helper == Helper::Wanted {
                start_helper(&mut p, &process, at);
            }
            match step {
                Step::Go => {}
                Step::End(why) => break 'run why,
                Step::Next => {
                    kick(&p, &process);
                    break;
                }
                Step::Yield => {
                    tick_off();
                    if zygote.is_none() && procs::progress(pid, p.vm.as_ref().map_or(0, |v| v.steps), p.busy_us) {
                        break 'run String::from("killed");
                    }
                    procs::set_threads(pid, p.threads());
                    // its turn over: to the back of the line (its first thread first if its
                    // mail came: picked above), after the core's other tasks
                    p.park(State::Run);
                    kick(&p, &process);
                    drop(p);
                    yield_now().await;
                    turn = mct.count();
                    break;
                }
            }
            kick(&p, &process);
        }
    };
    tick_off();
    // the helper gone (it leaves at its thread's next exit: its tick), then the process is
    // this runner's alone
    process.p.lock().await.ending = true;
    process.wake_helper.signal(());
    while Arc::strong_count(&process) > 1 {
        Timer::after(Duration::from_millis(1)).await;
    }
    let Ok(process) = Arc::try_unwrap(process) else { unreachable!("the helper is gone") };
    let mut p = process.p.into_inner();
    p.log.drain(..).for_each(|l| say!("{l}"));
    // the zygote: frozen where it is, for copies (or apps start without it)
    if let Some(key) = zygote {
        let mut z = ZYGOTE.lock();
        let ours = matches!(*z, ZygoteState::Starting(k) if k == key);
        if result != "zygote" {
            drop(z);
            say!("zygote: ended: {result}; the apps start without it");
            if ours {
                *ZYGOTE.lock() = ZygoteState::Failed(key);
            }
            return;
        }
        p.context.r[0] = 0;
        if !p.others.is_empty() {
            drop(z);
            say!("zygote: it has threads; the apps start without it");
            if ours {
                *ZYGOTE.lock() = ZygoteState::Failed(key);
            }
            return;
        }
        let pages = p.space.pages.len();
        let zy = Zygote { key, pages: core::mem::take(&mut p.space.pages), context: p.context.clone(), mapped: p.space.mapped };
        if ours {
            *z = ZygoteState::Ready(Arc::new(zy));
        }
        drop(z);
        drop(p);
        say!("zygote: ready in {} ms: {pages} pages", born.elapsed().as_millis());
        return;
    }
    let (pid, name, busy) = (p.pid, p.name.clone(), p.busy_us);
    let pages = p.space.pages.len();
    let own = p.space.own();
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
    crate::net::conns_ended(pid);
    let (used, all) = pool_pages();
    say!("[{pid}] {name} ended: {result} [{busy} us in user mode, {pages} pages ({own} its own); pool {used} of {all} in use]");
    procs::ended(pid, steps, result);
    if let Some(n) = notice {
        procs::notice(n);
    }
}

/// A process's helper, on core `at` (of `procs::CORES`), the other than its home runner's:
/// its threads but the first, while they may run; until the process ends.
#[embassy_executor::task(pool_size = 16)]
async fn helper(process: Arc<Process>, at: usize) {
    let mct = Mct::new();
    let pid = process.p.lock().await.pid;
    let mut turn = mct.count();
    'run: loop {
        let mut p = process.p.lock().await;
        p.helper_idle = None;
        if p.ending {
            break;
        }
        if procs::frozen(pid) {
            drop(p);
            leave_core();
            Timer::after(Duration::from_millis(20)).await;
            continue;
        }
        p.ripen(Instant::now().as_micros());
        if !p.pick(false) {
            let until = p.helper_until();
            p.helper_idle = Some(until);
            kick(&p, &process);
            drop(p);
            leave_core();
            match until {
                u64::MAX => process.wake_helper.wait().await,
                t => {
                    let _ = with_deadline(Instant::from_micros(t), process.wake_helper.wait()).await;
                }
            }
            turn = mct.count();
            continue;
        }
        loop {
            tick_on();
            p.space.table.activate();
            let (mut context, tid) = p.take_out();
            let log = core::mem::take(&mut p.log);
            drop(p);
            log.iter().for_each(|l| say!("{l}"));
            let t0 = mct.count();
            let exit = user::enter(&mut context);
            let now = mct.count();
            p = process.p.lock().await;
            let got = mct.count();
            p.put_back(context, tid);
            if p.ending {
                p.running = false;
                break 'run;
            }
            match handle(&mut p, exit, &mct, (t0, now, got, turn), at) {
                Step::Go => {}
                Step::End(why) => {
                    // (the home runner ends it)
                    p.running = false;
                    if p.end.is_none() {
                        p.end = Some(why);
                    }
                    process.wake_home.signal(());
                    drop(p);
                    leave_core();
                    // (until it is told to leave: the process's end)
                    while !process.p.lock().await.ending {
                        process.wake_helper.wait().await;
                    }
                    break 'run;
                }
                Step::Next => {
                    kick(&p, &process);
                    break;
                }
                Step::Yield => {
                    p.ripen(Instant::now().as_micros());
                    p.park(State::Run);
                    kick(&p, &process);
                    drop(p);
                    leave_core();
                    yield_now().await;
                    turn = mct.count();
                    break;
                }
            }
            kick(&p, &process);
        }
    }
    leave_core();
}

/// This core leaves the process it ran (a helper's, before it waits: its table not this
/// core's, so the home runner may drop it).
fn leave_core() {
    tick_off();
    user::deactivate();
}

/// An answer of bytes: copied to `at` if it fits in `cap` bytes, else kept for `TAKE`; its
/// length (or why not).
fn reply(space: &mut Space, vm: &mut VmProc, tid: u32, bytes: Vec<u8>, at: usize, cap: usize) -> u32 {
    let len = bytes.len();
    vm.kept.retain(|k| k.0 != tid);
    if len <= cap {
        if let Err(e) = space.copy_out(at, &bytes) {
            return e as i32 as u32;
        }
    } else {
        vm.kept.push((tid, bytes));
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
    let (pid, tid) = (p.pid, p.tid);
    let name = p.name.clone();
    let space = &mut p.space;
    let regions = &mut p.regions;
    let vm = p.vm.as_deref_mut()?;
    let err = |e: Error| e as i32 as u32;
    Some(match n {
        call::BOOT => {
            let boot = vm.boot.take().unwrap_or_default();
            (reply(space, vm, tid, boot, a2, a3), Then::Go)
        }
        call::ZYGOTE if vm.zygote.is_some() => (0, Then::Zygote),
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
                Some(Call::SendShared(to, what, arg, text, h, writable)) => {
                    let sent = match regions.get(h as usize).and_then(Clone::clone) {
                        // (a negative `what` is the system's)
                        Some((region, may_write)) if what >= 0 && to != pid => {
                            let mut m = procs::Msg::new(what, arg, text);
                            m.region = Some((region as Arc<dyn core::any::Any + Send + Sync>, writable && may_write));
                            procs::send(Some(to), m).is_ok()
                        }
                        _ => false,
                    };
                    Answer::Bool(sent)
                }
                Some(Call::Threads(threads, isolates)) => {
                    vm.threads = (threads, isolates);
                    Answer::Unit
                }
                Some(Call::Libraries(mut libs)) => {
                    libs.truncate(64);
                    vm.libraries = libs;
                    Answer::Unit
                }
                Some(c) => match ferrite_vm::sys::permit(c, &name, vm.permissions) {
                    // a job of the storage's: the thread parked till it is done (`ripen`)
                    Ok(c) if crate::process::is_file(&c) => {
                        let op = crate::process::file_op(pid, c);
                        p.files.push((p.tid, op));
                        p.park(State::File { at: a2, cap: a3, since: Instant::now().as_micros() });
                        return Some((0, Then::Block));
                    }
                    Ok(c) => ferrite_vm::sys::serve_call(&crate::SYSTEM, Some(&crate::process::FILES), pid, c),
                    Err(a) => a,
                },
                None => Answer::Unit,
            }
            .encode();
            (reply(space, vm, tid, answer, a2, a3), Then::Go)
        }
        call::TAKE => match vm.kept.iter().position(|k| k.0 == tid).map(|i| vm.kept.swap_remove(i).1) {
            Some(b) if b.len() == a1 => match space.copy_out(a0, &b) {
                Ok(()) => (0, Then::Go),
                Err(e) => (err(e), Then::Go),
            },
            _ => (err(Error::Invalid), Then::Go),
        },
        call::MAIL => {
            vm.steps = u64::from(r[0]) | u64::from(r[1]) << 32;
            vm.quiet_us = 0;
            let mail = procs::take(pid, &mut vm.seen);
            let events: Vec<Event> = (mail.state.map(|(shown, top)| Event::Window(shown, top)).into_iter())
                .chain(mail.msgs.into_iter().map(|m| {
                    // a region: a handle of its own (none left: the message without it)
                    let region = m.region.and_then(|(r, w)| Some((r.downcast::<Region>().ok()?, w)));
                    let given = region.and_then(|(r, w)| {
                        let len = r.len() as u32;
                        Some((give_region(regions, r, w)?, len, w))
                    });
                    match (m.http, given) {
                        _ if let Some(e) = m.binder => Event::Binder(e),
                        (Some((id, outcome)), _) => Event::Http(id, outcome),
                        (None, Some((h, len, w))) => Event::Shared(m.what, m.arg, m.text, m.at, h, len, w),
                        (None, None) => Event::Message(m.what, m.arg, m.text, m.at),
                    }
                }))
                .collect();
            let bytes = if events.is_empty() { Vec::new() } else { Event::encode_all(&events) };
            (reply(space, vm, tid, bytes, a2, a3), Then::Go)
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

/// A thread's call (`THREAD`, `THREAD_EXIT`, `JOIN`, `DETACH`, `WAIT`, `WAKE`,
/// `THREAD_ID`): what next (its r0 set, or the thread parked: `Then::Block`); None: not one.
fn answer_thread(p: &mut Proc, n: u32) -> Option<Then> {
    let r = p.context.r;
    let err = |e: Error| e as i32 as u32;
    let now = Instant::now().as_micros();
    let r0 = match n {
        call::THREAD => {
            let (entry, size) = (r[0], r[3] as usize);
            let tid = (1..abi::THREADS_MAX as u32).find(|&t| !p.others.iter().any(|o| o.tid == t) && p.tid != t);
            let ok = size > 0 && size.is_multiple_of(PAGE) && size < abi::THREAD_SLOT;
            match (tid, ok) {
                (_, false) => err(Error::Invalid),
                (None, _) => err(Error::NoMemory),
                (Some(_), _) if p.space.mapped + size > abi::MAP_LIMIT => err(Error::NoMemory),
                (Some(tid), true) => {
                    let top = abi::THREADS_START + (tid as usize + 1) * abi::THREAD_SLOT;
                    match p.space.map_new(top - size..top, Access::WRITE) {
                        Err(e) => err(e),
                        Ok(()) => {
                            p.space.mapped += size;
                            let mut context = Context::new(entry, top as u32);
                            (context.r[0], context.r[1]) = (r[1], r[2]);
                            p.others.push_back(Thread { tid, context, state: State::Run, detached: false });
                            // (a second thread: a runner on the other core too)
                            if p.helper == Helper::None {
                                p.helper = Helper::Wanted;
                            }
                            tid
                        }
                    }
                }
            }
        }
        call::THREAD_EXIT if p.tid == 0 => return Some(Then::Exit(r[0] as i32)),
        call::THREAD_EXIT => {
            let (tid, code) = (p.tid, r[0] as i32);
            // its stack gone (what it mapped stays the process's)
            let top = abi::THREADS_START + (tid as usize + 1) * abi::THREAD_SLOT;
            let stack = top - abi::THREAD_SLOT + PAGE..top;
            let had = stack.clone().step_by(PAGE).filter(|va| p.space.pages.contains_key(va)).count() * PAGE;
            p.space.unmap(stack);
            p.space.mapped = p.space.mapped.saturating_sub(had);
            let detached = p.detached;
            p.park(State::Ended(code));
            let mut joined = false;
            for t in &mut p.others {
                if matches!(t.state, State::Join { tid: j, .. } if j == tid) {
                    (t.state, t.context.r[0]) = (State::Run, code as u32);
                    joined = true;
                }
            }
            if joined || detached {
                p.others.retain(|t| t.tid != tid);
            }
            return Some(Then::Block);
        }
        call::JOIN => {
            let tid = r[0];
            let joined = p.others.iter().any(|t| matches!(t.state, State::Join { tid: j, .. } if j == tid));
            match p.others.iter().find(|t| t.tid == tid) {
                Some(t) if t.detached || joined => err(Error::Invalid),
                Some(t) => match t.state {
                    State::Ended(code) => {
                        p.others.retain(|t| t.tid != tid);
                        code as u32
                    }
                    _ => {
                        p.park(State::Join { tid, since: now });
                        return Some(Then::Block);
                    }
                },
                None => err(Error::Invalid),
            }
        }
        call::DETACH => {
            let tid = r[0];
            if tid == p.tid {
                p.detached = true;
                0
            } else {
                match p.others.iter_mut().find(|t| t.tid == tid) {
                    None => err(Error::Invalid),
                    Some(t) if matches!(t.state, State::Ended(_)) => {
                        p.others.retain(|t| t.tid != tid);
                        0
                    }
                    Some(t) => {
                        t.detached = true;
                        0
                    }
                }
            }
        }
        call::WAIT => {
            let (addr, expected, us) = (r[0] as usize, r[1], r[2]);
            if !addr.is_multiple_of(4) {
                err(Error::Invalid)
            } else {
                match p.space.copy_in(addr, 4) {
                    Err(e) => err(e),
                    Ok(w) if u32::from_le_bytes([w[0], w[1], w[2], w[3]]) != expected => err(Error::Again),
                    Ok(_) => {
                        let until = if us == u32::MAX { u64::MAX } else { now + u64::from(us) };
                        p.park(State::Wait { addr, until, since: now });
                        return Some(Then::Block);
                    }
                }
            }
        }
        call::WAKE => {
            let (addr, mut n) = (r[0] as usize, r[1]);
            let mut woken = 0;
            for t in &mut p.others {
                if n == 0 {
                    break;
                }
                if matches!(t.state, State::Wait { addr: a, .. } if a == addr) {
                    (t.state, t.context.r[0]) = (State::Run, 0);
                    n -= 1;
                    woken += 1;
                }
            }
            woken
        }
        call::THREAD_ID => p.tid,
        _ => return None,
    };
    p.context.r[0] = r0;
    Some(Then::Go)
}

/// A handle for `region` in process `p` (its lowest free), unless it has [`abi::SHARES_MAX`].
fn give_region(p: &mut Vec<Option<(Arc<Region>, bool)>>, region: Arc<Region>, writable: bool) -> Option<u32> {
    let i = match p.iter().position(Option::is_none) {
        Some(i) => i,
        None if p.len() < abi::SHARES_MAX => {
            p.push(None);
            p.len() - 1
        }
        None => return None,
    };
    p[i] = Some((region, writable));
    Some(i as u32)
}

/// Shared memory's calls (`SHARE_NEW`, `SHARE_MAP`, `SHARE_CLOSE`): r0; None: not one.
fn answer_share(p: &mut Proc, n: u32) -> Option<u32> {
    let r = p.context.r;
    let (a0, a1, a2) = (r[0] as usize, r[1] as usize, r[2]);
    let held = |p: &Proc, h: usize| p.regions.get(h).and_then(Clone::clone);
    let result = match n {
        call::SHARE_NEW => (|| {
            if a0 == 0 || !a0.is_multiple_of(PAGE) || a0 > abi::SHARE_MAX {
                return Err(Error::Invalid);
            }
            // (what its handles hold counts as mapped while it holds them)
            let holds: usize = p.regions.iter().flatten().map(|(r, _)| r.len()).sum();
            if p.space.mapped + holds + a0 > abi::MAP_LIMIT {
                return Err(Error::NoMemory);
            }
            let region = Arc::new(Region::new(a0).ok_or(Error::NoMemory)?);
            give_region(&mut p.regions, region, true).ok_or(Error::TooMany)
        })(),
        call::SHARE_MAP => (|| {
            let (region, may_write) = held(p, a0).ok_or(Error::Invalid)?;
            let range = pages(a1, region.len())?;
            let threads = abi::THREADS_START..abi::THREADS_START + abi::THREADS_MAX * abi::THREAD_SLOT;
            if range.start < threads.end && threads.start < range.end {
                return Err(Error::Invalid);
            }
            let access = match a2 {
                prot::READ => Access::READ,
                prot::WRITE if may_write => Access::WRITE,
                prot::WRITE => return Err(Error::NotPermitted),
                _ => return Err(Error::Invalid),
            };
            if range.clone().step_by(PAGE).any(|va| p.space.pages.contains_key(&va)) {
                return Err(Error::Exists);
            }
            if p.space.mapped + region.len() > abi::MAP_LIMIT {
                return Err(Error::NoMemory);
            }
            for (va, page) in range.clone().step_by(PAGE).zip(&region.pages) {
                // SAFETY: the region's page, kept by `pages` while mapped here (and by every
                // other process that maps it).
                if unsafe { p.space.table.map(va, page.0, access) }.is_err() {
                    p.space.unmap(range.start..va);
                    return Err(Error::Invalid);
                }
                p.space.pages.insert(va, Held { page: page.clone(), access, region: Some(may_write) });
            }
            p.space.mapped += region.len();
            Ok(0)
        })(),
        call::SHARE_CLOSE => match p.regions.get_mut(a0) {
            Some(h @ Some(_)) => {
                *h = None;
                Ok(0)
            }
            _ => Err(Error::Invalid),
        },
        _ => return None,
    };
    Some(result.unwrap_or_else(|e| e as i32 as u32))
}

/// The network's calls (`RANDOM`, `CONNECT`, `SEND`, `RECV`, `CLOSE`) and `POKE`: what
/// next (r0 set, or the thread parked until its op is done); None: not one.
fn answer_net(p: &mut Proc, n: u32) -> Option<Then> {
    use crate::net::{self, Op};
    let r = p.context.r;
    let (a0, a1, a2, a3) = (r[0] as usize, r[1] as usize, r[2] as usize, r[3]);
    let err = |e: Error| e as i32 as u32;
    let pid = p.pid;
    // (an app's permission; the system's programs may)
    let may = p.vm.as_ref().is_none_or(|v| v.permissions & ferrite_format::permissions::INTERNET != 0);
    let now = Instant::now().as_micros();
    let op = match n {
        call::POKE => {
            let asleep = p.others.iter().any(|t| t.tid == 0 && matches!(t.state, State::Sleep(_)));
            if asleep {
                p.mail_came();
            } else if p.tid != 0 {
                p.poked = true;
            }
            p.context.r[0] = 0;
            return Some(Then::Go);
        }
        call::RANDOM => {
            let mut b = [0u8; 256];
            p.context.r[0] = match a1 <= b.len() && crate::random::fill(&mut b[..a1]) {
                false => err(Error::Invalid),
                true => p.space.copy_out(a0, &b[..a1]).map_or_else(err, |()| 0),
            };
            return Some(Then::Go);
        }
        call::CLOSE => {
            p.context.r[0] = if net::conn_close(a0, pid) { 0 } else { err(Error::Invalid) };
            return Some(Then::Go);
        }
        call::CONNECT | call::SEND | call::RECV if !may => {
            p.context.r[0] = err(Error::NotPermitted);
            return Some(Then::Go);
        }
        call::CONNECT => {
            let host = match (a1 > 0 && a1 <= 253).then(|| p.space.copy_in(a0, a1)) {
                None => Err(Error::Invalid),
                Some(Err(e)) => Err(e),
                Some(Ok(b)) => String::from_utf8(b).map_err(|_| Error::Invalid),
            };
            let conn = host.and_then(|h| Ok((h, net::conn_open(pid)?)));
            match conn {
                Err(e) => {
                    p.context.r[0] = err(e);
                    return Some(Then::Go);
                }
                Ok((host, conn)) => {
                    net::conn_start(conn, pid, Op::Connect(host, a2 as u16, a3));
                    p.park(State::Net { conn, buf: 0, connect: true, since: now });
                    return Some(Then::Block);
                }
            }
        }
        call::SEND => match (a2 <= abi::NET_IO).then(|| p.space.copy_in(a1, a2)) {
            None => Err(Error::Invalid),
            Some(Err(e)) => Err(e),
            Some(Ok(b)) => Ok((Op::Send(b, a3), 0)),
        },
        call::RECV if a2 == 0 || a2 > abi::NET_IO => Err(Error::Invalid),
        call::RECV => Ok((Op::Recv(a2, a3), a1)),
        _ => return None,
    };
    match op {
        Ok((op, buf)) => {
            if !net::conn_start(a0, pid, op) {
                p.context.r[0] = err(Error::Invalid);
                return Some(Then::Go);
            }
            p.park(State::Net { conn: a0, buf, connect: false, since: now });
            Some(Then::Block)
        }
        Err(e) => {
            p.context.r[0] = err(e);
            Some(Then::Go)
        }
    }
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
    if let Some(then) = answer_thread(p, r[7]) {
        return then;
    }
    if let Some(then) = answer_net(p, r[7]) {
        return then;
    }
    if let Some(r0) = answer_share(p, r[7]) {
        p.context.r[0] = r0;
        return Then::Go;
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
                    p.log.push(format!("[{}] {line}", p.pid));
                }
                Ok(())
            })());
        }
        call::TIME => {
            let t = Instant::now().as_micros();
            (r0, r1) = (t as u32, (t >> 32) as u32);
        }
        call::SLEEP => {
            if let Some(vm) = p.vm.as_deref_mut() {
                vm.quiet_us = 0;
            }
            then = Then::Sleep(u64::from(r[0]) | u64::from(r[1]) << 32)
        }
        call::YIELD => then = Then::Yield,
        call::MAP => {
            r0 = ok((|| {
                let range = pages(a0, a1)?;
                let access = access(a2).ok_or(Error::Invalid)?;
                let threads = abi::THREADS_START..abi::THREADS_START + abi::THREADS_MAX * abi::THREAD_SLOT;
                if range.start < threads.end && threads.start < range.end {
                    return Err(Error::Invalid);
                }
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
                let more = |va: &usize| match p.space.pages[va].region {
                    Some(may_write) => access.exec || access.write && !may_write,
                    None => false,
                };
                if range.clone().step_by(PAGE).any(|va| more(&va)) {
                    return Err(Error::NotPermitted);
                }
                for va in range.step_by(PAGE) {
                    let held = p.space.pages.get_mut(&va).expect("checked above");
                    if access.exec {
                        // what was written is what runs, on every core
                        user::sync_code(held.pa(), PAGE);
                    }
                    held.access = access;
                    let mapped = held.mapped();
                    p.space.table.protect(va, mapped).map_err(|_| Error::Invalid)?;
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
