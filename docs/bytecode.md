# Bytecode and module format

Defined once in `crates/format` (`op.rs`, `module.rs`); the compiler writes
it, the VM reads it. This page explains; the code is the reference.

## Module (`.frx`)

Little-endian. Header `FRX\0`, version (15; 14 is still read, without
the permissions' reasons, and written for a module that has none; 13
without the methods' lines, and written for a module that has none; 12 without
run-time types; 11 too, without generics, and written for a module that
has none; 10 without consts,
written for a module that has neither, so a firmware before them reads
it; 9 too, without libraries), flags (bits 0-3: an app's
window, `window::NAMES`: 0 an app's, 1 the status bar; the others 0),
package id (string),
package version, entry class (an own class, `Program`, or `NONE` =
0xFFFFFFFF for a library), label (string or `NONE`), permission bits
(`permissions::NAMES`; a library: 0), (version 15) the reasons: a string
for each permission bit set, lowest first (why the app asks: the user is
shown it; the loader refuses a permission without one, or an empty one),
requires (count u16, each a package id string + minimum version). Then the tables:

- **strings:** names and string literals. Length u16 + UTF-8.
- **import classes:** full names of classes defined by modules loaded before.
- **import methods:** (class, name) of methods of imported classes.
- **field refs:** (class, name) of every field the code reads or writes.
- **instantiations** (version 12): a generic class (own or imported) and
  its type arguments, types (`List<int>`; inside a generic body
  `List<T>`, a `Param` among them). Local classes go on past the imports
  with these: any class operand, a field ref's or an import method's
  class, a superclass, an interface or a type's class may name one.
- **method instantiations** (version 12): a generic method (a local
  method: own, or an import naming it by its class and name) and its type
  arguments. Local methods go on past the imports with these.
- **types** (version 13): what `type` / `newt` name: a tuple flag u8
  (1: a generic method's arguments) and types (count u16, each a type).
- **classes:** full name, superclass (an earlier own class, an imported one,
  or `NONE`), flags (`INTERFACE`, `ABSTRACT`, `DELEGATE`), interfaces (implemented; an
  interface: extended), own fields (name, flags (`PRIVATE`, `EVENT`: the compiler's, only `+=` / `-=` from
  other classes), type), and (version 11) its consts (count u16, each:
  name, flags (`PRIVATE`), kind (`Int`, `Bool`, `Float`, `Str`, `Char`,
  `Byte`; another fails the read) and value u32: the word (a float's
  bits, a bool 0 / 1), a string's index). The compiler puts their values
  into the code of whoever uses them (docs/language.md, "Constants"); the
  loader drops them, so nothing in them reaches the VM. Then (version
  12) its type parameters: count u8, each flags (`param_flags::CLASS`:
  a reference type argument only; `OUT` / `IN`: an interface's or a
  delegate's covariant / contravariant parameter, `out T` / `in T`) and
  its bounds (types: for a compiler; the loader keeps the flags: `CLASS`
  for instantiations, `OUT` / `IN` for type tests). A class with any is
  generic.
- **methods:** class, name, flags (`STATIC`, `NATIVE`, `CTOR`, `PRIVATE`,
  `VIRTUAL` = has a vtable slot, `ABSTRACT` = no code),
  return type, parameter types (an instance method's first is the receiver),
  the declared parameters' names and defaults (count, each: name, a tag: 0
  no default, 1 a word (an int, char, bool or float's bits), 2 a string,
  3 null, and the value; for a compiler calling the method with named or
  left-out arguments: the loader drops them),
  register count, reference-register bitmap, code, handlers (count u16,
  each: start, end, target (code offsets, u16), class (u32, `NONE`: any),
  register (u8)): an exception thrown by an instruction in `start..end`
  that is a `class` goes into the register and the code goes on at
  `target`; the first that takes it, in order (the compiler puts inner
  `try`s' first). Then (version 12) its type parameters (as a class's: a
  generic method) and its param registers: count u8, each a register and
  the type parameter its kind is (`PARAM_METHOD` 0x80 set: the method's
  own). Then (version 14) its source: the file (a string, its name
  without folders; `NONE`: not said) and its lines (length u16 +
  bytes): where each line's code starts, pairs (code offset, line) in
  the order of their offsets, each the difference from the one before
  (the first's from (0, 0)), the offset's unsigned, the line's signed
  (zigzag), both LEB128 (`module::lines`). An instruction's line is the
  last pair's at or before it. The compiler writes a pair where a
  statement, a loop's condition or step, a field's initializer or a
  method's start changes the line; the loader keeps them (the file a
  literal, `MethodDef::source`; the base's image too), only for stack
  traces (`Exception.StackTrace`, docs/language.md): nothing checks or
  runs by them, so bad ones give a wrong line, never a fault. A
  constructor is named `.ctor`.
- **resources:** the package's files under `res/` (images and the like):
  name (its path there, `/`-separated; length u16 + UTF-8), data (length
  u32 + bytes), as they are.
- **libraries:** its native libraries (`lib/*.so`, ARM ELF shared objects,
  docs/plan.md "Native libraries"), the same way: name (the file's), data.
  The runtime in user mode loads them and binds its classes' `extern`
  methods to their symbols; a host without one refuses the package.

A type is a kind, for `Ref` a class, and array dimensions (`int[][]` = Int,
2). Kinds: `Void` 0, `Int` 1, `Bool` 2, `Float` 3, `Ref` 4, `Str` 5, `Char` 6 (a code point), `Byte` 7 (0..=255; an array of them is packed). Types
carry the class so a compiler can read a library module as its declarations
(no header files). `Param` 8 (version 12) is a type parameter: its index in
`class`, `PARAM_METHOD` set for a method's own (`T[]`: `Param`, 1).

Local indices: class `i` is own class `i` below the own count, else import
`i - own`, then instantiation `i - own - imports`; methods the same (method
instantiations past the imports); a field operand indexes the field refs.

## Execution model

Register-based (Dalvik-like). A frame is a window of the VM's register file:
the parameters are its first registers, the rest start zeroed. A call
names its argument registers one by one (any of the caller's) and a
destination: the callee's `ret` writes its value there (no separate
"result" instruction). A method has at most 255 registers (255 is `NO_REG`,
"no destination"). Registers are
32-bit words; each has one kind for the whole method (the compiler keeps
primitive and reference registers apart), so the method's GC map is a single
bitmap. References are handles into the heap's table (0 = null). A float
is its f32 bits in a word.

Besides class instances the heap holds built-in objects with reserved class
ids: arrays of primitives / of references (one word per element; the slot
count is the length; the collector traces every slot of a reference array),
byte arrays (slot 0 = the length, then the bytes packed four per word,
little-endian; nothing to trace) and strings (slot 0 = byte length, slot 1 = length in chars (code points),
then the UTF-8 bytes packed four per word, little-endian; `sat` on an
ASCII string reads the byte directly, otherwise it decodes). A string literal is allocated on first use and kept
(one shared, immutable instance).

## Instructions

An opcode byte, then operands: registers one byte (≤ 256 per method), class /
field / method indices and branch targets two bytes (targets are absolute
code offsets), immediates four.

| op | operands | meaning |
|---|---|---|
| `nop` 00 | | |
| `mov` 01 | a b | a = b |
| `const` 02 | a imm32 | a = imm |
| `ret` 04 / `ret.void` 05 | a / – | return |
| `jmp` 06 / `jz` 07 / `jnz` 08 | target / a target | jump (if a == 0 / != 0) |
| `throw` 09 | a | throw exception a (null: a `NullReferenceException`): the frame's first handler that covers it and takes its class, else the caller's (at its call), ...; none: the program ends (`Fault::Thrown`). The VM throws its own faults the same way, as the framework's classes (`NullReference`, `DivideByZero`, `InvalidCast`, `IndexOutOfRange`, `NegativeSize` as `OverflowException`, `Format`), when the framework has them; a stack overflow, running out of memory, a bad access aren't exceptions |
| `suspend` 0A | a, target | a = a new `Ferrite.Continuation` holding a copy of the frame's registers as they are now (references in its `refs`, the rest in its `words`; the method and `target` the VM's, by the object's handle), to go on at `target`; the frame itself goes on at the next instruction. An `async` method's `await` (Dart's suspend): the continuation given to the awaited task, the method's own task returned. `Continuation.Resume` makes it a microtask: frame 0 of the looper's thread, its method at `target`, each register from its kind's array (whatever is there is only a word of that kind), once. `a` holds a reference (checked at load); a method with it is never inlined, compiled code exits to `step` for it |
| `add`…`ushr` 10–1A | a b c | int a = b op c (wrapping; `div` / `rem` by 0 fault; shifts use 5 bits) |
| `neg` 1B, `not` 1C, `inv` 1D | a b | a = -b / (b == 0) / ~b |
| `eq`…`ge` 20–25 | a b c | a = (b op c) as 0 / 1 (`eq` / `ne` also compare handles) |
| `jeq`…`jge` 26–2B | a b target | jump if (a op b) (ints; `jeq` / `jne` also compare handles) |
| `new` 30 | a class | a = a new instance, fields zeroed (the constructor is a separate `call`) |
| `getf` 31 / `putf` 32 | a b field | a = b.field / b.field = a (null b faults) |
| `is` 33 | a b class | a = (b is an instance of class / implements the interface) as 0 / 1; null is not |
| `as` 34 | a b class | a = b if it is one, else null |
| `cast` 35 | a b class | a = b if it is one or null, else an `InvalidCast` fault |
| `call` 38 | method dst argc r… | call `method` with the argc registers listed as arguments (5 + argc bytes); an instance method's receiver is the first (null faults); its result goes to dst on return (FF: nowhere); natives go to the host |
| `call.virt` 39 | method dst argc r… | as `call`, the receiver's class's vtable entry at `method`'s slot |
| `call.iface` 3A | method dst argc r… | as `call`, the receiver's class's implementation of interface method `method` (its itable, sorted, binary search); also of a generic virtual method's instantiation (the loader writes `call.virt` of one as this: each class's implementation of it is in its itable, no vtable slot) |
| `fadd`…`frem` 40–44 | a b c | float a = b op c (IEEE; no fault) |
| `fneg` 45 | a b | a = -b |
| `feq`…`fge` 46–4B | a b c | a = (b op c) as 0 / 1 (false with a NaN, but `fne`) |
| `i2f` 4C / `f2i` 4D | a b | a = (float)b / (int)b (toward zero, saturating, NaN = 0) |
| `hash` 4E | a b imm8 | a = b's hash code by imm (`op::hash`): 0 the word itself (an int, bool, char, byte), 1 a float's bits (-0 as 0), 2 a string's content's (FNV-1a over its UTF-8; null 0), 3 the handle (identity); another imm doesn't load |
| `newarr` 50 | a b imm8 | a = a new array of b elements (b < 0 faults); imm 0 = words (zero), 1 = references (null), 2 = bytes (zero, packed); another imm doesn't load |
| `alen` 51 | a b | a = b.Length |
| `aget` 52 / `aput` 53 | a b c | a = b[c] / b[c] = a of a word or reference array (null b, c outside faults; a byte array is `BadAccess`) |
| `bget` 5E / `bput` 5F | a b c | a = b[c] (0..=255) / b[c] = a's low 8 bits, of a byte array (null b, c outside faults; another array is `BadAccess`) |
| `sconst` 54 | a string | a = the literal (the loader rewrites the module string index to a program literal) |
| `scat` 55 | a b c | a = b + c (null = "") |
| `seq` 56 | a b c | a = (b == c) by content (null equals only null) |
| `slen` 57 / `sat` 58 | a b / a b c | a = b.Length / a = b[c] (chars: code points) |
| `i2s` 59, `f2s` 5A, `b2s` 5B, `c2s` 5C | a b | a = the text of int / float / bool / char b |
| `concat` 5D | a n (kind r)… | a = the texts of the n parts joined in one new string (3 + 2n bytes); kind 0 string (null = ""), 1 int, 2 char, 3 bool, 4 float (`op::cat`). The compiler makes one per `+` chain's string part (up to 33 parts, a longer chain joins in steps) |
| `addi` 60, `muli` 61, `divi` 62, `remi` 63, `andi` 64, `ori` 65, `xori` 66, `shli` 67, `shri` 68, `ushri` 69 | a b imm16 | int a = b op imm (signed 16-bit; as `add`…`ushr`; `divi` / `remi` by 0 don't load) |
| `jeqi`…`jgei` 6A–6F | a imm16 target | jump if (a op imm) (`jeqi` / `jnei` with 0 also test a handle for null) |

Placeholders (version 12), only in a generic body, never past the
loader: it writes each instantiation's instruction in their place, of the
same length, by the shape of a type parameter (docs/generics.md,
"Shapes") — the imm's (a type parameter, as a param register's), else
that of the register named (its param register's):

| op | operands | becomes |
|---|---|---|
| `newarr.p` 70 | a b p | `newarr a b` of words, references (`Ref`, `Str`) or bytes (`Byte`) |
| `aget.p` 71 / `aput.p` 72 | a b c | `aget` / `aput`, `bget` / `bput` for `Byte`; a's parameter |
| `eq.p` 73 | a b c | `eq` (handles, words), `feq` (`Float`), `seq` (`Str`); b's parameter |
| `hash.p` 74 | a b p | `hash a b` by the shape: words 0, `Float` 1, `Str` 2, `Ref` 3 |

Types at run time (version 13; docs/generics.md, "Types at run time"):
a type is a number of the VM's (0: none). Run by `step` only (no `tc`
handler, compiled code exits to it); the inliner leaves a method with
them alone.

| op | operands | meaning |
|---|---|---|
| `type` 78 | a b index16 | a = type `index` of the module's `types` (the loader's description), its type parameters those of context b (FF: none) |
| `newt` 79 | a b index16 | as `new` of the class of type `index` (a concrete class or instantiation), its hidden `<type>` field set to the type in context b |
| `view` 7A | a b class | a = type b as an instance of generic class `class` (through superclasses and interfaces), else 0 |
| `typeof` 7B | a b | a = the type of object b (its `<type>` field, else its class's; null 0) |
| `ctx` 7C | a b c | a = the context of class context b and method arguments c |
| `ist` 7D / `ast` 7E | a b c | a = (b is of type c) / b if it is, else null; null is of none |
| `castt` 7F | a b c | a = b if it is of type c, or null and c a reference type; else an `InvalidCast` fault |

The compiler uses the immediate forms when the right operand is a
constant that fits 16 bits (`x - k` is `addi -k`; a constant 0 divisor
stays `div` / `rem`, which fault at run time), compare-and-branch for an
int / char comparison or a reference against null in a condition, and
puts a loop's test after its body (entered by a jump to the test), so a
pass costs one branch.

## Linking (`crates/vm/src/link.rs`)

`Program::load` adds modules one at a time: the framework, other libraries,
then the app. For each: imported classes are found by full name, own classes
are laid out after their superclasses (slots continue the superclass's,
which may be in another module), imported methods are looked up by name
along the class chain, field refs become slots, and the code's operands are
rewritten to the program's global class / method indices and to slots, so
the interpreter never sees a module-local index. Natives are resolved by the
class's full name and the method name: first the VM's own (intrinsics: the
`string` / `char` methods and parsers of `lib/String.fr`, `Char.fr`,
`Numbers.fr`, each with a fixed signature the loader checks), then the
host's, which also names the permission a caller's process needs. A failed
load leaves the program as it was.

Each class gets a vtable: its superclass's, a `VIRTUAL` method of the same
name as an entry replacing it (an override, same parameter / return kinds),
others appended. Slots are assigned at load, so a library may add virtual
methods under a compiled app. Its itable maps every method of every
interface it implements (directly, via its superclass or via extended
interfaces) to the public instance method of that name, found in the vtable
or along the class chain. A concrete class with an abstract vtable entry or
an unimplemented interface method fails the load (`Unimplemented`).

### Generics (`crates/vm/src/generic.rs`)

docs/generics.md. A generic class's methods and a generic method are
templates: kept as the module had them, with its names (`Syms`) resolved
as far as they go without the type arguments (an own or imported class,
a method, a slot), the rest kept by name: an instantiation, a member of
one. When a module names an instantiation, the loader makes it for the
shapes of its arguments, once per program (a base's once for every
process on it): a class `List<int>` (`List<ref>` for every reference
type) laid out after its superclass, its fields' references by their
shapes, then its methods (and a generic method's `Max<int>`), each a
copy of its template with the operands resolved for those shapes (more
instantiations made as met), the placeholders written, its param
registers marked as references where their shape is `Ref` or `Str`.
Then the same checks, tables and inlining as any module's methods: the
interpreter sees no generics. A generic method isn't virtual; a native
method can't be generic, nor in a generic class. A failed load takes
its templates and instantiations back with the rest.

## Inlining (`crates/vm/src/inline.rs`)

After a module's methods are checked, its direct `call`s to small methods
(its own or a library's) are replaced by their bodies, as dex2oat does at
install: a body of at most 8 straight-line instructions (`mov`, `const`,
`sconst`, `getf`, `putf`, `new`, arithmetic, comparisons, conversions,
calls; a direct call inside to such a body is inlined too), its one
`ret` / `ret.void` last, no handlers, its parameters never written. So
accessors, constructors that store their arguments (and their base
constructors' calls), empty methods, constants and `a + b` cost no call.
The parameters become the call's argument registers, the result the
call's destination, other registers new ones of the caller (`regs` and
the reference bitmap grow). A call's null check on its receiver stays:
`jnei r, 0, +8; throw r` (a `NullReferenceException`, as the call's),
left out when the instruction before is the receiver's `new` or when the
first thing that touches the receiver faults on null anyway (a `getf` /
`putf` / call on it) with nothing seen before. Branch targets and
handlers are moved; the rewritten method is checked again (else it stays
as it was). Faults are reported at the module's offsets
(`Program::origin`; the call's for anything inlined), as `fr dis` shows
them.

Once the program is whole (`Vm::new`: no module loads after the app),
class hierarchy analysis (`Program::finish`): a `call.virt` that reaches
one method on every class that can be made (concrete, an instance of the
method's class: one override, or none) or a `call.iface` whose interface
method has one implementation among them becomes a `call` of that method
(the same length; the receiver's null check is the call's), and the
methods are inlined again (offsets kept through the first rewrite's).

The framework is linked once and shared by every process (`Base`): its
analysis is done against its own classes, and what each `call.virt` /
`call.iface` reached is kept, with what was inlined where. A process's
program (`Program::on`) adds its modules after it (the global indices go
on from the base's); at `finish` only the calls whose classes the app
extends are asked again, and the base methods where one now reaches
another method (or one where it reached none), and those they were
inlined into, are taken as loaded into the process's own copies and done
again. The result is the program a process of its own would have had:
the lang tests run each program both ways and compare.

## Load-time checks

Every instruction decodes, register operands are inside the frame, branch
targets are instruction starts, indices are in range, a call passes the
callee's parameter count (its argument and destination registers inside
the frame), `ret` matches the return kind, no placeholder (in a method
the loader didn't make of a template), code ends in
`ret` / `ret.void` / `jmp` / `throw`, a handler covers whole instructions
(`start < end`), goes to an instruction start, names a class (or none)
and a reference register, superclasses come first, imports and natives
resolve, `new` names a concrete class (`newt` too, its type's class),
`type` a type and `view` a generic class of the module, `call` targets a method with code,
`call.virt` a virtual one, `call.iface` an interface method; interfaces
have only abstract instance methods and no fields, `sconst` names a string
of the module. A dispatched call checks the target's parameter count; array
and string instructions check the object's class. Handles are checked on every use, so a bad module can fault but not
corrupt memory. A kind-checking verifier comes later.
