# CLAUDE.md — ferrite-ui-xxl

A redesign of ferrite-ui-xl that follows Android's architecture on bare metal
(Exynos 4412 tablet: 1 GiB, 4× Cortex-A9, Mali-400): a C#-like, class-only
language, a register-based VM with a precise GC, processes on several cores,
native views, display lists played on a render core. No compatibility with
ferrite-ui / ferrite-ui-xl. Plan and progress: `docs/plan.md`.

Working branch: `main`.

## Docs

- `docs/plan.md` — decisions, Android mapping, phases, progress.
- `docs/language.md` — the language: what is implemented, what is next.
- `docs/bytecode.md` — module format and instruction set.
- Reference implementation for the platform (BSP, HAL, display lists, GPU
  player, fonts, storage, net): `../ferrite-ui-xl` and its `docs/notes/`.

## Layout

- `crates/format` — module format + opcodes (`no_std`). The single
  definition: the compiler and the VM both use it, nothing is duplicated.
- `crates/vm` — loader / checks (`link.rs`), heap + GC (`heap.rs`),
  interpreter (`lib.rs`). `no_std` + alloc; must build for
  `armv7a-none-eabihf`.
- `crates/cc` — compiler (lexer, parser, `codegen.rs`, disassembler) and the
  `fr` command (`lib`, `build`, `run`, `dis`). Host only.
- `lib/*.fr` — the framework (namespace `Ferrite`), its own library module
  (`ferrite.framework`); apps import from it and the loader links them.
- `examples/` — programs.

## Commands

- Tests: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets` (keep it at zero warnings)
- VM for the board's target: `cargo build -p ferrite-vm --release --target armv7a-none-eabihf`
- Run a program: `cargo run -p ferrite-cc --bin fr -- run examples/hello/Program.fr`
  (`dis` disassembles, `dis --framework` the framework; `build -o x.frx` and
  `lib -o framework.frx` write modules)

## Rules

- No global state in the language: no `static` fields; `Program.Main()` is an
  instance method.
- A register has one kind (primitive or reference) for a whole method: the
  compiler reuses a freed register only for the same kind. The GC map relies
  on it.
- The VM must stay memory-safe on any module that passes `link.rs`: check
  operands at load, handles at use. Don't add an instruction without its
  load-time check.
- A new opcode or format field: `crates/format`, the VM (`link.rs`
  relocation and checks, the interpreter), the compiler, the disassembler,
  `docs/bytecode.md`. Module-local indices never reach the interpreter: the
  loader rewrites them.
- Natives are resolved by the class's full name (`Ferrite.Debug` + `Print`).
- A language change: `docs/language.md` and a test in `crates/cc/tests/lang.rs`.
- Toolchain is pinned in `rust-toolchain.toml` (same nightly as ferrite-ui-xl).
- Don't link GPL code into the firmware.
