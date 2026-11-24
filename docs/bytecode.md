# Bytecode and module format

Defined once in `crates/format` (`op.rs`, `module.rs`); the compiler writes
it, the VM reads it. This page explains; the code is the reference.

## Module (`.frx`)

Little-endian. Header `FRX\0`, version (1), flags, entry class (`Program`, or
`NONE` = 0xFFFFFFFF for a library). Then three tables:

- **strings:** names (classes, fields, methods). Length u16 + UTF-8.
- **classes:** name, superclass (an index lower than the class's own, or
  `NONE`), own fields (name, kind, class of a reference field). A field's slot
  = the superclass's slot count + its position.
- **methods:** class, name, flags (`STATIC`, `NATIVE`, `CTOR`), return kind,
  parameter kinds (an instance method's first is the receiver), register
  count, reference-register bitmap, code. A constructor is named `.ctor`.

Kinds: `Void` 0, `Int` 1, `Bool` 2, `Float` 3, `Ref` 4.

## Execution model

Register-based (Dalvik-like). A frame is a window of the VM's register file:
the parameters are its first registers, the rest start zeroed. Registers are
32-bit words; each has one kind for the whole method (the compiler keeps
primitive and reference registers apart), so the method's GC map is a single
bitmap. References are handles into the heap's table (0 = null).

## Instructions

An opcode byte, then operands: registers one byte (≤ 256 per method), class /
field-slot / method indices and branch targets two bytes (targets are
absolute code offsets), immediates four.

| op | operands | meaning |
|---|---|---|
| `nop` 00 | | |
| `mov` 01 | a b | a = b |
| `const` 02 | a imm32 | a = imm |
| `result` 03 | a | a = the last call's return value |
| `ret` 04 / `ret.void` 05 | a / – | return |
| `jmp` 06 / `jz` 07 / `jnz` 08 | target / a target | jump (if a == 0 / != 0) |
| `add`…`ushr` 10–1A | a b c | int a = b op c (wrapping; `div` / `rem` by 0 fault; shifts use 5 bits) |
| `neg` 1B, `not` 1C, `inv` 1D | a b | a = -b / (b == 0) / ~b |
| `eq`…`ge` 20–25 | a b c | a = (b op c) as 0 / 1 (`eq` / `ne` also compare handles) |
| `new` 30 | a class | a = a new instance, fields zeroed (the constructor is a separate `call`) |
| `getf` 31 / `putf` 32 | a b slot | a = b.slot / b.slot = a (null b faults) |
| `call` 38 | method first argc | call with arguments in registers first..; an instance method's receiver is the first (null faults); natives go to the host |

## Load-time checks (`crates/vm/src/link.rs`)

Every instruction decodes, register operands are inside the frame, branch
targets are instruction starts, indices are in range, a call passes the
callee's parameter count, `ret` matches the return kind, code ends in
`ret` / `ret.void` / `jmp`, superclasses come first, natives resolve. Handles
are checked on every use, so a bad module can fault but not corrupt memory.
A kind-checking verifier comes later.
