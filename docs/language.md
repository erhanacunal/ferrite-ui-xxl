# The language

C#-like, classes only. Source files end in `.fr`. An app's files compile
into one module (`.frx`, docs/bytecode.md) against library modules: the
framework (`lib/*.fr`, package `ferrite.framework`) is one, compiled on its
own and linked to the app at load. Compiler: `crates/cc`
(`fr lib|build|run|dis`).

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

- **Namespaces:** one file-scoped `namespace A.B;` per file, `using X.Y;`
  directives (both before the classes, in any order). A class's full name is
  `A.B.Name`. A type name is looked up in the file's namespace and its
  parents, then in the `using`s and `Ferrite` (always visible, like
  `java.lang`; two matches are an error), then in the global namespace. A
  dotted name (`Geo.Square`) is a full name. Static calls take either form
  (`Debug.Print`, `Ferrite.Debug.Print`). `Program` may be in any namespace
  (one per app).
- **Packages:** a module carries a package id and version (`fr build
  --package com.example.hello`; default `app.<file stem>`). The app imports
  the library classes, methods and fields it uses by name; the loader links
  them (docs/bytecode.md "Linking"), so a library may add members or change
  its layout without recompiling apps. An app may subclass a library class;
  `private` library members are hidden from it.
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

- A package manifest (permissions, the libraries an app needs with their
  versions); the framework loaded once and shared by all processes (the boot
  image).
- `virtual` / `override` / `abstract` (vtables), `base(...)` constructor
  calls, `base.F()`, interfaces, `is` / `as` / casts.
- `float`, `string` (immutable, UTF-8), arrays (`int[]`, `T[]`), `foreach`.
- Delegates / lambdas (event handlers), properties (`get` / `set`).
- Exceptions (`try` / `catch` / `throw`), then generics.
- Several compile errors per run, warnings.
