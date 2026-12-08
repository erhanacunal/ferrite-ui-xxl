# Generics — design

docs/language.md, §9. Steps 1 to 4 built (the loader; generic classes,
interfaces, methods and delegates in the compiler; `Ferrite.Collections`);
this page is the design and the steps; progress goes at its end.

## What it is for

The framework has no collections: every list is an array grown by hand
(`ViewGroup.children`, `Delegate.list`, `Json`'s stacks, `Recycler`'s
pools), and an app writes the same. With generics: `List<T>`,
`Dictionary<K, V>`, `Queue<T>`, `Func<A, R>` / `Action<T>` /
`Comparison<T>`, written once in the framework, checked by the compiler.

## C#'s generics, not C++'s templates

Both put a type where a parameter was; they differ in when the code is
checked and where it lives.

| | C++ template | C# generics (ours) |
|---|---|---|
| Checked | where it is used, after `T` is put in: whatever `T` has compiles, an error comes out of the library's insides | where it is declared, against its constraints: `T` has only what `where` gives it |
| Code | a copy in every unit that uses it; the source in a header | compiled once, in its module |
| At run time | gone | known where the design keeps it (below) |

Templates don't fit this system:

- **The framework is a module of its own, linked once and shared**
  (`Base`, its image, the zygote). A template's copies would be the
  apps': `List<View>` in every app, none of it in the base, its class
  hierarchy analysis and compiled code redone per process. A generic body
  is the framework's, loaded once.
- **A module is a compiler's declarations** (types carry the class; no
  header files). A template needs its source to be used; a generic needs
  its signature.
- **Errors where they belong.** A generic body that compiles is right for
  every `T` its constraints allow.

## The one rule that decides the rest

A register has one kind for a whole method (primitive or reference): the
GC map is one bitmap a method, and an object's references one bitmap a
class (`Class::ref_slots`). So one body can't serve `List<int>` and
`List<View>`: in one `T`'s register holds a handle the collector traces,
in the other a number it must not.

.NET's answer, ours: **one body shared by every reference type
argument; a body of its own for each primitive one**, made by the loader
from the one the module carries.

## Shapes

A type argument's *shape* is what the body's code depends on:

| shape | types | what differs |
|---|---|---|
| `Ref` | classes, interfaces, delegates, arrays | a traced register; `==` compares handles |
| `Str` | `string` | traced; `==` by content |
| `Int`, `Bool`, `Char` | | a word; `==` as ints |
| `Float` | | `==` IEEE's (`feq`) |
| `Byte` | | a `T[]` is packed (`bget` / `bput`) |

`Str` is apart from `Ref` so that `==` on a `T` is never decided at run
time: in every instantiation it is what `==` means for the argument's
type (as written outside generic code). An instantiation is a generic
class or method with a shape for each of its parameters:
`Dictionary<string, View>` is `Dictionary<Str, Ref>`, the same code as
`Dictionary<string, Button>`. At most 7^n of a definition with n
parameters, made only as modules ask for them, so in practice one to
three.

Kinds are finite, so the set is too: a body of `Foo<T>` that uses
`Foo<List<T>>` asks for `Foo<Ref>`, not for an endless chain (C++'s
polymorphic recursion problem doesn't arise).

## Reference arguments are erased

`List<string>` and `List<View>` are the same run-time class
(`List<Ref>`'s): the type argument of a reference shape isn't kept.

- The run time already erases array element types: a `View[]` and a
  `string[]` are both `ARRAY_REF` objects.
- No hidden argument (.NET's generic context) on every shared call, no
  dictionary of types per instantiation.
- The VM stays memory-safe whatever is stored: every handle is checked at
  use, a string or array instruction checks the object's class.

The code is shared, the type isn't lost: an object of a generic class
keeps its type in a hidden field, and generic code gets its type
arguments as hidden parameters (.NET's generic context, but only where a
test needs it: "Types at run time" below), so `x is List<string>`,
`(T)x`, `x is T` and `x as T` work. `is List<>` isn't C#; a check
against the generic definition is left out.

## Types at run time

A test against an instantiation or a type parameter (`x is Bag<View>`,
`o is T`, `(T)o`, `o as T`) needs what erasure took away. It is kept
apart from the code that runs: no object header, dispatch, collector,
`tc` handler or compiled code changes.

- **A type is a number** of the VM's (`types.rs`, `Types`, interned per
  VM; 0 none): a class, an instantiation (a generic class and argument
  types), a primitive, an array, a tuple (a generic method's arguments),
  a context (a generic method of a generic class: the class's
  instantiation and the method's tuple).
- **An object keeps its type** in a hidden `int` field, `<type>`, that
  the compiler declares on a generic class that isn't derived from one
  (a subclass inherits it, a plain one too: `class Words : Bag<string>`).
  Every `new` of such a class is `newt`, which sets it: the type
  resolved in the code's context (`new Bag<T>()` inside `Bag<T>`'s own
  code is `Bag<string>` in a `Bag<string>`). An object without the field
  (or with it unset) is of its class's type.
- **Generic code's context:** an instance method of a generic class
  reads it off `this` (`typeof`, then `view` as its own class: a
  subclass's object is the base's instantiation its parents name); a
  static method of a generic class takes it as a hidden last parameter
  (its class's instantiation); a generic method as a hidden last one
  (a tuple of its arguments), after the class's if both; `ctx` joins
  the two when a generic method of a generic class needs them. Hidden
  parameters are `int`s at the end, a library's dropped by the reader by
  that rule; a caller passes them (`type` of the instantiation or tuple,
  itself in the caller's context when it names a parameter).
- **A test** is `type` of the target, then `ist` / `ast` / `castt`: an
  instantiation's test views the object's type as the target's generic
  class (through superclasses and interfaces, their arguments put in,
  `view`; a plain class's parents kept by the loader when one is an
  instantiation, a generic class's worked out from its definition) and
  compares the two numbers; a class's is `is`'s; `castt` lets null
  through only to a reference type.
- **Arrays don't keep their element type** (`View[]` and `string[]` are
  one class): `x is T[]` / `x is Bag<int>[]` test for any array.
- `as T` needs `where T : class` (null must be a `T`).
- What it costs: a word in a generic class's objects, a hidden argument
  on a call to a static method of a generic class or to a generic method,
  and the tests themselves through `step` (they're rare); `new` of a
  generic class is `newt` (`step`'s, so not inlined or compiled).
  Nothing for code that doesn't use them.

## The language

```csharp
public class Box<T> {
    private T value;
    public Box(T value) { this.value = value; }
    public T Get() { return value; }
}

public class List<T> {
    private T[] items = new T[4];
    private int count;
    public int Count { get { return count; } }
    public T this[int i] { ... }            // when indexers come; Get(i) till then
    public void Add(T item) { ... }
    public int IndexOf(T item) {            // == on T: the argument type's
        for (int i = 0; i < count; i++) {
            if (items[i] == item) return i;
        }
        return -1;
    }
    public void Sort(Comparison<T> compare) { ... }
}

public delegate int Comparison<T>(T a, T b);
public delegate R Func<A, R>(A a);

T Max<T>(T a, T b, Comparison<T> compare) {
    return compare(a, b) >= 0 ? a : b;
}

var names = new List<string>();
names.Add("a");
int m = Max(3, 7, (a, b) => a - b);        // T inferred: int
```

- **Generic classes, interfaces, delegates; generic methods** (static or
  instance; `virtual` / `abstract` / interface members too since
  2026-12-08: not a vtable entry per instantiation, the receiver's
  itable, Progress).
- **Constraints:** `where T : class` (reference shapes only: `T` may be
  `null`, `== null`), `where T : SomeClass, IFoo` (their members on a
  `T`; implies `class`: primitives implement nothing). No `new()` (a
  shared body can't know what to make; a `Func<T>` instead).
- **On an unconstrained `T`:** assign, pass, return, store in fields and
  `T[]`, `==` / `!=` (as above), `default(T)` (the zero word: 0, false,
  0.0, null in every shape), `GetHashCode()` (below). Not: arithmetic,
  `< >`, `$"{t}"`, `null` (needs `class`), member calls.
- **Inference** of a generic method's arguments from its call's
  arguments (lambdas last: their parameters' types from what the others
  fixed), else written: `Max<int>(a, b, c)`.
- **Invariant**: a `List<Button>` is not a `List<View>`; an interface's
  or a delegate's `out` / `in` parameters are variant (since 2026-12-08,
  Progress).
- **Inheritance:** `class Names : List<string>`, `class Sorted<T> :
  List<T>`, `class IntCompare : IComparer<int>`.
- **Names:** a generic and a plain class may not share a name in a
  namespace (`Ferrite.Stack` is a view): the collections go in
  `Ferrite.Collections`.

### Hash codes

`Dictionary<K, V>` needs a key's hash. `x.GetHashCode()` on any type:
an `int`, `char`, `bool`, `byte` its value; a `float` its bits (`-0` as
`0`); a `string` its content's (FNV-1a over the UTF-8, not kept); any
other reference its handle (stable while the object lives; `==` on them
is identity, so it agrees). One new instruction, `hash a b imm8` (imm:
the shape), so a body asks for it by shape.

## The module format (version 13)

Version 11 still read; 13 written only for a module that has generics
(12, without run-time types, still read).

- **Classes and methods:** their type parameters: count, and each one's
  constraints (flags: `CLASS`; a class / interfaces, as types).
- **Types:** a new kind `Param` (8): `class` is the parameter's index,
  bit 15 set for a method's own; an instantiated class (`List<int>`,
  `List<T>` inside another generic) a `Ref` whose `class` names an entry
  of a new table:
- **Instantiations:** a generic class (own or imported) and its
  arguments (types, which may be `Param`s).
- **Code operands** that name a class (`new`, `is`, `cast`, ...), a field
  or a method may name an instantiation (field refs and import methods
  gain an instantiation as their class; a method ref its method type
  arguments).
- **Registers:** besides `ref_regs` (known references), `param_regs`:
  (register, parameter) for each register whose kind is a parameter's.
  The loader builds the bitmap per shape.
- **Types** (version 13): what `type` and `newt` name, each a list of
  types and whether it is a tuple (a generic method's arguments); a
  `newt`'s one type is its object's class or instantiation.
- **Placeholder instructions**, only in generic bodies, never past the
  loader (like module-local indices): `newarr.p a b p` (`T[]`: words,
  references or bytes), `aget.p` / `aput.p` (`aget` / `bget`), `eq.p` /
  `ne.p` / `jeq.p` / `jne.p` (`eq` / `feq` / `seq` / handles), `hash.p`.
  `p` names a parameter; the loader writes the concrete instruction
  (same length or padded with `nop`) per instantiation.

## The loader

- Keeps every generic definition as loaded (`Program::generics`: its
  module-local operands resolved as far as they go without the
  arguments), in the base too, so an app's `List<int>` is made from the
  framework's body in the process's own table entries (`Table`: the
  base's, then its own), `List<Ref>` once in the base if the framework
  uses it.
- An instantiation is made when a module names it: a class (its layout,
  `ref_slots` from its fields' shapes, its vtable / itable from its
  methods' instantiations), its methods' copies with the placeholders
  written and the `param_regs` folded into `ref_regs`; then the usual
  checks (`link.rs`), inlining, class hierarchy analysis. A
  name for faults and `fr dis`: `Ferrite.Collections.List<int>`, `<ref>`
  for a reference shape.
- From there on an instantiated method is a method like any other:
  the interpreter, `tc`, the inliner and the AOT compiler see no
  generics.
- The base image (`image.rs`) writes the definitions and the base's
  instantiations.
- No natives in generic classes (resolved by name; a native has one
  signature).

## The compiler

- `Ty::Param(i)` and `Ty::Inst(usize)` (an index into
  `Gen::insts`: a class and its arguments, interned as `Gen::arrays`
  are); a member's type through the receiver's arguments
  (substitution); assignability invariant.
- Parsing: type arguments in a type (`List<int> x`, `new List<int>()`,
  `: List<T>`) are unambiguous; in an expression (`Max<int>(a, b)`) C#'s
  rule: `<` starts a type argument list if it parses as one and the token
  after `>` is `(`, `)`, `]`, `;`, `,`, `.`, ... . The lexer's `>>` /
  `>>>` split where a type argument list closes.
- A generic body is checked once, against the constraints; the code
  uses the placeholders where an instruction depends on a shape.
- Library modules read as declarations as now, with their type
  parameters.

## Nullable value types (after)

C#'s `int?` is the generic struct `Nullable<int>` and the compiler's
lifting. We have no structs, and a `Nullable<T>` class would allocate
for every `int?`. So `int?` is the compiler's: two registers (the value,
a `bool` that it is there), two slots in a field, `?.` / `??` / `== null`
on them; `T?` in a generic body the same for a primitive shape, a
reference's null for a reference shape (the loader's choice per shape).
A design of its own once generics are in.

## Steps

1. **Format and loader:** version 12, `Param`, instantiations, the
   placeholders, `hash`; `link.rs` making instantiations, the base's
   definitions kept and its image; tests on hand-written modules (the
   loader's checks on a bad one).
2. **Compiler, classes:** generic classes and interfaces, their
   members, constraints, `default(T)`, `==` on `T`; lang tests (both
   ways, `qemu-lang.sh`).
3. **Compiler, methods and delegates:** generic methods, inference,
   generic delegates with lambdas.
4. **The framework:** `Ferrite.Collections` (`List<T>`,
   `Dictionary<K, V>`, `HashSet<T>`, `Queue<T>`, `Stack<T>`), `Func` /
   `Action` / `Comparison`; docs/framework.md.
5. **Measured:** a `List<int>` and a `List<View>` against the arrays by
   hand (`examples/bench`, the phone), the load time of an app's
   instantiations; then the framework's own lists moved where it reads
   better (`ViewGroup`, `Delegate`), the golden tests' counts the same or
   fewer.

## Open

- `$"{t}"` on a `T`: a `ToString` by shape (as `hash`), or a constraint.

## Progress

- 2026-12-07, step 1: the format's version 12 (`Kind::Param`, type
  parameters on classes and methods, `insts` / `method_insts` as local
  classes and methods past the imports, `param_regs`), `Shape`, the
  placeholders `newarr.p` / `aget.p` / `aput.p` / `eq.p` / `hash.p` and
  `hash` (docs/bytecode.md). The loader (`crates/vm/src/generic.rs`,
  `link.rs`): templates and each module's `Syms`, instantiations made by
  shape as modules name them (classes laid out, methods' signatures, then
  their bodies), kept in the base and its image (`FRBASE` version 2) so
  a process's are made on it. Lang tests `generics::...`: a library
  written by hand (`Box<T>`, `Bag<T>` over `T[]` with `==` and hash
  codes, `Util.Wrap<T>`) and an app using it for int, string, a class,
  float, byte: the same output on a base (through its image) and without,
  `tc` and `step`, and under `qemu-arm` compiled; one class per shape,
  the reference slots, the placeholders' instructions; errors (no
  arguments, too many, a primitive where `class` is asked, a placeholder
  outside a generic, a class its own superclass); a failed load takes
  its generics back. `hash` is `step`'s (the compiled code exits to it).
- 2026-12-07, step 2: the compiler takes generic classes and interfaces
  (`crates/cc`: the parser's type parameters, `where`, type arguments in
  types and `new`, `>>` split where a list closes, `default(T)`;
  codegen's `Ty::Param` / `Ty::Inst`, a member through the receiver's
  arguments (`through`: a method of its own a generic class's member is
  seen as, referred to by its instantiation; `field_in` / `prop_in`),
  `as_class` for bases and assignability (invariant), the constraints
  checked where an instantiation is written, a register's kind a third
  one for a `T` (`Rk::Param`: the module's `param_regs`), the
  placeholders for `T[]`, `==` on `T` and `GetHashCode()`; library
  modules read with theirs). Lang tests `generics::generic_classes`,
  `generic_class_forms`, `generic_bases_interfaces_and_constraints`,
  `a_generic_library`, `generics_written_wrongly`, both ways and under
  `qemu-arm`. Not yet: static members from outside their class
  (`Bag<int>.M()`, with the expression-side `<` rule of step 3), lambdas
  and method groups in or of a generic class.
- 2026-12-07, step 3: generic methods (`MethodInfo::tparams`, the method's
  parameters in scope as `Gen::mparams`, `PARAM_METHOD` params; a call
  made through `instantiate`: a method of its own, referred to by a
  method instantiation), their type arguments written (`ExprKind::TypeArgs`,
  the `<` rule narrowed to a following `(` or `.`; also `Bag<int>.M()`)
  or inferred (`inferred_call`: `unify` over the arguments in order, the
  lambdas last, an expression lambda's result from its body); generic
  delegates (a delegate type is a `Ty`: `delegate_of`, the lambda's and
  method group's and multicast classes derive from the instantiation);
  a name with type arguments finds a generic class, without a plain one;
  library modules' generic methods read. Lang tests
  `generic_methods_and_delegates`, `generic_methods_of_a_library`,
  `generic_methods_written_wrongly`. Not yet: lambdas and method groups
  in generic code (their classes would be generic), generic virtual
  methods, a generic method as a method group.
- 2026-12-07, step 4: indexers (`T this[int i] { get ... set ... }`:
  `get_Item` / `set_Item`, `Place::Prop`'s `idx`), `foreach` over an
  object by C#'s enumerator pattern (`foreach_enumerator`), a generic
  class's name with its arity (`Func`2`: `Action`, `Action<T>` and
  `Func<A, R>` side by side; the loader's names without it);
  `lib/Collections.fr` (`List`, `Dictionary`, `HashSet`, `Queue`,
  `Stack`, their enumerators, `KeyValuePair`, `KeyNotFoundException`) and
  `Action<T>` / `Func<...>` / `Predicate<T>` / `Comparison<T>` in
  `lib/Action.fr`; docs/framework.md, "Collections". Lang tests
  `indexers_and_enumerators`, `collections`, ...
- 2026-12-07, types at run time ("Types at run time"): `x is Bag<View>`,
  `(Bag<string>)x`, `o is T`, `(T)o`, `o as T`. Module version 13 (its
  `types`), instructions `type`, `newt`, `view`, `typeof`, `ctx`, `ist`,
  `ast`, `castt` (`step`'s only); the VM's `types.rs`; the loader keeps
  descriptions, `newt`'s classes and plain classes' generic parents (in
  the base image too, its version 3); the compiler's `<type>` field,
  hidden parameters, `emit_new`, `type_test`. Lang tests
  `types_at_run_time`, `types_at_run_time_of_a_library`.
- 2026-12-07, step 5, measured (`examples/genbench`, ns a pass, phone
  at 1100 MHz / tablet, compiled):

  | | phone | tablet |
  |---|---|---|
  | `int[]` `+=` | 4.5 | 14.1 |
  | `IntList` (by hand) `+=` | 110.9 | 187.5 |
  | `List<int>` `+=` | 113.5 | 186.4 |
  | `Node[]` get | 18.5 | 24.7 |
  | `NodeList` (by hand) get | 64.5 | 108.6 |
  | `List<Node>` get | 69.1 | 114.9 |
  | `IntList` add | 82.1 | 135.8 |
  | `List<int>` add | 86.6 | 149.9 |
  | `Dictionary<int, int>` get | 205.0 | 344.4 |
  | `Dictionary<string, int>` get | 333.1 | 597.7 |
  | `new Node` | 116.0 | 194.8 |
  | `new Bag<Node>` (`newt`) | 157.3 | 266.4 |
  | `is Node` | 53.8 | 93.5 |
  | `is Bag<Node>` | 211.5 | 369.3 |

  A generic collection costs what the same class by hand does: the
  shared body is the same code. Both cost a call against an array's
  element: the indexer's range check throws, so it isn't inlined (the
  inliner takes no `throw`). An app's load with `List<int>`,
  `List<Node>`, two dictionaries and `Bag<Node>`: 17 ms on the phone
  (`examples/bench`'s: 9.5). Found on the way: a method with a loop
  inside an `if` ran in `step` when compiled code called it
  (docs/aot.md, 2026-12-07); `newt`, the type tests, `hash` and `is`
  made compiled code's helpers; the types' lookups by number
  (`Types::fixed`, `slots`, `classes`: `new Bag<Node>` 245 -> 157,
  `is Bag<Node>` 660 -> 211 on the phone). The framework's own arrays
  (`ViewGroup`'s children, `Delegate`'s list) stay arrays: their loops
  read elements, which a `List` would make calls until its indexer is
  inlined.
- 2026-12-08: lambdas and method groups in generic code. What the
  compiler makes for them (a lambda's class, a method group's, a
  multicast delegate's, a lambda's environment) is, in generic code, a
  generic class whose type parameters are those in scope: the class's,
  then the method's (`Gen::scope_tparams`); made with `newt` in the
  code's context (`synth_ty`: `Box<lambda3><T, M0>` in `Box<T>.F<M>`),
  its fields reached through that instantiation (`synth_field`). Its own
  code sees the method's parameters as its class's, after the class's
  (`lift`: `M0` is `T1` there; `unlift` back for an inferred result),
  compiled with that class's parameters in scope (`enter_synth`), its
  context its object's type (`Fx::ctx_obj`: `typeof r0`, `view` as its
  class) rather than `this`'s or hidden parameters. All of a method's
  share the one list, so nested lambdas and environments line up. A
  method group of a generic class's method goes through its receiver's
  instantiation; a generic method as a method group takes its type
  arguments from the delegate (`Fn<int, int> f = Util.Id;`); a generic
  group's `Matches` compares types (`typeof`), not classes. Inference
  in generic code: a call's type arguments not yet inferred are
  `PARAM_OPEN` (`open_m`), apart from the method's own in scope, so a
  lambda whose parameters are the caller's `T` is compiled at once and
  one for an open argument waits as before. The loader's override check
  takes an array as a reference: a type argument that is one
  (`IF<T, T[]>`) reached the base's signature as a reference, its shape,
  while the override said `T[]` (`SignatureMismatch`, without lambdas
  too). `Future<T>.ContinueWith` posts its own `Deliver` now
  (`IDelivery` gone). Lang test `lambdas_in_generic_code`.
- 2026-12-08: generic virtual and interface methods. A vtable slot per
  instantiation would have to be added to classes already laid out,
  their subclasses' slots after it moving (and the base's classes are
  shared). So an instantiation of one (`F<int>` of a `virtual`,
  `abstract`, `override` or interface generic method) has no slot
  (`GENERIC_SLOT`): each class's implementation of it is in its itable,
  under it, as an interface method's, and the loader writes `call.virt`
  of one as `call.iface` (`relocate`); `tc`, compiled code, the inline
  cache and the class hierarchy analysis then see an interface call.
  After the bodies and the tables of a load, `dispatch_generic`: every
  instantiation made with every class that is one of its class's (an
  earlier load's: only new ones with every class, the new classes with
  every one), its implementation the same shapes of the generic method
  of that name nearest up its superclasses (made if it isn't; its body
  may make more: again until nothing is new); none, or an abstract one,
  in a concrete class: `Unimplemented`. A base's class gets entries for
  an app's new shapes or classes in the app's copy (`Table::get_mut`);
  a base call made direct because one implementation was there is
  redone when the app's class overrides (`redo_base`, as for any
  virtual call). The compiler: generic `virtual` / `override` /
  `abstract` / interface methods; an override takes its base's
  constraints (C#'s rule), an implementation must have the interface's.
  Lang tests `generic_virtual_methods`, `..._of_a_library` (the base an
  image, the app overriding a call the base had made direct),
  `..._written_wrongly`.
- 2026-12-08: variance. `out T` / `in T` on an interface's or a
  delegate's parameters (`param_flags::OUT` / `IN` in the module):
  the compiler's assignability lets an `out` argument be a reference
  subtype, an `in` one a supertype (`args_fit`), and checks the
  positions (`misplaced`: results, parameters, the argument of a
  variant parameter by its own variance, base interfaces as results);
  the VM's type tests compare an instantiation's arguments the same way
  when the object's view of the generic class isn't the target itself
  (`Types::variant`, `subtype`, `reaches`). The framework's `Func`,
  `Action`, `Predicate`, `Comparison` are variant as .NET's. Lang tests
  `variance`, `variance_written_wrongly`.
