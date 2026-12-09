# The language

ferrite's apps are written in a language of its own. It reads like C#, has
only classes, and is compiled to typed register bytecode
([bytecode.md](bytecode.md)) that a VM with a precise garbage collector runs.
This document describes the language: what it has, what it leaves out, and
where it behaves differently from C#. The library that every app uses
(views, the looper, HTTP, sound, ...) is described in
[framework.md](framework.md).

Contents:

1. [A first program](#1-a-first-program)
2. [Files, namespaces and packages](#2-files-namespaces-and-packages)
3. [Types](#3-types)
4. [Literals and comments](#4-literals-and-comments)
5. [Expressions and operators](#5-expressions-and-operators)
6. [Statements](#6-statements)
7. [Strings and formatting](#7-strings-and-formatting)
8. [Classes](#8-classes)
9. [Inheritance and interfaces](#9-inheritance-and-interfaces)
10. [Properties](#10-properties)
11. [Methods and arguments](#11-methods-and-arguments)
12. [Delegates, lambdas and events](#12-delegates-lambdas-and-events)
13. [Null handling](#13-null-handling)
14. [Type tests and casts](#14-type-tests-and-casts)
15. [Exceptions and faults](#15-exceptions-and-faults)
16. [Memory](#16-memory)
17. [How a program runs](#17-how-a-program-runs)
18. [Differences from C#](#18-differences-from-c)
19. [Not yet](#19-not-yet)

The compiler is `crates/cc` (`fr build | run | lib | dis`); each feature
here has a test in `crates/cc/tests/lang.rs`, which runs every program both
through the VM's threaded handlers and through its reference interpreter
and compares the two.

---

## 1. A first program

```csharp
namespace Hello;

class Counter {
    private int count;
    public int Step = 1;

    public Counter(int start) {
        count = start;
    }

    public void Tick() {
        count += Step;
    }

    public int Value => count;
}

class Program {
    Counter counter = new Counter(10);   // state lives in objects

    void Main() {
        counter.Tick();
        Debug.Print(counter.Value);              // 11
        Debug.Log($"after a tick: {counter.Value}");
    }
}
```

```
cargo run -p ferrite-cc --bin fr -- run examples/hello
```

The runtime creates one `Program` object (its constructor takes no
parameters) and calls its **instance** method `void Main()`. There are no
global variables and no `static` fields:

```csharp
class Program {
    static int n;        // error: static fields are not allowed (no global
                         // state): keep it in an object
}
```

Static *methods* are allowed, since they hold no state, and so are
`const`s, which are values the compiler knows rather than variables
([Constants](#constants)). The reason is the
system's design: every app is a process with its own heap, and everything
an app knows is reachable from its `Program` object, so nothing outlives or
escapes the object graph the GC sees.

`Debug.Print(int)` prints a number and `Debug.Log(string)` a line: on the
PC to standard output, on the device to its console and log.

---

## 2. Files, namespaces and packages

### Namespaces

A source file ends in `.fr`. It may begin with one file-scoped namespace
and any number of `using` directives, in any order, before its classes:

```csharp
namespace Geo.Shapes;
using Geo.Math;

class Square { ... }      // its full name: Geo.Shapes.Square
```

A type name is looked up, in order:

1. in the file's namespace and its parents (`Geo.Shapes`, then `Geo`),
2. in the `using`s and in `Ferrite`, which is always visible like
   `java.lang` (a name found in two of these is an error),
3. in the global namespace.

A dotted name (`Geo.Square`) is a full name. Static calls take either form:
`Debug.Print(1)` or `Ferrite.Debug.Print(1)`. An app has one `Program`
class, in any namespace.

### Packages

A package is a directory: a manifest, `package.toml`, and the `.fr` files
below it. It compiles into one module (`.frx`).

```toml
id = "com.example.shapes"   # lower-case segments joined by dots
version = 1                 # a positive integer
label = "Shapes"            # the name shown (optional)
kind = "app"                # or "library" (default: app)
window = "app"              # "app" (default: the screen, one in front),
                            # "statusbar" (a strip along the top, over the
                            # app) or "launcher" (the home screen, under
                            # the apps); any but "app" needs the
                            # permission `windows`

[permissions]               # an app's, each with why it asks (for the user)
storage = "To save your drawings"

[requires]                  # libraries, with their lowest version
"com.example.geo" = 2
```

The permissions are `internet`, `storage`, `location`, `audio`,
`settings`, `packages`, `windows`, `apps`, `all_files`. Each needs its
reason, a string (200 characters at most): there is none without one
(the compiler refuses it, the loader too). The user is shown it.

```
fr build examples/shapes -L examples/geo -o shapes.frx
```

What else a package may hold:

- `res/`: files taken into the module as they are, named by their path
  under `res/` (`res/icons/star.png` is `icons/star.png`): images for
  `Image.Load`, sounds for `Sound.Load`, any bytes for `Resource.Read`.
- `lib/*.so`, `native/` (a Rust crate), `c/<name>/` (C): native libraries
  for its `extern` methods ([§11](#extern-methods)).

Loose files still compile as an app: `fr build a.fr --package
com.example.hello` (the id defaults to `app.<file name>`).

### Linking

An app imports the library classes, methods and fields it uses **by name**,
and the loader links them when the app starts ([bytecode.md](bytecode.md),
"Linking"). So a library may add members or change its layout without its
apps being compiled again. The framework (`lib/*.fr`, package
`ferrite.framework`) is such a library, always available.

The module records its id, version, label, permissions, window, and what it
requires: the manifest's libraries plus every package its code imports from
(at the version it was compiled against). The loader refuses a module whose
required packages aren't there or are older, a package loaded twice, and an
import from a package the module doesn't require.

An app may subclass a library's class; the library's `private` members are
hidden from it.

### Permissions

An app asks for its permissions (its manifest); the **user** allows them.
The system image's packages have theirs (Android's system apps); an
installed one has none until the user is asked: the launcher, the first
time it starts the app (`PackageManager.StartApp`), shows each permission
not asked about yet with the app's reason, "Allow" or "Don't allow" (both
start it). Settings' app info shows them again, a switch each; a change
stops the app (a process has what was allowed when it started).
`fr install` / `fr run --host` print them with their reasons and allow
them (you, running it, are the user); `--ask` leaves them to the
launcher. A local `fr run` has every one it asks for.

Permissions belong to the app's process, never to a library. The host marks
a native method with the permission it needs; calling it without that
permission faults (`PermissionDenied`). On the device the kernel checks them
again at every call, since native code could call anything.

### Errors and warnings

`fr` tells every error it finds, each `file:line:col: message`, then
their count (100 at most):

- **Syntax errors** first: after one, the parser goes on at the next
  statement (past its `;` or its `{ }`) or the next member of the class.
  Only these are told then: the rest needs a whole file.
- Then the **code's errors**: after one, the compiler goes on at the next
  statement, and with every method. A local whose declaration failed is
  declared anyway when its type is written (`int n = "x";`); one by `var`
  isn't, and an error in a statement that names it isn't told again.

Warnings don't stop the build (`file:line:col: warning: message`):

| Warning | When |
|---|---|
| `` `x` is declared but never used`` | a local (or a `catch`'s exception) never read |
| `` `x` is assigned but its value is never used`` | a local given values, never read |
| `unreachable code` | a statement after a `return`, `throw`, `break`, `continue` or an endless loop (once a block) |
| ``this `catch` is never reached`` | an earlier `catch` (without a filter) takes its exceptions |
| `an assignment of a thing to itself` | `x = x;`, `this.f = this.f;` |
| ``an `async` method without `await` `` | it runs to its end at once |

A local named `_...` is never told of (an object made for its effect:
`var _g = new Node();`), nor one a lambda captures.

---

## 3. Types

| Type | What | Default |
|---|---|---|
| `int` | 32-bit signed, **wrapping** (`2147483647 + 1` is `-2147483648`) | `0` |
| `float` | 32-bit IEEE | `0` |
| `bool` | `true` / `false` | `false` |
| `char` | a Unicode code point | `'\0'` |
| `byte` | `0..=255` | `0` |
| `string` | immutable UTF-8 text | `null` |
| `void` | for return types only | |
| classes, interfaces, delegates | references | `null` |
| arrays: `int[]`, `Shape[]`, `int[][]` | references | `null` |

There is no `long`, `double`, `short`, no unsigned `int`, no structs and no
enums. There is also **no common base class**: no `object`, nothing every
class inherits. A class without a base has none, and a variable must name a
real class or interface type.

### Conversions

Only widening is implicit:

- `int` → `float`: in assignments, arguments, returns, array elements and
  mixed arithmetic (`1 + 0.5f` is a `float`).
- `char` → `int` / `float`, and `byte` → `int` / `float`.

Everything else is a cast:

| Cast | Result |
|---|---|
| `(int)f` | truncated toward zero, saturating (`(int)1e20f` is `2147483647`), NaN gives `0` |
| `(float)i` | the nearest float |
| `(char)i`, `(int)c` | the code point |
| `(byte)i` | the low 8 bits (`(byte)300` is `44`); a float through its int |

```csharp
int a = (int)3.9;     //  3
int b = (int)-3.9;    // -3
float c = 7 / 2;      //  3: the division is an int's, then widened
float d = 7 / 2f;     //  3.5
```

### `char`

A `char` is a code point, not a UTF-16 unit, so `'ğ'` and `'😀'` are both
one char. Chars compute and compare as ints: `c - 'a'` is an `int`, but
`c++` and `c += 1` keep a `char`.

```csharp
char c = 'a';
c++;                       // 'b', still a char
int i = c - 'a';           // 1
bool digit = c.IsDigit();  // false (see §7: methods of primitive types)
```

### `byte`

As C#'s. It widens to `int` and `float`, so arithmetic on bytes gives an
`int`. An `int` goes in by `(byte)x`; an int **constant** `0..=255` goes
in by itself:

```csharp
byte b = 7;                          // a constant: fine
byte[] data = new byte[] { 1, 0xff };
b = (byte)(b + 250);                 // b + 250 is an int: a cast is needed
b++;                                 // wraps: 255 + 1 is 0
```

A `byte[]` is packed four to a word (a 4000-byte array takes about 1000
words); its elements work as any array's. `s.ToUtf8()` gives a string's
UTF-8 bytes and `string.FromUtf8(bytes)` makes one back (a bad sequence
becomes U+FFFD). `b.ToString(format)`, `byte.Parse(s)` (outside `0..=255`:
an `OverflowException`).

### Arrays

```csharp
int[] a = new int[4];              // zeroed
string[] names = new string[3];    // nulls
int[] b = new int[] { 1, 2, 3 };
int[][] grid = new int[8][];       // jagged: rows are null until made
grid[0] = new int[8];
int n = a.Length;
```

An index outside `0..Length` throws `IndexOutOfRangeException`; a negative
size, `OverflowException`. Arrays are **invariant**: a `Bird[]` is not an
`Animal[]` (so a store into an array never needs a run-time check). Each
element is one word, except a `byte[]`'s.

---

## 4. Literals and comments

| Literal | Examples |
|---|---|
| int | `42`, `0xFF`, `1_000` |
| float | `1.5`, `1e3`, `2f` |
| char | `'a'`, `'ğ'`, `'\n'` |
| string | `"text"`, `$"x = {x}"` ([§7](#interpolated-strings)) |
| bool | `true`, `false` |
| null | `null` |

Escapes, in chars and strings: `\n \t \r \0 \\ \" \'`. There is no `\u`
escape: write the character itself (sources are UTF-8).

Comments: `// to the end of the line` and `/* across lines */`.

---

## 5. Expressions and operators

From the loosest to the tightest:

| Operators | Notes |
|---|---|
| `=  += -= *= /= %= &= \|= ^= <<= >>= >>>=  ??=` | assignment, from the right; `+=` on strings too |
| `?:` | |
| `??` | from the right: `a ?? b ?? c` |
| `\|\|` | short-circuit, `bool` only |
| `&&` | short-circuit, `bool` only |
| `\|` | ints (bitwise) |
| `^` | |
| `&` | |
| `== !=` | value for numbers, **contents** for strings, identity for objects and arrays |
| `< > <= >=`, `is`, `as` | |
| `<< >> >>>` | `>>` keeps the sign, `>>>` shifts zeros in |
| `+ -` | `+` also joins strings |
| `* / %` | |
| `e switch { ... }` | [switch expression](#switch) |
| `- ! ~ ++ -- (T)` | prefix |
| `. ?. [] ?[] () ++ --` | postfix |

Arithmetic:

- `int`: wraps on overflow, no fault. `/` truncates toward zero as C#'s
  (`-7 / 2` is `-3`, `-7 % 2` is `-1`); `/` or `%` by zero throws
  `DivideByZeroException`.
- `float`: IEEE, never a fault (`1f / 0` is infinity).
- A condition (`if`, `while`, `?:`, `&&`, ...) must be a `bool`: an `int`
  is never true or false by itself.

`++` and `--`, prefix or postfix, work on locals, fields, array elements
and properties.

---

## 6. Statements

```csharp
int x = 1;            // declared with a type
var y = x * 2;        // or inferred
string s;             // zero / null until assigned
x += 3;
if (x > 2) { ... } else if (x < 0) { ... } else { ... }
while (x > 0) { x--; }
for (int i = 0; i < 10; i++) { if (i == 3) continue; if (i == 8) break; }
foreach (var item in items) { ... }      // an array
foreach (char c in "héllo") { ... }      // a string's chars
foreach (var kv in dict) { ... }         // an object: its GetEnumerator()
return x;
throw new InvalidOperationException("no");
try { ... } catch (FormatException e) { ... } finally { ... }
lock (l) { ... }                         // a Ferrite.Lock, for the block
```

- `foreach` goes over an array or a string (evaluated once, walked by
  index), or an object, C#'s pattern: its `GetEnumerator()`, then that
  one's `bool MoveNext()` and `Current` until `MoveNext` says no (no
  interface needed; the framework's collections have them).
- `lock (x) { ... }` takes `x` (evaluated once) for the block, C#'s:
  `x.Enter()`, then the block in a `try` whose `finally` calls `x.Exit()`,
  however it is left (`return`, `break`, an exception). `x` is a
  `Ferrite.Lock` (no `object` to lock on: §18), or anything with
  `Enter()` and `Exit()`, as `foreach` takes what has `GetEnumerator()`.
- A non-void method must return on every path.
- Not in the language: `do ... while`, `goto`, `using`
  (the statement), `enum`, `struct`, `checked`, labels.

### `switch`

```csharp
switch (n) {
    case 0:
        return "none";
    case 1: case Limits.Max:              // several labels, consts too
        Debug.Print(n);
        break;                            // leaves the switch
    default:
        if (n < 0) { throw new ArgumentException("n"); }
        continue;                         // the loop around's
}

string name = c switch {                  // a switch expression
    'a' => "first",
    'b' or 'c' => "early",
    _ => "later",                         // anything else
};
```

- The value is an `int`, a `char`, a `byte`, a `bool` or a `string`; it
  is evaluated once. A label is a **constant** of that type (as a
  `const`'s value: literals, consts and the operators on them); a
  string's may be `null`. No value is a label twice; one `default` at
  most, anywhere.
- The labels are compared in the order written (no jump table): a jump
  to the first section whose label is equal, else to `default`'s, else
  past the `switch`.
- A section can't run on into the next (C#'s rule): its end must not be
  reachable, so it ends in `break`, `return`, `throw` or `continue`,
  the last one too. `break` leaves the switch; `continue` goes on with
  the loop around it.
- Each section is a scope of its own (in C# the whole switch is one).
- A switch expression binds tighter than any binary operator
  (`x switch { ... } + 1` adds to its value). Its arms are `K => value`,
  `K or L => value` and `_ => value`, separated by commas (one after the
  last is allowed). A `_` arm is required, and comes last, unless the
  value is a `bool` and both `true` and `false` are there: no value is
  left without one. The arms' values have one type, as `?:`'s two.
- No patterns beyond constants: no types (`case View v:`), no `when`.

---

## 7. Strings and formatting

### Strings

Strings are immutable UTF-8. Every literal is one shared instance.

```csharp
string s = "Ağaç";
int n = s.Length;          // 4: lengths and indices count chars (code points)
char c = s[1];             // 'ğ' (direct on ASCII strings, decoded otherwise)
bool same = s == "Ağ" + "aç";   // true: == compares contents
string t = "n = " + 42 + ", ok = " + true;   // numbers, bools, chars convert
string u = "x" + null;     // "x": null counts as ""
```

`+` converts `int`, `float`, `bool` and `char` operands, **not objects**:
`"x" + p` with an object `p` is a compile error (*can't add a `P` to a
string*); write `"x" + p.ToString()` or `$"x{p}"`.

Methods: `Substring(start, length)`, `IndexOf` / `LastIndexOf(string)` (-1
when absent), `Contains`, `StartsWith`, `EndsWith`, `ToUpper`, `ToLower`,
`Trim`, `Replace(old, new)`, `Split(char)`, `CompareTo` (ordinal),
`PadLeft` / `PadRight(width, char)`, `ToChars()`, `ToUtf8()`; static
`string.Join(sep, parts)`, `string.FromChars(chars)`,
`string.FromCharRange(chars, start, length)`, `string.FromUtf8(bytes)`,
`string.IsNullOrEmpty(s)`.

### Interpolated strings

`$"..."` as C#'s (`examples/format`):

```csharp
$"x={x} y={p.Y:F2}"         // {e:format} is e.ToString("format")
$"[{name,8}] [{name,-8}]"   // padded on the left / on the right (up to 1000)
$"{{literal braces}}"
$"{(ok ? "yes" : "no")}"    // a ?: goes in parentheses: , and : end a hole
$"{shape}"                  // calls shape.ToString(); a null object gives ""
```

A hole takes whatever `+` takes, and any object with a method `string
ToString()` (no parameters). Since there is no `object` class this is found
**by name**, not by overriding: a class just declares a `ToString`. Holes
are evaluated left to right and the whole string is one `concat`, no
instruction of its own. An interpolated string inside a hole isn't read.

### Number formats

`int.ToString(format = null)` and `float.ToString(format = null)` take
.NET's standard formats with the invariant culture:

| Format | Meaning | Example |
|---|---|---|
| `D`n | at least n digits (ints) | `255.ToString("D5")` → `00255` |
| `X`n, `x`n | hex (ints, two's complement) | `255.ToString("X4")` → `00FF` |
| `F`n | n decimals (2 when n is absent) | `1234.5f.ToString("F1")` → `1234.5` |
| `N`n | as `F`, with `,` between thousands | `1234.5f.ToString("N2")` → `1,234.50` |
| `P`n | a percent | `0.25f.ToString("P0")` → `25%` |
| `G` | as with no format | |

A half rounds away from zero (`2.5` with `F0` is `3`) and a zero has no
sign. Any other format throws `FormatException`.

### `StringBuilder`

From the framework: `Append(string)` (null adds nothing), `AppendChar(char)`,
`AppendLine(string = null)`, `Insert(index, s)`, `Remove(start, n)`,
`Clear()`, `Length`, `ToString()`; each returns the builder. It keeps the
pieces and joins them once. Without overloading, numbers go in as
`Append($"{n}")`.

### Methods of primitive types

`x.M(args)` on an `int`, `float`, `bool`, `char` or `string` calls the
static method `M(x, args)` of its framework class (`Ferrite.Int`, `Float`,
`Bool`, `Char`, `String`), and `int.Parse(s)` names that class. So the
framework adds methods to primitive types in plain `.fr` (or as VM
intrinsics), much like C#'s extension methods:

```csharp
int n = int.Parse("42");          // FormatException if it isn't a number
float f = float.Parse("1.5");
int m = int.Max(n, 7);            // also int.Min, int.Abs
bool d = '7'.IsDigit();           // char.IsDigit('7') too
                                  // IsLetter, IsWhiteSpace, IsUpper, IsLower,
                                  // ToUpper, ToLower
```

---

## 8. Classes

```csharp
class Account {
    private int balance;                  // a field
    public string Owner = "nobody";       // with an initializer

    public Account(string owner, int opening = 0) {   // one constructor
        Owner = owner;
        balance = opening;
    }

    public void Deposit(int amount) { balance += amount; }
    public int Balance() { return balance; }
    public static int Fee(int amount) { return amount / 100; }   // no state
}

var a = new Account("Ada", opening: 10);
a.Deposit(5);
int fee = Account.Fee(500);
```

- **One constructor** at most (no overloading), `Name(params)`. Without
  one, the class has an implicit constructor with no parameters.
- **Fields** may have initializers. A field without one is zero / null.
- **Access:** `private` limits a field, method or constructor to its class.
  `public` and `protected` are accepted and mean public (no checks).
- `this` is the object. Static methods have no `this`.

### Construction order

As C#'s: the class's **field initializers**, then the **base
constructor** (`: base(args)`, required when the base's takes
parameters), then the **body**. So a virtual call made from a base
constructor reaches the override, whose class's initializers have already
run:

```csharp
abstract class Shape {
    public Shape() { Debug.Log(Describe()); }
    public abstract string Describe();
}
class Dot : Shape {
    string name = "dot";                 // runs before Shape()
    public Dot() : base() { }
    public override string Describe() { return name; }   // "dot", not ""
}
```

### Constants

A `const` is a value the compiler knows: an `int`, a `float`, a `bool`, a
`char`, a `byte` or a `string`, given by a **constant expression**:
literals, other consts (of any class, in any order) and the operators on
them (arithmetic, comparisons, `&&` / `||` / `!`, `?:`, casts between the
number types, `+` and `$"..."` of strings with ints, chars and bools in
them). The expression is worked out as the VM would at run time (ints
wrap, `(byte)` keeps the low 8 bits); dividing by zero, a float joined to
a string (its text is made at run time) or a const that depends on itself
is a compile error.

```csharp
class Limits {
    public const int Max = 10;
    public const int Twice = Max * 2;
    public const string Name = "limits:" + Max;        // "limits:10"
    public const byte Small = 200;                     // an int that fits
    private const float Half = 0.5;
}

int n = Limits.Max;                 // the code holds 10: no call, no field
int Grow(int by = Limits.Max + 1)   // a parameter's default too
```

- A const is the class's, as a static would be: `Class.X` from anywhere,
  `X` in the class and its subclasses. It takes no modifier but
  `private` (its class only). It can't be assigned.
- Its name is new along the class chain: no field, method, property or
  other const of the same name.
- Where it is used, the compiler puts its **value** into the code. A
  library's consts are in its module, so an app compiled against it puts
  the values in too: the value an app sees is the one the library had when
  the **app was compiled**. A library's public const should keep its
  value from version to version (as Android keeps its `int` constants);
  a value that may change is a static property (`static int X => ...;`),
  which is called.
- A library's public const is also a static property of its class
  (`get_X`), so an app compiled when it was one still runs. The compiler
  doesn't use it.
- A `const` is declared in a class only, not in a method.

---

## 9. Inheritance and interfaces

```csharp
interface INamed { string Name(); }
interface IShape : INamed { int Area(); }

abstract class Shape : IShape {
    public abstract int Area();
    public virtual string Name() { return "shape"; }
}

class Square : Shape, INamed {          // the base class first, then interfaces
    int side;
    public Square(int s) { side = s; }
    public override int Area() { return side * side; }
    public override string Name() { return "square, " + base.Name(); }
}
```

- **Single inheritance.** Fields and methods are inherited; a subclass is
  assignable to its base and to its interfaces.
- `virtual` declares a method that can be replaced; `override` replaces an
  inherited virtual, abstract or override method, with the same parameter
  and return types.
- `abstract` methods (no body) only in an `abstract class`, which `new`
  can't create. A concrete class must override every abstract method.
- **Hiding is an error.** Declaring a method with an inherited method's
  name without `override` doesn't compile (there is no `new` modifier).
- `base.F()` calls the base class's version, without dispatch.
- **Interfaces** hold methods only (and properties: [§10](#10-properties)):
  no fields, constructors, bodies or modifiers; all public. A class
  implements one with a public instance method of the same name and
  signature, its own or inherited; it need not be `virtual`. Interface
  types are reference types like any other.

Calls through a class or interface that only one method can reach are made
direct when the program is loaded (class hierarchy analysis), and small
methods are inlined, so a `virtual` or an interface costs nothing where it
isn't used.

### Generic classes and interfaces

C#'s generics, not C++'s templates: a generic class is checked once,
where it is written, against its constraints, and compiled once, into
its module (a library's into the library); the loader makes its code per
*shape* of the arguments (one body for every reference type, one for each
primitive type; [generics.md](generics.md)).

```csharp
class Bag<T> {
    T[] items = new T[4];
    int count;
    public int Count => count;
    public void Add(T x) { /* grow */ items[count++] = x; }
    public T At(int i) { return items[i]; }
    public int IndexOf(T x) {
        for (int i = 0; i < count; i++) { if (items[i] == x) return i; }
        return -1;
    }
}

interface IShape { int Area(); }
class Shapes<T> : Bag<T> where T : IShape {
    public int Total() { int t = 0; for (int i = 0; i < Count; i++) t += At(i).Area(); return t; }
}
class Names : Bag<string> { }

var b = new Bag<int>();
b.Add(3);
Bag<Box<int>> nested = new Bag<Box<int>>();   // `>>` closes both
```

- **Type parameters** on classes and interfaces (`class Pair<A, B>`); a
  base class or interface may be an instantiation (`: Bag<T>`,
  `: Bag<string>`, `: ISource<int>`). A generic class is named with its
  arguments wherever it is used (`Bag` alone doesn't compile).
- **On a `T`** (no constraint): assign, pass, return, keep in fields and
  `T[]`, `==` / `!=` (what `==` is for the argument's type: by value for
  numbers, by content for strings, identity for objects), `default(T)`
  (0, false, 0.0 or null), `x.GetHashCode()`. Nothing else: no
  arithmetic, `<`, `"" + x`, `null`, member calls.
- **Constraints:** `where T : class` (a reference type: `null`, `??`,
  `== null`), `where T : Shape, IFoo` (a class first, then interfaces; a
  `T` has their members and converts to them; implies a reference type).
  Checked where an instantiation is written.
- **Invariant**, but for an interface's or a delegate's `out` / `in`
  parameters (C#'s variance): `interface ISource<out T> { T Get(); }`
  makes an `ISource<Cat>` an `ISource<Animal>`; `delegate void
  Use<in T>(T x)` a `Use<Animal>` a `Use<Cat>`. Reference type arguments
  only (an `ISource<int>` is no `ISource<float>`); an `out` parameter
  only in results, an `in` one only in parameters (a variant argument's
  position by its own parameter's), base interfaces as results. The
  framework's `Func<in A, out R>`, `Action<in T>`, `Predicate<in T>`,
  `Comparison<in T>` are. Type tests at run time follow it
  (`cats is ISource<Animal>`). A `Bag<Button>` is not a `Bag<View>`.
- **Tested at run time:** `x is Bag<string>`, `(Bag<string>)x`,
  `x as Bag<View>`, and in generic code `o is T`, `(T)o`, `o as T` (`as`
  needs `where T : class`): an object of a generic class keeps its type
  (`Bag<string>` and `Bag<View>` share their code, not their type; a
  subclass's object is the instantiation its base names), generic code
  gets its type arguments (docs/generics.md, "Types at run time"). An
  array doesn't keep its element type: `x is T[]` is true of any array.
- `x.GetHashCode()` on any value whose class has no `GetHashCode` of its
  own: an `int`, `char`, `bool`, `byte` its value; a `float` its bits; a
  `string` its content's (FNV-1a); an object its handle.
- A generic class has no `extern` methods. Its static members are named
  with its arguments: `Bag<int>.Of(3)`.

### Generic methods and delegates

```csharp
delegate R Func<A, R>(A a);
delegate int Comparison<T>(T a, T b);

class Util {
    public static T Max<T>(T a, T b, Comparison<T> compare) {
        return compare(a, b) >= 0 ? a : b;
    }
    public static B[] Map<A, B>(A[] items, Func<A, B> f) { ... }
}

int m = Util.Max(3, 7, (a, b) => a - b);            // T: int
int[] lens = Util.Map(new string[] { "x", "yy" }, s => s.Length);   // A: string, B: int
string s = Util.Max<string>("ab", "c", (a, b) => a.Length - b.Length);
Func<int, int> sq = x => x * x;
```

- **Generic methods**, static or instance, in any class (a generic
  class's too: `Box<R> Map<R>(Func<T, R> f)`), with `where` as a class's;
  `virtual`, `override`, `abstract` and an interface's too (`public
  abstract T Visit<T>(IVisitor<T> v)`: a visitor's result type per
  call). An override takes its base's constraints (no `where` of its
  own); an interface's implementation has the same. Not `extern`.
- **Type arguments** written (`Max<int>(...)`: a `<` after a name starts
  them when they parse as a list and a `(` or `.` follows) or inferred
  from the arguments, in order; a lambda's last: its parameters' types
  from what the others fixed, and an expression lambda's result its
  body's type (`s => s.Length`). What can't be told (`None<T>()`, only
  `null`, a block lambda's result) needs them written.
- **Generic delegates:** `delegate R Func<A, R>(A a);`. Lambdas, method
  groups, `+=` / `-=` and events as for any delegate type.
- A generic class's name carries its arity, as C#'s (`Func`2` in the
  module, `Func` when written or shown): `Action`, `Action<T>` and
  `Action<A, B>` are three classes, and a name with type arguments finds
  the one with as many.
- **Lambdas and method groups in generic code**, as anywhere: they
  capture `this`, locals and parameters whose types are type parameters
  (`k => v`, `() => default(T)`, `o => o is T`), nest, and are made
  with the code's type arguments; `+=` / `-=` too. A generic method as
  a method group takes its type arguments from the delegate
  (`Func<int, int> f = Util.Id;`).

---

## 10. Properties

```csharp
class Box {
    public int Width { get; set; }                 // auto: a hidden field <Width>
    public int Height { get; private set; } = 1;   // with an initial value
    public int Area => Width * Height;             // computed
    int depth;
    public int Depth {
        get { return depth; }
        set { depth = value < 0 ? 0 : value; }
    }
    public virtual int Volume { get => Area * depth; }
}

interface ISized { int Width { get; } }
```

Accessors are the methods `get_X` and `set_X(value)`. So properties may be
`static` (computed only, as there are no static fields), `virtual`,
`override`, `abstract`, declared in interfaces, and `base.X` reads the base
class's version. Reads, assignments, compound assignments (`box.Width +=
2`) and `++` / `--` call the accessors.

### Indexers

```csharp
class Grid {
    int[] cells = new int[9];
    public int this[int i] {
        get { return cells[i]; }
        set { cells[i] = value; }
    }
}
g[4] = 7; g[4] += 3; g[4]++;
```

An indexer is a property with one parameter, of any type (`this[K key]`
in a `Dictionary<K, V>`): its accessors `get_Item(i)` and `set_Item(i,
value)`, bodies required (no auto-indexers), not static. One a class (no
overloading), one parameter.

---

## 11. Methods and arguments

### No overloading

A method name is unique along a class chain (overrides aside):

```csharp
int F(int a) { ... }
int F(float a) { ... }    // error: method `F` is already declared (no overloading yet)
```

This is why the framework uses optional arguments where C# would overload,
and names like `AppendChar` beside `Append`.

### Calls

`F()` (its own or inherited; static or on `this`), `obj.F()`, `Class.F()`
(static), `base.F()`.

### Optional and named arguments

A parameter may have a default, a constant of its type: a constant
expression ([Constants](#constants)): numbers, chars, strings, `true`,
`false`, consts and the operators on them; `null` for a reference; an int
for a `float`. Every parameter after one with a default has one too.

```csharp
int Pad(string s, int width = 8, char with = ' ') { ... }

Pad("a");
Pad("a", 4);
Pad("a", with: '.');                     // positional first, then named
new Box(height: 2, width: 3);
"abc".PadLeft(pad: '.', width: 5);
class Wide : Box { public Wide(int w) : base(width: w) { } }
```

Two subtleties:

- **Arguments are evaluated in the parameters' order**, not in the order
  written as C# does. `F(b: Next(), a: Next())` calls the `Next()` for `a`
  first.
- The names and defaults are those of the declaration the call's static
  type finds. An override's own aren't used through a base reference. A
  library's are in its module, so they work across packages. Delegates are
  called by position only.

### `extern` methods

A method with `extern` and no body is a **native**:

- In the framework, it is implemented by the VM or the host and resolved by
  the class's full name and the method's name (`Ferrite.Debug` + `Print`).
- In an app, it is bound to the package's native libraries (`lib/*.so`, its
  `native/` crate, its `c/<name>/` C) by the symbol
  `fr_Namespace_Class_Method`, as JNI's `RegisterNatives`. Only on the
  device, in user mode: the simulator and `fr run` refuse native libraries.
  See [plan.md](plan.md), "Native libraries", and `examples/plasma`.

---

## 12. Delegates, lambdas and events

### Delegate types

```csharp
delegate int Op(int a, int b);
```

declares a type: in effect an abstract class with `abstract int Invoke(int
a, int b)`. The framework has `Action` (`void ()`) and many handler types
(`ClickHandler`, `ValueHandler`, ...). A value of a delegate type comes
from a lambda or a method group, wherever a delegate type is expected
(variables, fields, arguments, returns, array elements):

```csharp
Op add = (a, b) => a + b;
Op mul = Calc.Mul;                  // a static method
Op acc = counter.Add;               // an instance method, bound to counter
Action hi = () => Debug.Log("hi");
Op typed = (int a, int b) => { return a - b; };

int r = add(2, 3);                  // a call: f(args)
```

A lambda needs that expected type: `var f = () => 1;` is an error (*`var`
can't hold one*). Calling a null delegate throws `NullReferenceException`.

### Closures

As C#'s, a lambda captures **variables, not values**. Captured locals and
parameters live in an environment object per scope, shared by every lambda
that uses them, and `this` is captured too:

```csharp
int k = 0;
Action show = () => Debug.Print(k);
k = 5;
show();                              // 5: the variable, not its value then

Action[] fs = new Action[3];
for (int i = 0; i < 3; i++) {
    int j = i;
    fs[i] = () => Debug.Print(j);   // a new j each pass
}
foreach (var f in fs) f();           // 0, 1, 2
```

A loop's body is a new scope each pass, so each pass's `j` is its own.
Under the hood a lambda or method group compiles to a class
(`Outer<lambdaN>`) deriving from the delegate type, so calling one is a
virtual call; delegates need nothing of the VM.

### Multicast

As C#'s, `+=` and `-=` on any place of a delegate type combine and remove:

```csharp
Action a = null;
a += First;
a += () => Debug.Log("second");
a();          // First, then the lambda; the result is the last one's
a -= First;   // takes out the last run equal to First
```

- A call runs the list it **began with**: a handler that adds or removes
  changes the next call, not this one.
- `-=` compares by `Matches`: the same delegate object, or the same method
  on the same object for a method group. Two lambdas are never the same,
  even with the same text, so keep a lambda in a field if it will be
  removed later. A method group made in two different packages isn't the
  same either.
- Removing what isn't there leaves the delegate as it was; removing the last
  leaves `null`.
- `==` on delegates is by reference.

Every delegate type derives from `Ferrite.Delegate` (`lib/Delegate.fr`):
its invocation list, `GetInvocationList()`, `Combine` / `Remove` (what `+=`
/ `-=` call), `Matches`.

### Events

```csharp
class Thermometer {
    public event ValueHandler OnChanged;
    void Measure(float t) { OnChanged?.Invoke(t); }   // its own class calls it
}

thermometer.OnChanged += t => label.Text = $"{t:F1} °C";   // others only += / -=
```

An `event` field is a delegate field that other classes (subclasses too)
may only `+=` and `-=`; its own class reads, assigns and calls it. The
module keeps the flag, so a library's events stay events in an app. The
framework's handlers are events (`button.OnClick += v => ...`); a
constructor's handler parameters (`new Button("OK", onClick: ...)`) add the
first handler. A single answer rather than a notification stays a property
(`Dialog.ShouldCancel`, `Window.Handler`).

---

## 13. Null handling

Any reference type may be null; there are no nullable value types (`int?`).

```csharp
int len = name?.Length ?? 0;           // ?. then ?? to get a value back
var first = node?.Kids?[0]?.Name;      // ?[i]: a ?. for an element
title ??= "Untitled";                  // assign only when null
listener?.OnDone(result);              // as a statement: a call that may not happen
```

- `a?.b`, `a?.M(args)`, `a?[i]`: when an object before a `?.` is null, the
  whole chain is null and **the rest isn't evaluated**: neither the
  arguments nor the index.
- A chain's value must be a reference (`p?.X` of an `int` is an error),
  unless `??` follows it: `s?.Length ?? 0`. As a statement anything goes.
- `a ?? b` is `a` unless it is null (or its chain gave out), else `b`,
  evaluated only then. `b` must be assignable to `a`'s type.
- **Assignment through a chain** (C# 14): `a?.b = v`, `a?.b.c[i] += v`,
  `a?.OnTap += h`. If an object in it is null, nothing of the assignment
  runs, `v` and the index included. Its value is a chain's: `(a?.v = 1) ??
  -1`. `++` and `--` aren't allowed there, as in C#.
- `a ??= b` assigns `b` (evaluated only then) when `a` is null, on any place
  of a type that can be null; a property's setter runs only then. Its value
  is `a`'s afterwards. `a?.b ??= c` works too.

---

## 14. Type tests and casts

```csharp
if (shape is Square) { ... }        // false for null
Square sq = shape as Square;        // null when it isn't one
Square s2 = (Square)shape;          // checked: InvalidCastException if not
Shape up = sq;                      // an upcast is implicit and free
```

A downcast is checked at run time; `null` passes every cast. A cast between
two unrelated classes is a compile error. There are no pattern variables
(`is Square s`).

---

## 15. Exceptions and faults

### Exceptions

As C#'s (`examples/errors`):

```csharp
try {
    int n = int.Parse(text);
    if (n < 0) throw new ArgumentOutOfRangeException("negative");
} catch (FormatException e) {
    Debug.Log(e.Message);
} catch (ArgumentException) {
    ...
} catch {
    throw;            // the same exception, again
} finally {
    Cleanup();
}
```

- `throw e;` throws an `Exception` (`Ferrite.Exception` or a subclass).
  `throw null;` throws a `NullReferenceException`.
- A `try` has at least one `catch` or a `finally`. The first `catch` whose
  class takes the exception runs.
- A `finally` runs however its `try` is left: at its end, after a `catch`,
  on `return` (the value as it was before the `finally` ran), `break`,
  `continue`, or an exception going on. A `finally` may not itself be
  left by `return`, `break` or `continue`.
- A `catch` may have a filter, `catch (T e) when (cond)` (`catch when
  (cond)` without a type): it takes the exception only if `cond` is
  true (`e` already set); false, the later `catch`es are tried, then the
  `finally` and the `try`s around. An exception thrown in the filter is
  taken as false (C#'s rule).
- `e.StackTrace`: where it was first thrown, a line a frame, the
  innermost first: `   at App.Program.Divide in main.fr:line 12` (the
  file without folders; the line of the statement, of a loop's condition
  or step). Null until it is thrown; thrown again (`throw;` or `throw
  e;`) it keeps the first. At most 64 frames. A method inlined at load
  (a small one, docs/bytecode.md) has no frame of its own: its caller's
  line is the call's (as .NET's in a release build).
- An exception nothing catches ends the process (`uncaught Class: message
  in Method at pc`, then its stack trace in the log); on the device the
  app in front shows "*App* has stopped".

### `using`

C#'s, on an `IDisposable` (`Ferrite.IDisposable`: `void Dispose()`;
`SqliteDatabase`, `SqliteStatement`):

```csharp
using (var db = new SqliteDatabase("notes.db")) {
    ...
}                                   // db.Dispose(), however the block is left
using (Open()) { ... }              // the value disposed, no name for it
{
    using var a = new Res("a");     // to the end of the block,
    using var b = new Res("b");     // b disposed before a
    ...
}
```

- `Dispose()` runs as a `finally` does: at the end, on `return`,
  `break`, `continue`, an exception. A null value isn't disposed.
- The value must be an `IDisposable` (checked where it is written).
- `using var x = ...;` goes in a block (`{ }`), not alone as an `if`'s
  body; it needs a value.

The framework's exceptions: `Exception` (`Message`: the one given, or the
class's name), `ArgumentException` (`ArgumentNullException`,
`ArgumentOutOfRangeException`), `InvalidOperationException`,
`NotSupportedException`, `NotImplementedException`,
`ArithmeticException`, `RemoteException` (Binder), and those the VM throws
for its faults:

| Exception | When |
|---|---|
| `NullReferenceException` | a field, method or element through null; a null delegate called |
| `DivideByZeroException` | int `/` or `%` by zero |
| `IndexOutOfRangeException` | an array or string index out of range |
| `InvalidCastException` | a failed downcast |
| `OverflowException` | a negative array size, `byte.Parse` out of range |
| `FormatException` | `int.Parse` / `float.Parse`, an unknown number format |

### Faults

Some failures are not exceptions and can't be caught: a **stack overflow**,
**running out of memory**, a bad access, a **missing permission**. They end
the program at once (`FaultAt`: the method and the pc).

---

## 16. Memory

Memory is garbage collected: a precise, compacting mark-compact collector,
one heap per process. There is no `free`, no finalizer and no `Dispose`.

- **Precise:** the GC knows exactly which registers and fields hold
  references. That is why a register keeps one kind for a whole method
  (the compiler's rule), and why there are no unions or unsafe pointers.
- **Compacting:** objects move. Native code never sees a heap address,
  only handles ([plan.md](plan.md), "Native libraries").
- Resources held by an object (an `Image`'s pixels, a `Sound`'s samples, a
  `SharedMemory`'s pages) are freed after the collection that frees the
  object.
- The VM also collects when the app's looper is idle (51 ms) with its heap
  over half full, so collections happen between frames.

`fr run` prints what a run left: `[167 steps, 31 objects live, 0
collections]`.

---

## 17. How a program runs

1. The loader links the app's module to its libraries (the framework
   first), checking every instruction ([bytecode.md](bytecode.md)): any
   module that passes can't break the VM's memory safety.
2. The `Program` object is created and its constructor runs.
3. `Main()` runs.
4. If `Main()` posted work (`Looper.Post`, `PostDelayed`, `PostFrame`), set
   a message handler, opened a `Window` or started an HTTP request, the app
   lives on: its **looper** runs each piece of work, one at a time, on the
   app's one thread. While nothing is due, the app uses no CPU.
5. The app ends when nothing is left to run or wait for, after
   `Looper.Quit()`, or at an uncaught exception or a fault.

```csharp
class Program {
    int ticks;
    void Main() {
        Looper.PostDelayed(1000, Tick);   // Main returns; the app lives on
    }
    void Tick() {
        Debug.Print(++ticks);
        if (ticks < 5) Looper.PostDelayed(1000, Tick); else Looper.Quit();
    }
}
```

The looper runs on the app's main thread. An app may start more
(`Ferrite.Thread`, [framework.md](framework.md#threads)): they take turns
with it on the process's one core (green threads the VM schedules,
[threads.md](threads.md)), so a long piece of work on one keeps the looper
answering; it doesn't finish sooner. What threads share is guarded by a
`Ferrite.Lock` (`lock (l) { ... }`); views stay the looper's. Work in
parallel is a second process (`Process.Send`, Binder, shared memory) or a
native library's threads. The looper and the rest are described in
[framework.md](framework.md).

### `async` and `await`

An `async` method may `await` a `Ferrite.Task` (C#'s, Dart's `Future`):
until the task completes the method stands still, and the looper goes on
with other work; then the method goes on where it was, its locals as they
were, on the looper's thread.

```csharp
async Task<string> Title(string url) {
    HttpResponse r = await Http.GetAsync(url);   // the looper runs meanwhile
    return r.Text;
}

async void Refresh() {
    label.Text = "...";
    try {
        label.Text = await Title("https://example.org/");
    } catch (HttpException e) {
        label.Text = e.Message;
    }
}
```

- An `async` method returns `void`, `Task` or `Task<T>`. It runs as a
  call does until its first `await` of a task not completed yet; then it
  returns its task (not completed), and the caller goes on. `return x;` in
  an `async Task<T>` method completes its task with `x`; an exception no
  `catch` in it takes fails its task (`await` throws it again). An
  `async void` method has no task: an exception after its first `await`
  ends the app, as one in any looper message does.
- `await t` gives a `Task<T>`'s value (a `Task`'s nothing). A task
  completed already: at once, without stopping. `await` is anywhere in the
  method's expressions and statements (a loop, a `try`, a `catch`, a
  `finally`, `1 + await f()`), but not in a `lock`'s body.
- Lambdas too: `async () => { ... }`, `async x => await F(x) + 1`. Its
  result type comes from the delegate (`Func<int, Task<int>>`), not from
  its body.
- Where it goes on: the method's frame (its registers) was copied at the
  `await` into a `Ferrite.Continuation` (the VM's `suspend`, Dart's way:
  [bytecode.md](bytecode.md)), given to the task. Once the task
  completes, the continuation goes on as a **microtask**: after the
  running method returns, before the looper's next message (Dart's
  microtasks; `Looper.PostMicrotask` posts one). So an `async` method is
  always the looper thread's after its first `await`, wherever it began.
- Tasks: `Task.Delay(ms)`, `Task.Yield()`, `Task.WhenAll`, `Task.WhenAny`,
  `Task.FromResult`, `Task.Run<T>(func)` (work on a thread, its result on
  the looper), `ContinueWith`; a `new Task<T>()` completed by hand
  (`SetResult`, `SetException`: C#'s TaskCompletionSource);
  `Http.GetAsync` / `PostAsync` / `SendAsync`
  ([framework.md](framework.md)).

---

## 18. Differences from C#

What reads like C# but isn't quite:

| | C# | This language |
|---|---|---|
| Global state | `static` fields | none: state lives in objects reachable from `Program` |
| `const` | primitives, strings, enums; also in methods | primitives and strings, in classes |
| Entry point | `static void Main()` | `void Main()` on a `Program` object |
| Base class | everything is an `object` | no common base class |
| `ToString()` | an override of `object`'s | a method found by name, by interpolation |
| `"x" + obj` | calls `ToString()` | a compile error |
| Overloading | yes | none; optional arguments instead |
| Constructors | several | one |
| Argument order | evaluated as written | evaluated in the parameters' order |
| Integer types | `long`, `short`, unsigned, ... | `int` (wrapping), `byte`; `float` only |
| `char` | a UTF-16 unit | a code point; `string.Length` counts code points |
| `protected` / `public` | enforced | accepted, not checked; `private` is |
| Hiding a method | `new` modifier | an error |
| Arrays | covariant | invariant |
| Lambdas in `var` | an error before C# 10 | an error |
| `-=` of a lambda | removes nothing | removes nothing (two lambdas are never the same) |
| Value types | structs, enums, `int?` | none |
| Statements | `do`, `using`, `lock`, ... | `if`, `while`, `for`, `foreach`, `switch`, `try`, `lock`, `using` |
| `catch ... when` | the filter runs before the `finally`s below it | they run first (the frames are left, then the filter asked) |
| `throw e;` | the stack trace starts again there | the first one kept (as `throw;`) |
| Stack traces | file, line, every frame (a release build: not the inlined) | file, line; small methods inlined at load have no frame; at most 64 |
| `lock` | on any object (`Monitor`), or a `Lock` | on a `Ferrite.Lock` (or what has `Enter()` / `Exit()`) |
| `switch` | patterns, a whole switch one scope | constants only, a section a scope; an expression needs `_` |
| Generics | classes, interfaces, methods, delegates; `is List<string>`; variance | the same; `==` on a `T` allowed |
| Threads | `Thread`, `Task`, `async`; on several cores | `Thread` and `Lock`, taking turns on one core (green threads); `Ferrite.Concurrent`'s executor and futures; parallel work in another process |
| `async` / `await` | any awaitable; goes on in the caller's `SynchronizationContext`, else on the thread pool; a state machine | `Task` / `Task<T>` only; goes on as a microtask on the looper's thread (Dart's); the method's frame saved, no state machine; no `ConfigureAwait`, no `async` streams, no cancellation tokens |
| Out of memory, stack overflow | exceptions (some) | faults: the process ends |

---

## 19. Not yet

- Nothing listed for now.
