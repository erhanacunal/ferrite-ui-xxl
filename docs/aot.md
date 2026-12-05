# Compiling to ARM on the device (AOT) — plan

docs/plan.md, phase 7: "AOT to ARM". Not built. This page is the design
and the steps; progress goes at its end.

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
| r5 | the frame's registers (`regs.as_ptr() + base`) |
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
- Strings, `concat`, casts, natives, `throw`: exit to `step` and resume
  after it (first version); hot ones get helpers later.

### Entering and leaving

`Rt` gets `entry: *const u8` (null: not compiled) and a **resume table**:
for each instruction start where compiled code may be entered (the
method's start, after every instruction that can exit, after every call,
every handler target), the offset in the code. `Vm::run_to` asks, before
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
`preempted`: no counting code at all (a flag in the code's key).

### Storage (the AOT part)

- **The framework's code** is compiled where its image is made
  (`Base::write`, `xxl/framework.img`, at install or first boot) and kept
  beside it (`xxl/framework.oat`, or a section of the image), under the
  image's key + the CPU + the counting flag. The zygote maps it once
  before `ZYGOTE`; every app's process shares its pages (`Space::fork`,
  never written).
- **An app's code** at install (`apps.rs`, "install = verify + optimize",
  docs/plan.md phase 6) into `xxl/oat/<id>.oat`: its own methods and the
  base methods its process redoes; keyed by the app's module key, the
  framework image's key, the firmware's stamp, the CPU. A key that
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

0. **Measure first.** On the board at 1400 MHz: `examples/bench`; and
   `tools/samples.py` while real apps run (launcher scrolling, Settings'
   lists, `examples/list`, plasma's VM half). The interpreter's share of
   the time sets what can be won; written here with the targets.
1. **Assembler** (`crates/vm/src/aot/asm.rs`): A32 + VFPv3 encodings the
   compiler uses, labels and fixups, a literal pool. Unit tests against
   encodings from `llvm-mc` (in the tests as bytes). Host only.
2. **Code memory** (`aot::CodeMem`, the host's): memory to write, then
   made executable. `user/rt`: `MAP` + `PROTECT EXEC`. The Linux test
   runner (step 5): `mmap` / `mprotect` / `__clear_cache`.
3. **The template compiler** (`crates/vm/src/aot/compile.rs`): every
   opcode, `Ctx`, exits, resume tables; a method that can't be compiled
   stays interpreted (an opcode it doesn't know: an exit, never an
   error). `fr dis --aot <package>` writes the code for `llvm-objdump`
   (on the host: compiling needs no ARM).
4. **The VM's side**: `Rt::entry` and the resume table, `aot::run` in
   `run_to`, the helpers (`alloc`, `Dispatch`, division, `frem`),
   `Vm::new` compiling every method when the host gives a `CodeMem`
   (the JIT-at-load form: no files yet, enough to measure).
5. **Tests on ARM**: `ferrite-vm` and the lang tests built for
   `armv7-unknown-linux-gnueabihf`, run by `qemu-arm` in WSL: each
   program interpreted, threaded and compiled, compared (output, fault
   place, instruction count, heap) as the lang tests compare the first
   two. A test per exit kind (null, bounds, zero divisor, overflow,
   collection in `new`, exceptions caught in a compiled method and
   thrown through one, `Vm::invoke` from a native into compiled code).
6. **On the board**: `user/rt` with `aot`, the zygote compiling the
   framework once before `ZYGOTE`, apps at start; a setting to switch it
   (`vm.aot`, `POST /api/aot?on=0|1`, as the GPU's), measured against
   step 0. The phone and the tablet (`sdiv` or not).
7. **AOT**: the framework's code with its image, the apps' at install,
   the keys, `PackageManager`'s uninstall removing it; the zygote maps,
   no compiling at start. Boot time and storage measured.
8. **Tools**: the sampler names compiled code (`GET /api/aot` the
   methods' ranges; `tools/samples.py` reads it), the fault log a
   compiled method's name.
9. **Faster code** (above), each measured on the board, each kept only
   if it pays.

## Rules (into CLAUDE.md when step 4 lands)

- Compiled code does only what `step` does on its happy path; every
  fault and uncommon case exits to `step`. The lang tests compare it with
  the interpreter (step 5): keep them passing under `qemu-arm`.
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

(Nothing yet.)
