# Compiling to ARM on the device (AOT) — plan

docs/plan.md, phase 7: "AOT to ARM". Not built. This page is the design
and the steps; progress goes at its end.

## What it is for (measured, step 0)

The phone (GT-I9500, 1100 MHz), 2026-12-06:

- **The UI doesn't need it.** The VM is 0.7 % of a core while a list
  scrolls (docs/plan.md, "Speed", 2026-12-03); a frame is the display's
  and the GPU's.
- **Code that computes does.** `examples/plasma`, the same fill each
  frame: the native library 990 µs, the VM 48-56 ms: **50×**. The bench:
  `loop` 25.6 ns (~28 cycles an iteration of a few instructions),
  `arith` 38.4, `field` 43.4, `array` 69.8, `frame` 126.9, `virtual`
  115.6, `new` 151.7; the whole 1.16 s.
- **Targets:** plasma's VM half under 10 ms a frame (60 frames a second
  with the rest), `loop` under 5 ns. The phone first (the A15: `sdiv`,
  VFPv4); the tablet after (a division helper).

Android's way: dex2oat compiles an app's verified bytecode on the device,
at install, into code for that CPU; the boot image's code (the
framework's) is compiled once and shared by every process from the
zygote. Ours the same: the VM compiles, not `fr`.

## Why on the device, not in `fr`

- **What the code needs is known only after linking.** Module-local
  indices never reach the interpreter (`link.rs` rewrites them); field
  slots continue a superclass that may be the framework's; the base's
  methods a process redoes (`Program::on`, `finish`) are its own copies.
  `fr` knows none of it: its code would carry relocations and be tied to
  one framework.
- **The gains come after linking.** Inlining (`inline.rs`), calls made
  direct by class hierarchy analysis (`Program::finish`): the compiler
  compiles what the interpreter runs, `Table::seal`'s code.
- **Trust stays where it is.** The rule: "the VM stays memory-safe on any
  module that passes `link.rs`". Machine code in a module can't be
  checked; machine code the VM made from checked bytecode is the VM's own
  output, trusted as `image.rs`'s base image is (a checksum, keys, the
  firmware's stamp).

## What makes it simpler than it looks

1. **Handles, not pointers.** A reference is an index into the heap's
   handle table (`heap.rs`); the collector moves objects by rewriting the
   table. A handle in an ARM register stays right across a collection.
   So compiled code needs **no stack maps**: the collector only runs
   outside compiled code, and the code reloads the table's and the
   arena's addresses after anything that may have moved them (an exit, a
   call, an allocation).
2. **`tc.rs`'s split is the compiler's template.** A handler does only
   `step`'s happy path; every fault and uncommon case goes to `step`
   (`slow!`). Compiled code the same: **compiled code never faults.** A
   null, an index out of range, a zero divisor, a native callee, a full
   heap, too deep a call: the code writes the frame's pc, leaves, `step`
   runs that instruction (and decides the fault, its place, its
   exception). Fault locations, `Vm::catch` and unwinding stay as they
   are; no native-pc-to-bytecode map is needed for them.
3. **The frame stack stays the truth.** `Vm::frames` / `Vm::regs` as
   today; compiled code reads and writes the same registers in memory
   (first steps) and pushes the same `Frame`s. The interpreter and
   compiled code can hand a method's frame to each other at any
   instruction.
4. **What a process needs is already there.** `call::PROTECT` with
   `prot::EXEC` makes pages executable (write or run, never both; the
   caches made coherent by the kernel), as the runtime does for native
   libraries (`user/rt/src/native.rs`).

## The design

### Where it runs

Only in a VM in user mode (`user/rt`, `target_arch = "arm"`): feature
`aot` of `ferrite-vm`. The VM in the kernel (`process.isolated` off), the
sim and `fr run` (x86) interpret as now. The compiler itself is plain
Rust in `ferrite-vm` (it writes bytes), so it builds and is unit tested
on the host; only running its output needs ARM (see Testing).

### Code shape (first version: a template compiler)

Per method, per instruction, a fixed ARM sequence, A32 encoding (simpler
than Thumb-2; Thumb-2 later for the i-cache). Registers pinned for the
whole method:

| ARM | holds |
|---|---|
| r4 | `Ctx`: the process's VM state the code reads (below) |
| r5 | the frame's registers (`regs.as_ptr() + base`): set on entry, a call, a return |
| r6 | the handle table's address |
| r7 | the arena's address |
| r8 | the budget left (counting builds only) |
| r0-r3, r12, lr, s0-s15 | scratch |

`Ctx` (`#[repr(C)]`, the VM's, its address given at entry): `regs`,
`regs_len`, `table`, `table_len`, `arena`, `rt` (the methods' entries),
`slots`, `frames` / `depth` / `max_frames`, the `Dispatch` cache, the
exit's reason and pc. The code holds no absolute address: everything
through `Ctx`, so it runs at any address (the framework's code mapped
anywhere, shared after `fork`).

`Vm::regs` grows on a call (`tc::grow`, `Vm::push_frame`'s `resize`):
with `aot` it is reserved to `max_regs` at `Vm::new` (256 KB of the
process's heap), so its address never changes and r5 stays right until
the frame changes. The handle table and the arena do move (a collection,
growing): r6 / r7 reloaded from `Ctx` after anything that may have moved
them (an exit, a call, a helper).

- `mov` / `const` / arithmetic / compares / branches: a few instructions
  on `[r5, #4*i]`. Shifts masked to 5 bits first (ARM's use 8). Floats in
  VFP (`vcvt.s32.f32` saturates and gives 0 for NaN: Rust's `as`);
  `frem` a helper.
- `div` / `rem`: the Cortex-A15 has `sdiv`, the A9 doesn't: a helper
  (the firmware's `divide.rs`) on the tablet, `sdiv` on the phone
  (`i32::MIN / -1` checked: the helper's). The code is for one CPU (in
  its key).
- `getf` / `putf` / `aget` / `aput` / `alen` / `bget` / `bput`: inline:
  handle below `table_len`, entry not free, slot below the object's
  slots, class checked where `step` checks it; any miss exits.
- `new` / `newarr`: a helper (`extern "C"`, the heap's `alloc`); `None`
  exits (`step` collects or grows, at the same instruction). r6 / r7
  reloaded after (the table may have grown).
- `call`: a direct call to a compiled method: the `Frame` pushed as
  `tc::call` does (depth and `max_regs` checked, else exit), arguments
  copied, the rest zeroed, then a jump to the callee's entry. A native
  callee, or one not compiled: exit (`step` / `tc` runs it).
  `call.virt` / `call.iface`: the same `Dispatch` lookup (a helper first,
  inlined later), then as `call`.
- `ret`: pop the frame, write `ret_to`, continue in the caller: its
  resume point for its pc (below), or exit `Done` at `Vm::depth`, or the
  caller isn't compiled: exit.
- Strings, `concat`, `is` / `as` / `cast`, `hash`, the run-time types'
  (`type`, `newt`, `view`, `typeof`, `ctx`, `ist`, `ast`, `castt`): a
  helper each, the `Vm` method `step` calls too (`class_test`,
  `hash_of`, `type_op`, `type_test`), so the two can't differ. Natives,
  `throw`: exit to `step` and resume after it.

### Entering and leaving

`Rt` gets `entry: *const u8` (null: not compiled) and a **resume table**:
dense, a `u32` offset in the code per byte of the method's bytecode (an
instruction's start: its code; inside an instruction: unused). Almost
every instruction can exit (`getf` on a null), and the interpreter may
hand over at any one, so a sparse table would hold nearly all of them
anyway and need a search. `Vm::run_to` asks, before
`tc::run`: is the top frame's method compiled? Then `aot::run`, which
enters at the frame's pc and comes back with `tc::Exit`'s reasons
(`Slow`, `Budget`, `Done`). After `step` (or a `catch` that moved the pc
to a handler) the loop enters again: so the interpreter only ever runs
single instructions between compiled stretches.

### Counting instructions

The lang tests compare instruction counts, and a non-`preempted` VM
yields at a budget (`slice_end`). A build that counts (the tests', the
sim's if it ever runs ARM) adds each basic block's length at the block's
start; an exit in the middle gives back what it didn't run (a constant
per exit site); a block that doesn't fit in the budget left exits to the
interpreter for it. So `steps` is exact. The board's runtime is
`preempted`: no counting code at all (a flag in the code's key), so no
`Vm::stop` check either: a compiled loop that never ends is the
kernel's to stop (its ANR, `fr stop`), as a native's is.

### Storage (the AOT part)

- **The framework's code** is compiled where its image is made
  (`Base::write`, `xxl/framework.img`, at install or first boot) and kept
  beside it (`xxl/framework.oat`, or a section of the image), under the
  image's key + the code's version + the CPU + the counting flag. The zygote maps it once
  before `ZYGOTE`; every app's process shares its pages (`Space::fork`,
  never written).
- **An app's code** at install (`apps.rs`, "install = verify + optimize",
  docs/plan.md phase 6) into `xxl/oat/<id>.oat`: its own methods and the
  base methods its process redoes; keyed by the app's module key, the
  framework image's key, the code's version (the compiler's: not the
  firmware's stamp, which changes with every build), the CPU. A key that
  doesn't match: compiled again (or interpreted until it is).
- **Format**: magic, version, keys, a checksum; per method its index, its
  code's offset and length, its resume table; the code. No relocations
  (position independent). The runtime gets it with its modules (`BOOT`),
  maps it `WRITE`, copies, `PROTECT`s it `EXEC`.

### Later: faster code

Because nothing moves under compiled code, these need no new GC support:

- Keep registers in ARM registers inside a block, then across a loop;
  write them back before every exit and call (where the interpreter or
  the collector may look).
- Calls by `bl` with the native return address in the `Frame` (no resume
  lookup on `ret`); a per-site inline cache for `call.virt` /
  `call.iface`.
- Bounds checks of a loop's index hoisted (`for i < a.Length`).
- Helpers for the hot intrinsics (string length / char, `StringBuilder`,
  the views' `Record` calls) instead of exits.
- Thumb-2.

## Steps

0. **Measure first.** Done on the phone (2026-12-06): "What it is for"
   above.
1. **Assembler** (`crates/vm/src/aot/asm.rs`): A32 + VFP encodings the
   compiler uses, labels and fixups; constants by `movw` / `movt` (no
   literal pool). Unit tests against
   encodings from `arm-none-eabi-as` (in the tests as bytes). Host only.
2. **Code memory** (`aot::CodeMem`, the host's): memory to write, then
   made executable. `user/rt`: `MAP` + `PROTECT EXEC`.
3. **The template compiler** (`crates/vm/src/aot/compile.rs`): every
   opcode, `Ctx`, exits, resume tables; a method that can't be compiled
   stays interpreted (an opcode it doesn't know: an exit, never an
   error). `fr dis --aot <package>` writes the code for `llvm-objdump`
   (on the host: compiling needs no ARM).
4. **The VM's side**: `Rt::entry` and the resume table, `aot::run` in
   `run_to`, the helpers (`alloc`, `Dispatch`, division, `frem`),
   `Vm::new` compiling every method when the host gives a `CodeMem`
   (the JIT-at-load form: no files yet, enough to measure).
5. **Tests on ARM**: the lang tests built for
   `armv7-unknown-linux-gnueabihf`, run by `qemu-arm` in WSL
   (`tools/qemu-lang.sh`): each program compiled too, compared (output,
   fault place, instruction count, heap); a test
   per exit kind (null, bounds, zero divisor, overflow, collection in
   `new`, exceptions caught in a compiled method and thrown through
   one, `Vm::invoke` from a native into compiled code).
6. **On the board**: `user/rt` with `aot`, the zygote compiling the
   framework once before `ZYGOTE`, apps at start; a setting to switch it
   (`vm.aot`, `POST /api/aot?on=0|1`, as the GPU's), measured against
   step 0. The phone and the tablet (`sdiv` or not).
7. **AOT** (only if compiling at start costs too much, measured in
   step 6; else the JIT-at-load form stays, perhaps only for the
   methods that run hot): the framework's code with its image, the
   apps' at install, the keys, `PackageManager`'s uninstall removing
   it; the zygote maps, no compiling at start.
8. **Tools**: the sampler names compiled code (`GET /api/aot` the
   methods' ranges; `tools/samples.py` reads it), the fault log a
   compiled method's name.
9. **Faster code** (above), each measured on the board, each kept only
   if it pays.

## Rules (in CLAUDE.md too)

- Compiled code does only what `step` does on its happy path; every
  fault and uncommon case exits to `step`. The lang tests compare it with
  the interpreter: keep them passing under `qemu-arm`
  (`tools/qemu-lang.sh`).
- A new opcode: the compiler too (or an exit for it: it still runs).
- Compiled code holds no heap address across anything that may move or
  grow the heap; handles only.
- A change to what the compiler makes: the code's version goes up (old
  files are compiled again).

## Open

- Code size: the framework is 1445 methods (`fr lib`: 180 KB of module);
  a template compiler's code is some 4-8× the bytecode. Measure; compile
  only what runs (Android's profiles) if it is too much.
- Compile time at the framework's install and an app's: measure; a
  thread of its own if it is long.
- The VM in the kernel (`process.isolated` off): stays interpreted.
- `prof`: compiled code isn't profiled per opcode (`prof` turns it off).

## Progress

- 2026-12-06: step 0 (the phone, above); step 1, the assembler
  (`aot::asm`): data processing with every operand form, `mul` / `mls` /
  `sdiv`, `movw` / `movt` (`mov32`), word / byte / halfword / signed
  loads and stores, `push` / `pop`, `b` / `bl` to labels, `bx` / `blx`,
  the single-precision VFP the opcodes need; 54 encodings checked
  against GNU as'.
- 2026-12-06: steps 2-5, the first slice, on the phone. `aot::compile`:
  the template compiler for the opcodes without calls, strings or
  allocations (ints, floats, compares and branches, `getf` / `putf`,
  `alen` / `aget` / `aput`), `ret` / `ret.void` / `frem` / a division
  without `sdiv` leaving for `step` every time; the stub
  (`compile::stub`), `Ctx`, exits out of line, a dense resume table.
  Which methods: those it takes whole, with a loop (`aot::loops`); a
  call into one leaves `tc` for `step` (`COMPILED`, a bit of
  `Rt::flags`), so `run_to` runs it compiled; a method of calls stays
  `tc`'s, never slower than before. `Vm::compile` (feature `aot`, ARM):
  all of it with the stub in one piece of `CodeMem`, before the
  program starts; `aot::run` in `run_to` before `tc::run`. The runtime
  (`user/rt`): `code.rs`, pages from `CODE_START` (the libraries' last
  16 MiB), mapped, written, `PROTECT`ed `EXEC`; asked by the setting
  `vm.aot` (on by default since 2026-12-06, both boards, after the phone
  and the tablet ran with it; `POST /api/setting?key=vm.aot&value=off`,
  the processes started after). Tests: the lang tests' every program
  compiled too under `qemu-arm` (counting: the same instruction counts,
  in slices of 37 as well), `loops_run_compiled` (faults thrown out of
  compiled code and caught in it, shifts past 31, `i32::MIN / -1`,
  NaNs, saturating `f2i`), run by `tools/qemu-lang.sh` in WSL.
  Measured on the phone (1100 MHz): plasma's VM fill 48-56 ms a frame
  -> 12.4 ms (4x; the app at 60 frames a second), 12 methods, 8 KB of
  code, compiled in 1.9 ms; a system app's 11 framework methods, 7 KB,
  2-7 ms at its start. The bench unchanged (its loops call): calls are
  next, then `new`, strings.
- 2026-12-06: calls and returns in compiled code. `call` (direct;
  `call.virt` / `call.iface` through `tc::lookup`, the `Dispatch` cache,
  a helper the code calls) pushes the callee's `Frame` into
  `Vm::frames` in place and jumps to its code (`Ctx`: the frames, the
  registers, the methods' entries, resume tables and register counts);
  no code, a native, too deep, `regs` too short: `step`. `ret` pops it
  and goes on in the caller's code at its pc (none: `AGAIN`, `run_to`
  asks again; at `Vm::depth`: `DONE`). Which methods: all it takes
  measured badly: ~900 a process, 476 KB of code, 133-333 ms at start,
  and every small method called from `tc` crossing over (the bench's
  `frame` 127 -> 899 ns). Now the loops and what they call directly,
  transitively (~58 a process), each compiled when it first runs
  (`compile_now`; the runtime's `CodeMem` appends, the last page
  writable meanwhile); `tc`'s hot path as before (a call into compiled
  code leaves for `step`; a return to a compiled caller goes on in
  `tc`). The bench and plasma as before: the bench's loops are in a
  `Main` that allocates and builds strings, not taken yet; that is
  next (`new` by a helper, strings leaving outside loops).
- 2026-12-06: every opcode has a way (`compile::kind`): the code's own;
  a helper's (`Ctx::op`, `aot::helper`: `new`, `newarr`, strings, byte
  arrays, by the VM's functions `tc`'s handlers call; the heap's places
  loaded again after); `step`'s every time as `tc` leaves it (casts,
  `throw`, `sconst`, `frem`). Which methods: the loops, as they first
  run (`COMPILED`: `tc` hands over there only), and what compiled code
  calls, as it first calls it (`Ctx::compile`, `compile_for`: a callee
  without code compiled then, its pages written while no compiled code
  runs). Measured on the phone (1100 MHz), the bench 1.16 s -> 0.61 s:
  `loop` 25.6 -> 7.7 ns, `arith` 38.4 -> 13.8, `field` 43.4 -> 14.4,
  `frame` 126.9 -> 49.5, `array` 69.8 -> 20.5, `new` 151.7 -> 112.7,
  `virtual` 115.6 -> 105.7 (the lookup a helper's call: next, inline),
  `string+` as before (the VM's). plasma's fill 13 ms (the same code);
  the process compiles 37 methods, 100 KB, its views' layout and
  drawing among them. The system apps (~115 loops a process) start and
  run with it.
- 2026-12-06: what the code knows kept in registers (`compile.rs`'s
  `POOL`, `Fact`): r6-r8, r10, r11, lr hold frame registers' values
  (written through: the frame stays the truth, nothing written back on
  an exit) and objects' blocks once checked (a handle checked once, an
  array's class once: an `aget` after the first is its bounds and its
  load), from a branch's target on until a call, a helper's or
  `step`'s (the heap may move there). The table, the arena and the
  table's length are read from `Ctx` by a check, no longer pinned.
  Every resume has a way in (`pad`) that loads what the code holds
  there, checking a block again (no longer one: `step` does the
  instruction). On the phone: plasma's VM fill 13 ms -> 4.85 ms a frame
  (the native's 1 ms); the bench's `arith` 13.8 -> 2.5 ns, `field`
  14.4 -> 9.8, `array` 20.5 -> 12.0, `branch` 4.8 -> 0.3. The code
  grows by the ways in: plasma's 100 KB -> 183 KB.
- 2026-12-06: what the code holds kept across branches: at a branch's
  target it assumes what the way there from furthest down held (a
  loop's back edge, or the body's end falling into its test), the
  method compiled again (at most `ROUNDS`) with what each round saw; a
  way that holds it otherwise goes through a `fixup` (blocks moved,
  values loaded, a block not held checked). A register to give up is
  the one needed the furthest on (`next_use`, following branches: dead
  ones first), a block's worth a dozen loads; each frame register has a
  home register (two ways agree more often); r9 joins the pool where it
  isn't the budget. On the phone the bench's `loop` 7.4 -> 2.3 ns,
  `arith` 2.5 -> 2.3, `field` 9.8 -> 5.3, `array` 12.0 -> 4.1; plasma's
  inner loop checks no array (its three in registers round the loop),
  its fill 4.27 ms a frame (~115 cycles a pixel, ~106 instructions):
  what is left is every value written through (~30 stores an iteration)
  and floats moved between VFP and core registers.
- 2026-12-06: values written back only where the frame is read
  (`State::dirty`): a value made stays in its register until it is given
  up (stored then), an exit to `step` (each exit writes back what is
  behind where the code leaves: `Compiler::exit`, `behind`), a helper's
  or a call (`flush`), a fixup whose target doesn't keep it; a return's
  value from its register (the frame is popped). The lang tests run each
  program compiled without counting too (`Vm::uncounted`, as the
  phone's preempted build: r9 in the pool), which caught a fixup leaving
  for `step` without writing back what it kept. On the phone plasma's
  fill 4.27 -> 3.56 ms a frame (measured with the screen awake: asleep,
  the CPU runs at 200-600 MHz).
- 2026-12-06: floats held in VFP registers (`Fact::Float`, slots after
  `POOL`: s2-s15, caller-saved, nothing held across what calls out): a
  float op reads and makes them there, `fdef` dirty as a core value; an
  int read of one moves it (`get`), a float read of a core value too
  (`fget`); `fneg` a `vneg`. The core pool keeps the ints and blocks.
  On the phone plasma's fill 3.56 -> 2.31 ms a frame (the native's
  1 ms).
- 2026-12-06: calls. A frame pushed by compiled code keeps where its
  return goes on in it (`Frame::back`): a compiled `ret` jumps there with
  the value in r0 (the caller makes it its register's, `ret_to` not
  written), instead of finding the caller's resume entry through
  `ENTRIES` / `RESUMES` / its pc; a frame another pushes has 0, the way
  it was. A `call` names its callee's register count (`compile`'s
  `callee`): its registers zeroed by as many stores, no loop. Each
  `call.virt` / `call.iface` keeps the class it last saw, its target, the
  target's code and register count (four words a site, `sites`, beside
  the resume table): the same class, no `dispatch` call. On the phone
  (1M calls): a static call 53 -> 46 ns, an instance one 50, a virtual
  one 105 -> 90 (its cache hits: one miss in 100000 under qemu; what
  still costs it the 40 ns over an instance call isn't found yet: ten
  instructions more, the receiver's checked block and the cache's
  loads).
- 2026-12-06: the performance monitors (`examples/counters`). The
  phone's events don't count (SBOOT leaves non-invasive debug off:
  `DBGAUTHSTATUS` 0xaa); its cycle counter does: a static call 56
  cycles, an instance one 57, a virtual one 101-108. The tablet's A9
  counts, compiled: 76 / 79 / 95 cycles for 87 / 92 / 108 instructions,
  no branch mispredicted, no cache refill, no stall: there the virtual
  call costs its 16 instructions more and nothing else.
- 2026-12-06: the A15's 45 cycles found by taking the virtual call's
  parts away one at a time (a firmware's experiment bits, cycles each):
  the loop that zeroed the callee's registers past its arguments (one
  turn there) cost 40, the receiver's check 9; alignment and where the
  cache's loads were, nothing. Now the callee zeroes its own (`called`:
  the code's start, its way in for a compiled call: stores, it knows how
  many), the caller only writes the arguments. That way in also loads
  what pc 0 assumes when it is a loop's head (`while (true)` with no
  local before it): entering there with nothing held read whatever the
  registers had (a lang test now). On the phone a virtual call 107 -> 65
  cycles (90 -> 53 ns), an instance one 57.
- 2026-12-06: a call's fixed cost, its loads. A frame ends where the
  next starts and every frame of a method has its register count
  (`end = base + regs`), so the caller finds the callee's registers as
  `r5 + 4 * its own` and the continuation its own again as `r5 - 4 *
  its own` (no `REGS`, no base read: a compiled `ret` only jumps), and
  `ret_to` is the callee's base less its own plus `dst`; the frame's
  five words in one `stm`; a static callee compiled already when the
  caller is has its address in the code (no `ENTRIES` read nor check).
  Phone, cycles a call: static 56.7 -> 37, instance 57 -> 40, virtual
  65 -> 43 (bench: `frame` 46 -> 29 ns, `virtual` 53 -> 30).
- 2026-12-07: a method whose loop sits inside an `if` (`List.Add`'s
  growth, written in place) ran in `step`, every instruction from the
  join on, at every call: the code at the join assumed the block of a
  register the loop had read (r5, `items`) that the common way in never
  wrote, so its fix-up's check failed, and so did every resume's after
  it. A join now keeps only the blocks the code there uses (`scan`):
  phone 1850 -> 82 ns a call (`examples/genbench`, lang test
  `compiled_calls_stay_compiled`). A method that fails to compile (no
  room) isn't tried again at every call (`State::failed`). `is` / `as` /
  `cast`, `hash` and the types' instructions became helpers: phone `is`
  177 -> 54 ns, a `Dictionary<int, int>` lookup 1143 -> 205 ns. Lang test
  `every_method_compiles`: the framework's methods, as linked, all
  compile.
- 2026-12-07: the language's threads (docs/threads.md, step 7). Code
  that doesn't count reads `Ctx::switch` at a loop's head and a method's
  start (`ldr`, `cmp`, `bne` to a `BUDGET` exit): the host's word that
  another thread's turn has come (`threads::request_switch` writes it
  there as well as `SWITCH`, `tc`'s). The tablet's bench: the empty loop
  2.0 -> 3.7 ns, the rest within noise.
- 2026-12-08: two costs `examples/worker` showed (docs/threads.md).
  `tc` returning from an interpreted callee into a compiled caller went
  on with the caller itself, interpreted, up to its budget (2^20
  instructions): a loop calling a callback that isn't compiled (one
  that calls an intrinsic: `Isolate.SendToParent`) ran interpreted after
  the first call. `tc`'s return now leaves (`Exit::Again`) and `run_to`
  enters the caller's code, as after `step`'s return. On the phone the
  primes below 300 000 with a progress callback 30 times: on an isolate
  1296 -> 164 ms, on the looper 770 -> 149 ms. And without `sdiv` (the
  tablet's A9) a division was an exit to `step` each time and back in by
  the way in, slower than `tc` interpreting it; it is now the helper's
  (`Compiler::kind`: `Kind::Helper` there, `aot::helper` divides; by 0
  still `step`'s). The lang tests run each program compiled that way too
  (on ARM: `compile(.., false)`). The tablet: the primes below 300 000
  4.3 -> 1.54 s, `examples/isolates` alone 11.6 -> 4.1 s, two isolates
  6.4 -> 2.3 s.
