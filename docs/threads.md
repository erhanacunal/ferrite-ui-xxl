# Threads in the language — design

docs/language.md §17, docs/framework.md "Threads". Steps 1 to 9 built
(green threads in the VM, `Thread`, `Lock`, `lock`, the board's
preemption, drawing the looper's, `Ferrite.Concurrent`); this page is the design and the steps; progress goes at its
end.

## Where it starts

One thread of the language per process: the looper's. Parallel work is
another process (`Process.Send`, Binder, shared memory) or a native
library's threads. The kernel has threads (`THREAD`, futexes, joins:
docs/plan.md, step 11), a process's on both process cores since step 11
below.

What the VM has for it:

- Little of the VM's state is a thread's: `regs`, `frames`, `at`,
  `thrown_at` (and `ret`, `depth`, `code`: a run's, nothing between
  runs). The program (`prog`, the base), the heap, the inline caches, the
  compiled code are everyone's.
- A call that waits: Binder's `Fault::Blocked` leaves the call where it is
  and runs it again when it can go on.
- Handles don't move when the heap is compacted: a lock or a thread is
  named by its handle.

## The model: green threads (M:1)

The language's threads are contexts of one VM, taking turns on the
process's one thread, scheduled by the VM. Not kernel threads with a lock
around the VM (CPython's), not threads on several cores sharing the heap
(Phase 2, below), because:

- The sim, `fr run` and the tests stay deterministic: a switch happens at
  a count of instructions, the same in `tc`, `step` and counted compiled
  code, whatever the host's slices; golden tests and the lang tests'
  comparisons hold.
- Memory safety comes free: one thread runs at a time; the heap and the
  collector need no locks.
- The kernel's threads give concurrency, not parallelism, today anyway.
- Nothing on the hot paths changes: a switch swaps the VM's `regs` and
  `frames` vectors with the next thread's (`Vm::switch_to`); `tc` and
  compiled code keep reading `self.regs` / `self.frames`.

What it doesn't give (Go's goroutines are M:N, several kernel threads
under them; Java 1.1's green threads and Ruby 1.8's were M:1 and were left
for the first two):

1. **No parallelism.** Work on two threads isn't done sooner; it only
   keeps the looper answering. Parallel work stays another process's or a
   native's.
2. **A call that blocks stops every thread.** A long SQLite query, a big
   file read, a long native call: the looper waits too. (Phase 1.5.)
3. **The VM preempts by itself.** The kernel doesn't see these threads:
   a thread in a loop must be stopped by the VM, at a check compiled into
   loops (step 7): a load, a compare and a branch at each loop's turn.
4. **The collector runs on the thread that needed it**, not beside it.
5. **The kernel sees one thread**: priorities are the VM's scheduler's.

## How it works (`crates/vm/src/threads.rs`)

- `Threads`: the list (the main thread first, id 1; others from 2, 64 at
  most), the running one's index, where its slice ends (`switch_at`).
  A `Thread` keeps its registers and frames while another runs (its own
  `frames` vector with `max_frames`' capacity: `tc` writes frames in
  place), its `Ferrite.Thread` object (a root), what it waits for
  (`Block`), and, before it has run, the method its frame 0 runs (its
  class's `Run`).
- `Vm::resume`: while there are threads besides the main one, or the one
  running waits, `schedule` picks who runs: the running one while its
  slice lasts (`SLICE`, 10 000 instructions) and it can, else the next
  that can after it, round the list (the running one last). None can:
  `Slice::Wait` till the earliest (a sleep's end, a timeout, the looper's
  next message). The main thread can run when its frames aren't empty
  (and it isn't waiting in a Binder transaction with none come in), or
  the looper has something due. A worker runs in `run_worker` (frame 0
  entered first); ended, it is gone, and its joiners go on.
- Waiting: an intrinsic sets the running thread's `Block` and faults
  `Fault::Blocked`; the call stays where it was and runs again when
  `schedule` finds the thread can go on (the time came, the lock is free,
  the joined thread gone, a pulse), and takes it from there. Inside a
  native's call into the VM (`invoke`) nothing can wait:
  `Fault::CantWait`, an `InvalidOperationException`.
- `Ferrite.Lock` keeps its holder's id and count in its own fields; the
  intrinsics read and write them (one instruction of one thread: atomic).
  `Wait` lets go of it (its count kept) and takes it again once pulsed or
  timed out and free; `Pulse` tells the one waiting longest (`seq`).
- The program ends when the looper is done (`Main` returned, nothing
  posted, no handler, ...) and no thread but daemons is left, or once the
  running method returns after `Looper.Quit()` (the threads dropped). A
  fault or an exception no one catches on any thread ends it.
- The collector's roots: every thread's frames, their objects, the locks
  they wait for.
- Binder: a two-way transaction only on the main thread (its waiting is
  kept by frame depth, transactions served on top of it); a worker's gets
  `CANT_WAIT`.

## Decided (2026-12-07)

- A thread that isn't a daemon keeps the app alive (Java's rule);
  `Looper.Quit()` ends it whatever runs.
- Round-robin, equal slices: the main thread gets its turn at least every
  `SLICE` times the threads that can run. Not strict priority (a busy
  worker would wait forever behind an animation).
- No `object`: a lock is a `Ferrite.Lock` (C# 13's `System.Threading.Lock`
  with Monitor's `Wait` / `Pulse`), and `lock (x)` takes anything with
  `Enter()` / `Exit()`, as `foreach` takes what has `GetEnumerator()`.
- Phase 2 (parallel threads sharing the heap) only if a need is measured.

## Steps

Phase 1, green threads:

1. This page. Done.
2. The VM's threads: `Threads`, `switch_to`, `schedule`, `run_worker`,
   the collector's roots. Done.
3. Waiting: `Block`, `Fault::Blocked` for threads, `Fault::CantWait`.
   Done.
4. `Ferrite.Thread` (`Start`, `Join(ms)`, `IsAlive`, `Id`, `IsDaemon`,
   `Name`, `Sleep`, `Yield`, `CurrentId`) and `Ferrite.Lock` (`Enter`,
   `TryEnter`, `Exit`, `IsHeldByCurrentThread`, `Wait(ms)`, `Pulse`,
   `PulseAll`): `lib/Thread.fr`, the intrinsics. Done.
5. `lock (x) { }` (the parser: `{ var l = x; l.Enter(); try { ... }
   finally { l.Exit(); } }`). Done.
6. Lang tests `threads_*`: counting under a lock while allocating, sleeps
   beside the looper, daemons, `Wait` / `PulseAll` (a bounded queue),
   refusals and timeouts, an exception on a thread; under qemu compiled
   too. Done.
7. **Preemption on the board.** Done. A `preempted` build counts no
   instructions; the host says when a slice is over: `threads::SWITCH`,
   set by `request_switch` (the runtime's `ticker.rs`: a kernel thread
   sleeping 10 ms at a time while the program has several threads, else
   waiting on a futex; made at the first `Thread.Start`, as the zygote
   can't have threads; `Vm::on_threads` tells it). `tc` reads it where it
   branches back (`branch!`) and calls; compiled code at a loop's head and
   a method's start, from its own copy in `Ctx` (one load:
   `request_switch` writes both). They leave as at a budget's end; the
   running thread gives up the core (`switch_now`; inside a native's call
   into the VM, or with one thread, the word is cleared instead). The same
   check is Phase 2's safepoint. `schedule` reads the host's clock live
   (`time_now`): a message comes due while the threads run.
8. **The looper's only**: done. `Screen`'s drawing and showing and
   `View`'s node intrinsics (so `Window`, `Canvas`, every view's drawing)
   refuse another thread: `Fault::WrongThread`, an
   `InvalidOperationException` ("Only the looper's thread may draw and
   touch views.", Android's `CalledFromWrongThreadException`);
   measuring (`Screen.Width` / `Height` / `Inset`, `TextWidth`,
   `TextAscent`, `LineHeight`) and decoding images are anyone's
   (`intrinsics::looper_only`). Lang test
   `threads_leave_drawing_to_the_looper`.
9. **Above**: done, in the language alone (`lib/Concurrent.fr`, namespace
   `Ferrite.Concurrent`: its names would hide an app's own in `Ferrite`,
   as `Handler` hid a test's delegate), on `Lock`'s `Wait` / `Pulse`:
   `HandlerThread` (a loop of its own: by time, then posting order;
   `Remove`, `Quit`, `QuitSafely`) and `Handler` (to one, or to the
   looper: `RemoveCallbacks` by `Matches`), `Executor` (up to N threads
   made as work comes, each ending when none is left: an idle executor
   keeps no thread, so the app ends as without it; `Execute`, `Submit`,
   `Shutdown`, `AwaitIdle`) and `Future<T>` (`Get(ms)`: the work's
   exception as an `ExecutionException`, `TimeoutException`; `Cancel`;
   `ContinueWith` on the looper: its own `Deliver` posted, a method
   group in generic code since 2026-12-08), `CountDownLatch`,
   `Semaphore`, `BlockingQueue<T>`. Lang tests `threads_handlers`,
   `threads_executors_and_friends`. `async` / `await` came after, without
   threads and without a state machine: the method's frame saved at an
   `await`, Dart's way (docs/language.md, "`async` and `await`").
10. **Done.** An example (`examples/threads`: workers computing beside
    the looper's ticks) and a golden test, `worker` (`examples/worker`:
    the primes counted on a thread, then on an isolate, the busy bar and
    the frames going on meanwhile; a thread that throws ends the app);
    `fr ps` the threads (a table: the kernel's threads, the VM's, its
    isolates: the runtime tells them when they change, `msg::Call::Threads`,
    the kernel keeps them, `procs::set_threads`, `/api/status`'s
    `threads` / `vm_threads` / `isolates`); a fault's report naming its
    thread (`, on thread 2 "failing"`: its `Name`; `Vm::fault_text`; a
    kernel thread's fault already said `in thread N`).

Phase 1.5, calls that block off the VM's thread: a file read, a SQLite
query (a statement's step), ... run on a kernel thread of the runtime's
(`user/rt`, as its HTTP already does), the green thread that called
waiting (`Block`) till it is done; the others, the looper too, go on.
libuv's thread pool, Go's hand-off at a system call. Point 2 above solved
without sharing the heap. In two parts:

- **A, the runtime's work** (done): `crates/vm/src/offload.rs`. A host
  gives `Vm::offload` (`Offload::start(job)`); an intrinsic's slow part,
  what it needs moved in, runs as a `Job` there while its green thread
  waits (`Block::Job`, `Thread::job`), and when the thread runs again the
  intrinsic does too and takes the outcome (`job_result`). Only with
  another thread to run, where the thread can wait (not in a native's
  call into the VM): else, and without a host's, the work runs on the
  VM's thread as before (the sim, `fr run`). What goes out:
  `Image.Decode` / `FromBytes` of 16 KiB and more (`WORTH`), SQLite's
  `Execute` and a statement's step (`sql.rs`' `sql_off`: the database or
  statement out of its table meanwhile, every other SQLite call waiting,
  `Block::SqlBusy`; a statement whose last step took under 2 ms runs its
  next on the VM's thread, `Stmt::quick`, timed one step in 16 while it
  is quick: the runtime's clock is a call to the kernel). `user/rt`'s
  `offload.rs`: one kernel thread made at the first job, the jobs in
  order, the core given to it as each comes (`yield_now`: a short one is
  done when the VM's thread has the core back, and its green thread goes
  on, `schedule`), each done poking the looper; the runtime's threads
  call the kernel at once (an answer too long for its buffer is kept by
  the kernel per thread, `TAKE`). The file calls go there too
  (`files_off`): the worker waits in the kernel, the looper goes on. The tests' host runs a job
  at once (`AtOnce`, lang test `threads_work_off_the_vm`).
- **B, the kernel's files** (done): `ext4_rs` is async (3.0), the eMMC's
  transfers DMA awaited on its interrupt (the HAL's `mmc` `asynch`:
  the phone's `IRQ_HSMMC0` gated by the controller's masks, the IDMAC's
  `IDINTEN` too; the tablet's at the GIC). `bsp/common/files.rs`: every
  file call a job (`Op`), the jobs one at a time, in order, driven by
  `storage_task` on CPU0 (where the interrupt is taken) or by a caller
  that can't await (`Op::wait`, any core: it drives them itself; at boot,
  before the task, the transfers polled); CPU3's HTTP awaits. A process's
  file call (`CALL`: `process::is_file`) is a job (`file_op`), only the
  calling thread parked (`State::File`) till it is done (`procs::poke`,
  `ripen` writes the answer), as `CONNECT` / `RECV` are: its other
  threads, the looper too, go on.

Phase 2, threads on several cores sharing the heap (big; begun
2026-12-07 by the kernel's part, which is worth having alone: a native
library's threads and the runtime's own, offload's and HTTP's, run
beside the VM's):

11. **The kernel: a process's threads on both process cores.** A process
    has a runner on its core (its task, as before) and, from its second
    thread, a helper on the other (`helper`, spawned there through that
    core's `SendSpawner`). Its `Proc` is behind an async lock
    (`Process`: a runner waits for it without spinning, as a call's
    answer can take milliseconds: a frame decoded), held while a
    thread's exit is answered, never while user code runs. A running
    thread's registers are its runner's, its place in the list a
    `State::Running`; the call handlers act on the thread put back as
    the current one (`put_back` / `take_out`), as before. The first
    thread (the looper's: the mail, not responding) only on the
    process's core. An idle runner is woken when a thread it may run is
    ready or a wait it didn't count ends sooner (`kick`). The TLB: the
    HAL's maintenance is already broadcast (`TLBIMVAIS`, `TLBIASIDIS`);
    a page leaves the table before it goes back to the pool; a fault the
    map no longer explains (another core changed it meanwhile) is
    retried. Tests: `user/tests` `threads`, threads counting on two
    cores.

Steps 12-16 as first written (the VM split, a heap shared across
cores, its collector stopping every thread, the caches made race-safe,
the memory model) were measured on 2026-12-08 as weeks of work across
the VM's core with nothing faster until all of them were done, and no
need measured for them: replaced by isolates (Dart's; web workers),
parallel code of the language with nothing shared but messages and
`SharedMemory`:

12. **Isolates in the VM.** `Ferrite.Isolate` (`lib/Isolate.fr`):
    `Isolate.Start(name)` runs a class of the app (a constructor of no
    arguments and `void Main()`, as `Program`) in a VM of its own: its
    own heap, looper, green threads; the program shared (`Vm::prog` an
    `Arc<Program>`: read only after `Vm::new`). Messages both ways as a
    process's (`what`, `arg`, `text`, a `SharedMemory`): `Send` /
    `SendShared` to it, its `MessageHandler` (`Looper.SetHandler`);
    `Isolate.SendToParent` back, the parent's `OnMessage`; `OnExit`
    (its error) once it ends; `Stop()`. A running isolate keeps its
    parent alive (as a thread that isn't a daemon). Refused in an
    isolate: drawing and views, HTTP, Binder
    (`InvalidOperationException`). `crates/vm/src/isolate.rs`: a
    `Link` between the two (queues behind a spin lock, a word the
    child's host waits on, the parent's wake), `Runner` (the host's:
    an isolate on a thread of its own); without one (the sim, `fr run`,
    the tests) the parent's `resume` runs its isolates in turn, by
    the same budget: deterministic. The preemption word
    (`threads::SWITCH`) stays the main VM's; an isolate's green threads
    switch where they wait. Lang tests `isolates_*`.
13. **Isolates on the board.** `user/rt`'s `Runner`: a kernel thread an
    isolate (on the other process core: step 11), waiting on its
    `Link`'s word, the parent woken by `POKE`; its compiled code in a
    slice of the code region of its own (`code.rs`); not the app's
    native libraries yet. `examples/isolates`: work split between
    isolates, timed against one.

## Progress

- 2026-12-07: steps 1-6. `threads.rs`, `resume` scheduling (nothing
  changes while there is one thread that doesn't wait), `lib/Thread.fr`,
  the `lock` statement; `cargo test --workspace` and `qemu-lang.sh` pass
  (144 lang tests, compiled counted and not). The golden `apps`: the
  framework's size (Thread.fr).
- 2026-12-07: step 7. `examples/threads` on the tablet (1000 MHz): two
  workers that never wait (primes in a compiled loop, `Fib(27)` by
  recursion in `tc`) beside the looper ticking every 100 ms: the latest
  tick 9 ms late (without step 7 it waits for the work, 4.5 s). Its cost,
  `examples/bench` on the tablet (ns a pass; the empty loop's, then the
  rest less it), the check compiled out / reading the word through its
  address / from `Ctx`: loop 2.0 / 5.7 / 3.7, frame 50.8 / 55.7 / 50.7,
  virtual 61.9 / 69.5 / 65.5, array 7.5 / 13.4 / 11 (noisy); the rest
  the same within noise. What is left is the loop's load, compare and
  branch (ART's suspend check costs the same).
- 2026-12-07: Phase 1.5, part A, on the phone (1100 MHz):
  `examples/threads` with a third worker asking SQLite for a 2 s step (a
  recursive query of a million rows): the looper's latest tick 33-43 ms
  late (on the VM's thread it would wait the whole step). 5000 inserts
  on a thread beside the looper: 396 ms all on the VM's thread, 880 ms
  with every step a job (a sleep, a wake, a poke and a turn each), 593
  ms quick statements kept on the VM's thread but timed each step (two
  `TIME` calls), 454-466 ms timed one step in 16.
- 2026-12-07: Phase 1.5, part B, on the phone: a thread writing and
  reading 1 MiB files three times (`Files.Write` / `Read`: 62-88 ms and
  36-54 ms each) beside a 10 ms looper tick: the latest tick 80 ms late
  before, 69 with the kernel's files async (the VM's thread still made
  the call), 63 with the calls off it (`files_off`) but the runtime's
  `ask` under one lock (the looper's `MAIL` waited for it), 26 with the
  answers kept per thread and no lock. `examples/threads`: 18 ms; its
  5000 SQLite inserts 652 ms there, beside `fib` and `primes` on the
  same VM thread; alone (part A's program) 462 ms, as before: the
  inserts' file calls are few (about 60, at the commit), but each step
  asked the system for the wall clock's offset and the zone, two `CALL`s
  (10112 for the run, 136 ms in the kernel alone). Kept a second
  (`Sql::clock`): 102 calls, the inserts 237-245 ms (the tablet: 301 ->
  199-208 ms).
- 2026-12-08: Phase 2, step 11, on both boards. `user/tests` `threads`
  all ok: two threads' work 200.9 ms, one's alone 200.8 (tablet); a
  lock fought over without yields, 200 000 counts in 19 ms; a round trip
  between two threads 9.1 us (14.7 when they took turns on one core).
  `examples/threads` on the tablet: the 3 s SQLite step (the runtime's
  offload thread) 5427 -> 3078-3086 ms, primes (the VM's thread)
  7625 -> 5277-5512 ms, the inserts 641 -> 590-625 ms, the looper's
  latest tick 11-12 -> 8-23 ms late; on the phone the inserts 652 ->
  431-437 ms, the latest tick 19-30 ms late (18 before). Found on the
  board: a `LOG`'s lines printed under the process's lock held it 5-12
  ms (the console), the helper's threads waiting (the ticker too: the
  looper's ticks 33 ms late): now printed once it is let go
  (`Proc::log`); a call's kernel time counted from the lock taken. Left:
  a helper shares its core with that core's processes, whose calls are
  answered there synchronously (the launcher's after an install: 18-33
  ms each), so a thread it holds may wait meanwhile (the 23 ms tick).
  Fixed on the way: `Space::unmap` gave a page back to the pool before
  it left the table, and a write to a writable page that faulted for
  another reason (an alignment fault) was retried for ever.
- 2026-12-08: steps 12-16 replaced by isolates; steps 12 and 13.
  `crates/vm/src/isolate.rs`, `lib/Isolate.fr`, lang tests
  `isolates_exchange_messages`, `isolates_refusals_faults_and_stop`;
  `Vm::prog` an `Arc<Program>`; the preemption word a VM's own
  (`threads::Switch`: the main VM's `SWITCH`, an isolate's its link's,
  which `Stop()` raises, compiled code's copy too, under the link's lock
  so never once the isolate's VM is gone). `user/rt`'s `isolate.rs`: a
  kernel thread each, waiting on its link's word (the runner's `wake`:
  a futex `WAKE`; the first try only bumped it, and an isolate asleep
  never saw its second message), its code in an eighth of the code
  region's second half (`code::take`). `examples/isolates` on the
  tablet: the primes below 600 000 by the looper alone 11 619 ms, by two
  isolates 6563 ms (1.77x; the halves aren't quite the same work); a
  round trip to an isolate 41 us; the looper's ticks meanwhile at most
  5 ms late. The phone (hardware division): alone 397 ms, two isolates
  237-241 ms run from the board (`POST /api/run`), 3 888 -> 2 224 ms for
  the primes below 3 000 000; a round trip 97-179 us. Run by `fr run`
  it is 366-396 ms: the install has the launcher refresh on CPU2, the
  helper's core, with the calls step 11 left answered there (above), so
  the two isolates mostly take turns on CPU1 meanwhile. An isolate
  starts in ~6 ms (both boards), its first message answered then.
- 2026-12-08: what step 11 left, the calls a process's core answers
  while its threads wait. Measured by a probe (each `serve_call` over 2
  ms logged): the launcher's `Package(id)` for each of ~25 packages
  after any install, 12-16 ms each (`apps::info` read the package's file
  and waited for the storage's task on CPU0), and every `Debug.Log`,
  2.5-4.5 ms (the console's UART, 87 us a byte, on the printing core).
  Now what `PackageManager` asks is kept (`apps::known`, dropped when a
  package changes; a read begun before a change isn't kept), and what
  isn't known, like Settings' `storage.*` facts, is a job of the
  storage's as a file call is (only the asking thread parked); the
  console is buffered on both boards (the tablet's HAL had it,
  `buffer_console`; the phone's HAL got it: its UART's transmit
  interrupt). After: no call over 2 ms; the launcher's work at boot
  2118 -> 119 ms (tablet); `examples/threads` on the tablet the latest
  tick 8-23 -> 4-6 ms late, the inserts 590-625 -> 516-530 ms, the
  SQLite step 3078 -> ~2700 ms, primes 5277-5512 -> 4638 ms; on the
  phone the latest tick 19-30 -> 1 ms late, the inserts 431-437 -> 395
  ms; `examples/isolates` by `fr run` on the phone 366-396 -> 231-233
  ms, as when started from the board.
- 2026-12-08: step 10. The golden test found two bugs of counted
  slices (the sim's, the tests', `fr run`'s; the boards' runtime is
  preempted by the tick instead): `Thread.Start` ended the running
  thread's slice (`switch_at`) but not the run going on (`slice_end`),
  so it ran on to the host's budget (a million instructions) before the
  new one's turn; and once the last worker ended, the main one's
  `slice_end` kept that worker's slice's end: every later run ended at
  once, the program stuck (lang test `threads_main_runs_on_after_the_last_worker`).
  The sim's clock now charges a busy turn its instructions' time (100 a
  µs, its isolates' too: `Vm::isolate_steps`): a computing process no
  longer holds the clock still, the frames starved. On the boards,
  `examples/worker` counting the primes below 300 000 while the looper
  draws: tablet, 249 frames on a thread, 124 on an isolate; phone 18
  and 48. (Not the looper slowed: ~58 frames a second each way, the
  counts the work's times. What they showed was compiled code's: a
  callback made the rest of its caller's loop interpreted, and the A9's
  divisions; docs/aot.md, 2026-12-08. After: tablet 1.58 s on a thread,
  1.54 s on an isolate; phone 171 and 166 ms.) `fr ps` on the tablet
  while it counts on an isolate: 3 kernel threads, 1 VM thread, 1
  isolate.
