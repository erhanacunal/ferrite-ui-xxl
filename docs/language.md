# The language

C#-like, classes only. Source files end in `.fr`; a program's files and the
framework library (`lib/*.fr`) compile together into one module (`.frx`,
docs/bytecode.md). Compiler: `crates/cc` (`fr build|run|dis`).

## Program

```csharp
class Program {
    Counter counter = new Counter(10);   // state lives in objects

    void Main() {
        counter.Tick();
        Debug.Print(counter.Value());
    }
}
```

The runtime creates the `Program` instance (its constructor runs, which takes
no parameters) and calls its instance method `void Main()`. There are no
global variables and no `static` fields; static methods are allowed (they
carry no state).

## Implemented (2026-11-24)

- **Types:** `int` (32-bit, wrapping), `bool`, `void` (returns only), class
  types. `null` for any class type. No implicit conversions; conditions are
  `bool`.
- **Classes:** fields (with initializers), one constructor (`Name(params)`,
  implicit when absent), instance and static methods, single inheritance
  (`class B : A`): fields and methods are inherited, a subclass is assignable
  to its base. The base constructor runs first (it must take no parameters),
  then the class's field initializers, then the constructor body.
  `public` / `protected` are accepted; `private` limits a field / method /
  constructor to its class. `this`.
- **Methods:** no overloading, no overriding yet (a name is unique along the
  class chain). Calls: `F()` (own or inherited; static or on `this`),
  `obj.F()`, `Class.F()` (static). `extern` methods (no body) are natives
  implemented by the host, resolved by `Class.Method` at load.
- **Statements:** `int x = e;`, `var x = e;`, `T x;` (zero / null),
  assignment and `+= -= *= /= %= &= |= ^= <<= >>= >>>=`, `++` / `--` (prefix,
  postfix), calls, `new`, `if` / `else`, `while`, `for`, `break`, `continue`,
  `return`, blocks. A non-void method must return on every path.
- **Expressions:** `+ - * / %` (C# truncating division; `/` and `%` by zero
  fault), `& | ^ ~ << >> >>>`, comparisons, `== !=` on objects (identity),
  `&& || !` (short-circuit), `?:`, field access chains, `new C(args)`.
- **Memory:** garbage collected (precise mark-compact, per process). No
  `free`.
- **Faults:** null reference, divide by zero, stack overflow, out of memory
  end the program (`FaultAt`: method + pc).

## Next

- **Namespaces and packages** (C#): file-scoped `namespace Ferrite.UI;`,
  `using Ferrite.UI;`, fully qualified class names in the module
  (`Ferrite.UI.View`), natives resolved by full name. An app is a package
  (`com.example.notes`: manifest with id, version, permissions); the
  framework is a shared library module of `Ferrite.*` namespaces (the boot
  image), linked to apps at load instead of compiled into them.
- `virtual` / `override` / `abstract` (vtables), `base(...)` constructor
  calls, `base.F()`, interfaces, `is` / `as` / casts.
- `float`, `string` (immutable, UTF-8), arrays (`int[]`, `T[]`), `foreach`.
- Delegates / lambdas (event handlers), properties (`get` / `set`).
- Exceptions (`try` / `catch` / `throw`), then generics.
- Several compile errors per run, warnings.
