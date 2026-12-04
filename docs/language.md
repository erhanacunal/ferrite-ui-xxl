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
- **Packages:** a package is a directory: a manifest `package.toml` and
  the `.fr` files below it (`fr build examples/shapes -L examples/geo`):

  ```toml
  id = "com.example.shapes"   # lower-case segments joined by dots
  version = 1                 # positive integer
  label = "Shapes"            # display name (optional)
  kind = "app"                # or "library" (default: app)
  permissions = ["storage"]   # an app's: internet, storage, location,
                              # audio, settings, packages, windows,
                              # apps
  window = "app"              # an app's window: "app" (default: the
                              # screen's size, one in front),
                              # "statusbar" (a strip along the top, over
                              # the app) or "launcher" (the home screen,
                              # under the apps); any but "app" needs the
                              # permission `windows`

  [requires]                  # libraries with minimum versions
  "com.example.geo" = 2
  ```

  Files under the package's `res/` go into the module as they are, by
  their path there (`res/icons/star.png` is `icons/star.png`): images for
  `Image.Load`.

  The module records the package id, version, label, permissions, window and what
  it requires: the manifest's libraries, plus every package its code imports
  from (at the version compiled against; the framework `ferrite.framework`
  is always available). The loader refuses a module whose required packages
  aren't loaded or are older, a package loaded twice, and an import from a
  package the module doesn't require. Permissions belong to the app's
  process: the host marks a native method with the permission it needs, and
  calling it without that permission faults (`PermissionDenied`); a library
  has none of its own. Loose files still compile as an app (`fr build
  a.fr --package com.example.hello`; default `app.<file stem>`). The app imports
  the library classes, methods and fields it uses by name; the loader links
  them (docs/bytecode.md "Linking"), so a library may add members or change
  its layout without recompiling apps. An app may subclass a library class;
  `private` library members are hidden from it.
- **Types:** `int` (32-bit, wrapping), `float` (32-bit IEEE), `bool`,
  `char` (a Unicode code point), `byte` (0..=255), `string`, `void` (returns only), class and interface types, arrays
  (`int[]`, `Shape[]`, `int[][]`). `null` for any reference type (classes,
  strings, arrays). The one implicit conversion is `int` → `float`
  (assignments, arguments, returns, array elements, mixed arithmetic), and
  `char` / `byte` → `int` / `float`; `(int)f` truncates toward zero (saturating,
  NaN = 0), `(float)i`, `(char)i`, `(int)c`. Chars compute and compare as
  ints (`c - 'a'` is an `int`); `c++` and `c += 1` stay chars.
  Conditions are `bool`.
- **Literals:** `42`, `0xFF`, `1_000`, `1.5`, `1e3`, `2f`, `"text"` (escapes
  `\n \t \r \0 \\ \" \'`), `'ğ'` (a `char`), `true`,
  `false`, `null`.
- **Strings:** immutable UTF-8; one shared instance per literal. `+`
  concatenates (an `int`, `float`, `bool` or `char` operand converts; null
  counts as `""`), `== !=` compare contents. Lengths and indices count chars
  (code points): `s.Length`, `s[i]` (a `char`; direct on ASCII strings,
  decoded otherwise), `foreach (char c in s)`. Methods: `Substring(start,
  length)`, `IndexOf` / `LastIndexOf(string)` (-1 when absent), `Contains`,
  `StartsWith`, `EndsWith`, `ToUpper`, `ToLower`, `Trim`, `Replace(old,
  new)`, `Split(char)`, `CompareTo` (ordinal), `PadLeft` / `PadRight(width,
  char)`, `ToChars()`; static `string.Join(sep, parts)`,
  `string.FromChars(chars)`, `string.IsNullOrEmpty(s)`. `Debug.Log(string)`
  prints one.
- **`byte`** (`examples/bytes`): 0..=255, C#'s. It widens to `int` and
  `float` (arithmetic on bytes gives an int); an int goes in by `(byte)x`
  (its low 8 bits; a float's int's), an int constant 0..=255 by itself
  (`byte b = 7;`, `new byte[] { 1, 0xff }`, an argument, a default).
  `b++`, `b--`, `b += n` wrap (255 + 1 is 0). `(byte)` / `(char)` /
  `(int)` between them. `byte[]` is packed four to a word (a 4000-byte
  array takes about 1000 words; elements as any array's: `a[i]`,
  `a.Length`, `foreach`, `new byte[n]`). `b.ToString(format)`,
  `byte.Parse(s)` (0..=255, else `Format`). `s.ToUtf8()` gives a
  string's UTF-8 bytes, `string.FromUtf8(bytes)` a string (a bad
  sequence as U+FFFD); `Image.FromBytes(data)` decodes a PNG or JPEG;
  `Resource.Read(name)` gives a file of the package's `res/` (null if
  there is none).
- **Interpolated strings** (`examples/format`): `$"x={x} y={p.Y:F2}"`,
  C#'s: a hole `{e}` takes any value an `+` takes, and an object's
  `ToString()` (a `string ToString()` with no parameters; a null object
  gives ""); `{e:format}` is `e.ToString("format")`; `{e,width}` pads
  the text with spaces on the left (`{e,-width}`: on the right; up to
  1000); `{{` and `}}` write a brace; escapes as in `"..."`. A `,` or
  `:` outside brackets ends the expression, so a `?:` goes in
  parentheses; holes are evaluated left to right and the whole is one
  `concat` (no instruction of its own). An interpolated string inside a
  hole isn't read.
- **Number formats:** `int.ToString(format = null)` /
  `float.ToString(format = null)`, .NET's standard formats with the
  invariant culture: `D`n (at least n digits, ints), `X`n / `x`n (hex,
  ints, two's complement), `F`n (n decimals, 2 when absent), `N`n (the
  same with `,` between thousands), `P`n (a percent), `G` (as without).
  A half rounds away from zero (`2.5` F0 is `3`), a zero has no sign;
  another format faults with `Format`.
- **`StringBuilder`** (framework): `Append(string)` (null adds nothing),
  `AppendChar(char)`, `AppendLine(string = null)`, `Insert(index, s)`,
  `Remove(start, n)`, `Clear()`, `Length`, `ToString()`; each returns the
  builder. It keeps the pieces and joins them once (`ToString()` keeps
  the result as its one piece). No overloads: numbers go in as
  `Append($"{n}")`.
- **Methods of primitive types:** `x.M(args)` on an `int`, `float`, `bool`,
  `char` or `string` calls the static `M(x, args)` of its framework class
  (`Ferrite.Int`, `Float`, `Bool`, `Char`, `String`), and `int.Parse(s)`
  names that class; so the framework adds methods in `.fr` (or as VM
  intrinsics). `int.Parse` / `float.Parse` (a bad number faults with
  `Format`), `ToString()`, `int.Min` / `Max` / `Abs`; `char.IsDigit`,
  `IsLetter`, `IsWhiteSpace`, `IsUpper`, `IsLower`, `ToUpper`, `ToLower`
  (also `c.IsDigit()`).
- **Arrays:** `new int[n]` (zeroed / null elements), `new int[] { 1, 2 }`,
  jagged `new int[n][]`; `a[i]` (outside `0..Length` faults), `a.Length`.
  Invariant: a `Bird[]` is not an `Animal[]`. Elements are one word each.
- **Classes:** fields (with initializers), one constructor (`Name(params)`,
  implicit when absent), instance and static methods, single inheritance
  (`class B : A, IX, IY`: the base class first, then interfaces): fields and
  methods are inherited, a subclass is assignable to its base and its
  interfaces. Construction as in C#: the class's field initializers, then
  the base constructor (`Name(params) : base(args)`; required when the base
  constructor takes parameters), then the body. A virtual call from a base
  constructor reaches the override, whose initializers have already run.
  `public` / `protected` are accepted; `private` limits a field / method /
  constructor to its class. `this`.
- **Virtual methods:** `virtual` declares one, `override` replaces an
  inherited virtual / abstract / override method (same parameter and return
  types), `abstract` (no body) only in an `abstract class`, which can't be
  created with `new`. Hiding an inherited method is an error (no `new`
  modifier). `base.F()` calls the base class's version without dispatch. A
  concrete class must override every abstract method.
- **Interfaces:** `interface IShape : INamed { int Area(); }`, methods only
  (no fields, constructors, bodies or modifiers; public). A class
  implements one with a public instance method of the same name and
  signature, its own or inherited (it need not be virtual). Interface types
  are reference types: variables, parameters, calls.
- **Properties:** `public int X { get; set; }` (auto: a private backing
  field `<X>`, optional `= init;`), `{ get; private set; }`, accessor bodies
  (`get { ... }`, `set { ... value ... }`, `get => e;`), `int X => e;`.
  Accessors are the methods `get_X` / `set_X(value)`, so properties may be
  static (computed only), `virtual` / `override` / `abstract`, in
  interfaces (`int X { get; }`), and `base.X` reads the base version. Reads,
  assignments, compound assignments and `++` / `--` call them.
- **Delegates:** `delegate int Op(int a, int b);` declares a type (an
  abstract class with `abstract int Invoke(int a, int b)`); the framework has
  `Ferrite.Action` (`void ()`). A value is made from a lambda (`(a, b) => a +
  b`, `x => { ... }`, `() => ...`, typed `(int a) => ...`) or a method group
  (`Calc.Mul`, `obj.Add`, `Twice`; same parameter and return types), where a
  delegate type is expected: variables, fields, arguments, returns, array
  elements (not `var`). `f(args)` calls it (a null one faults).
- **Multicast delegates:** as C#, `d += f` adds `f`'s delegates after
  `d`'s, `d -= f` takes out the last run of them (none: `d` as it was;
  nothing left: null), on any place of a delegate type (a lambda or a
  method group on the right too). A call runs each in order and returns
  the last one's result; the list it runs is the one it began with (a
  handler that adds or removes changes the next call). Every delegate
  type derives from `Ferrite.Delegate` (`lib/Delegate.fr`): its
  invocation list, `GetInvocationList()`, `Combine` / `Remove` (what `+=`
  / `-=` call), `Matches` (what `-=` compares: the same object, or the
  same method on the same object for a method group; two lambdas are
  never the same, nor one method group made in two packages). The
  compiler makes the multicast class (`Outer<multiN>`, a module's own,
  one per delegate type) and one class per method group and delegate
  type; `==` on delegates is by reference. No VM change.
- **Events:** `public event Changed OnChanged;` is a delegate field that
  another class (a subclass too) only `+=` / `-=`s; its own class reads,
  assigns and calls it (`OnChanged?.Invoke(x);`). The
  module keeps the flag (`field_flags::EVENT`), so a library's events are
  events in an app. The framework's handlers are events (`button.OnClick
  += v => ...`): a view's `OnClick`, the controls' and `TextField`'s
  `OnChanged` / `OnSubmit`, `OnScroll`, `GestureDetector`'s, an
  `Animator`'s / `Spring`'s `OnUpdate` / `OnEnd`, a `Dialog`'s `OnCancel`
  / `OnDismiss`, a `Snackbar`'s `OnDismissed`; a constructor's handler
  parameters (`new Button("OK", onClick: ...)`) are the first. One
  answer, not a listener, stays a property: `Dialog.ShouldCancel`,
  `Window.Handler`. A recycled row changes its handler with `-=` then
  `+=` of one it keeps (Settings' `NetRow`).
- **The looper:** an app's `Main()` may return with work posted, which
  then runs one at a time on the app's thread: `Looper.Post(action)`,
  `Looper.PostDelayed(ms, action)` (an `Action`: a lambda or a method
  group), by time then posting order. The app ends when nothing is left to
  run or wait for, or once the running method returns after
  `Looper.Quit()` (what's posted is dropped). A fault ends the app. The
  queue is the VM's (posted actions are roots); while it waits, the app
  takes no CPU (`Vm::resume` returns `Slice::Wait`). `PostDelayed` counts
  from when it is called, so a handler re-posting itself drifts by its own
  lateness (as Android's `postDelayed`). `examples/clock`.
- **Messages from outside:** `Looper.SetHandler(handler)` (a
  `MessageHandler`: `void (int what, int arg, string text)`) receives
  messages sent to the app, run on the looper like posted work (in arrival
  order, after what is already due); with a handler set the app waits for
  them instead of ending (until `Quit()` or `SetHandler(null)`).
  `Process.Send(pid, what, arg, text)` sends one to a process (`true`:
  taken), `Process.Id()` is the app's own pid. `what` / `arg` are the
  sender's; the system's: `what` -1 a key (`arg` its character). Sources:
  other processes, `fr send` (`POST /api/send`), the board's console keys
  (to the newest process), a local `fr run`'s stdin lines (`what` 0).
  `examples/echo`, `examples/ping`.
- **Shared memory** (`SharedMemory.fr`, Android's SharedMemory / ashmem):
  `SharedMemory.Create(size)` (1 byte to 64 MiB, rounded up to 4096;
  zeroed; null out of range), `Size`, `Writable`, `GetByte` / `SetByte`,
  `GetInt` / `SetInt` (at a multiple of 4, little-endian; a write seen
  after every write before it: a flag the other process waits on),
  `Read` / `Write` (a `byte[]`'s span), `ReadInts` / `WriteInts` (an
  `int[]`'s). `Process.SendShared(pid, what, arg, text, memory,
  writable)` sends it with a message (to read and write, or only to
  read; what a process may only read it gives only to read); the
  handler takes it by `Process.Received()` (null: none, or taken).
  Nothing is copied: on the board in user mode the kernel maps the same
  pages into both processes; elsewhere (`fr run`, the sim, a VM in the
  kernel) the bytes are in the heap, given between the sim's processes,
  to itself only otherwise. Out of range: `IndexOutOfRangeException`;
  writing one given only to read: the app stops (`PermissionDenied`, as
  a write to a page mapped read only). Its memory goes when no object
  in any process has it (`Vm::regions`, dropped after the collection
  that frees one). `examples/ping` / `echo` (a megabyte of ints summed
  by the echo where it is); the lang test `shared_memory`, the golden
  `shared_memory_between_processes`.
- **Binder** (`Binder.fr`, Android's): a service is a `Binder` subclass
  whose `OnTransact(int code, Parcel data)` returns the reply (null: an
  empty one), published by `ServiceManager.Add(name, binder)` (the name
  its package's id, or the id, a dot and more; false if taken) and
  reached by `ServiceManager.Get(name)` as an `IBinder` (another
  process's: a `BinderProxy`; its own: the `Binder` itself; null: none).
  `Transact(code, data)` waits for the reply as Android's does: nothing
  else of the looper's runs meanwhile, but transactions that come to the
  process do (on top of the waiting call: a callback from the service,
  even while it serves this call); `TransactOneway` doesn't wait.
  `Parcel`: `WriteInt` / `Bool` / `String` / `Bytes` / `Binder` and the
  `Read*` in the same order (`Rewind`; past its end a
  `RemoteException`); a `Binder` written reaches the other side as its
  proxy, coming back as itself. `Binder.CallingPid()` the process whose
  transaction is served. What `OnTransact` throws reaches the caller as a
  `RemoteException` (the exception's class and message); a service whose
  process has ended: `DeadObjectException`, `IsAlive` false, and
  `BinderProxy.LinkToDeath(action)` posts `action` (Android's
  DeathRecipient). A process waits while other processes hold its
  binders or it has a death link. A native's call into the VM can't wait
  for a transaction (a `RemoteException`). `examples/service` /
  `client`; the lang test `binder_local`, the golden
  `binder_between_processes`.
- **The system's services** (`System`, the permission `apps`; a launcher
  and the status bar's buttons): `System.Apps()` the package ids of the
  apps there are to start, `System.Label(id)` one's label,
  `System.Start(id)` starts it (or puts it in front if it runs: its pid,
  -1 none), `System.Front(pid)` a window in front, `System.Home()` the
  launcher in front, `System.Recents()` the recent apps (again: back).
  Without a system (a local `fr run`) there are no apps.
  `examples/launcher`, `examples/statusbar`. `System.Apps()` and
  `Label` are the PackageManager's:
- **Packages** (`PackageManager`, Android's; `lib/PackageManager.fr`):
  `GetPackageIds()`, `GetPackageInfo(id)` (a `PackageInfo`: label,
  version, app or library, window, permissions, requires, system /
  installed (`IsUpdate`: both), its size, its data's size and files, the
  pids it runs as; null: no such package), `GetInstalledPackages()`,
  `GetLaunchableApps()`. With the permission `packages`:
  `Uninstall(id)` (null, or why not: a system package, one another
  requires; an update goes back to the image's), `ClearData(id)`,
  `ForceStop(id)` (how many processes), never on the caller itself.
  The battery (`Battery`, Android's BatteryManager): `Level`,
  `Millivolts`, `Status` (`Discharging`, `Charging`, `Full`, `Fault`,
  `Unknown`), `IsPlugged`, `History(charging)` (a sample every
  `SampleMinutes`, a day), `MinutesLeft()`.
  The device: `Device.Model`, `Cpu`, `CpuMhz`, `Gpu`, `Firmware`,
  `Uptime` (seconds), `MemoryTotal` / `MemoryHeap` / `MemoryUsed` (KiB).
  The storage's size and what is free: `Device.StorageTotal` /
  `StorageFree` / `StorageSystem` (KiB).
  Every process hears of a package installed or removed:
  `Input.IsPackagesChanged(what)`, its id the text (the launcher lists
  its apps again).
- **The screen (before views):** `Screen.Clear(color)`,
  `Screen.FillRect(x, y, w, h, color)` (0xAARRGGBB as on Android: 0xFF.. opaque, a lower alpha blended;
  clipped) record a frame,
  `Screen.Show()` hands it to the display, which shows the foreground app's
  latest (the newest app that has shown one); `Screen.Width()` /
  `Height()`: the app's window (an app's: the screen; the status bar's:
  its strip). `Screen.Inset(edge)` (0 left, 1 top, 2 right, 3 bottom;
  `InsetLeft()`, `InsetTop()`, ...) is how much of the window's edge the
  system covers (the status bar along an app's top); a message
  `Input.Insets` (`Input.IsInsets(what)`) comes when they change, and
  `Window` keeps its content inside them. `Screen.DrawText(x, y, text, size, color)` draws text in the
  default font (Roboto, FreeType, anti-aliased) at `size` pixels per em,
  its baseline from (x, y); `Screen.TextWidth(text, size)`,
  `TextAscent(size)`, `LineHeight(size)` measure (`examples/text`).
  `Image.Load(name)` decodes a PNG or JPEG of the package's `res/` (a
  library's too; null if missing or unreadable), once, in software;
  `image.Width` / `Height`; `Screen.DrawImage(image, x, y)` draws it,
  `Screen.DrawImageScaled(image, x, y, w, h)` stretched (nearest pixel),
  its alpha blended. The pixels go when the `Image` is unreferenced
  (collected); a frame keeps what it draws (`examples/gallery`).
  `Sound` (Android's SoundPool, `lib/Sound.fr`): `Sound.Load(name)` reads
  a WAV of `res/` (PCM 8 to 32 bits, mono or stereo, any rate, up to a
  minute; null if it can't), `FromBytes(data)`, `Tone(hz, millis)`;
  `sound.Millis`; `sound.Play(volume = 1, loop = false)` gives a stream
  id (0 where there is no sound), `Sound.Stop(id)`, `Sound.IsPlaying(id)`.
  Several play at once, each at its volume times the system's
  (`Settings.Volume`; the volume keys, `Input.VolumeChanged` to every
  process); a process's stop when it ends. Decoded once at the output's
  48 kHz (`crates/audio`: `decode_wav`, `tone`, the `Mixer`), kept by the
  object's handle as an image's pixels (`Vm::sounds`); played by the
  system (`System::sound_play` / `sound_stop` / `sound_playing`: the
  board's `audio.rs`, the sim's mixer that nobody hears). Lang test
  `sounds`, `examples/sounds`.
  `Http` (OkHttp's way, `lib/Http.fr`, the permission `internet`):
  `Http.Get(url, onResponse, onError)`, `Http.Post(url, contentType,
  body, ...)`, `Http.Send(request, ...)` with an `HttpRequest` (`Method`,
  `Url`, `Body`, `TimeoutMs`, `.Header(name, value)`, `.Text(text,
  contentType)`) give an `HttpCall` (`Cancel()`, `Done`); one callback
  runs on the looper: an `HttpResponse` (`Status`, `Ok`, `Url` after the
  redirects, `Body`, `Text`, `Header(name)`) or the error's text (no
  network, a host not found, a refused certificate, `Timed out`). The
  app doesn't end while a request is on its way. The VM keeps each call
  (`Vm::http`: its action a root) and asks the system
  (`System::http_start` / `http_cancel`; `Vm::http_done` brings the
  outcome); `crates/net` is the client (the board's `net.rs`, the
  host's `crates/cc/src/net.rs`). Lang test `http_requests`,
  `examples/http`. A frame is the whole picture. Shapes as Android's Canvas (float pixels,
  anti-aliased): `Screen.DrawRect` / `DrawRoundRect(l, t, r, b, rx, ry)` /
  `DrawCircle` / `DrawOval` / `DrawArc(l, t, r, b, start, sweep,
  useCenter)` / `DrawLine(x0, y0, x1, y1)`, each with a `Paint`: `Color`,
  `Alpha`, `Style` (`Paint.Fill`, `Stroke`, `FillAndStroke`),
  `StrokeWidth` (0 a hairline), `StrokeCap` (`Paint.CapButt`, `CapRound`,
  `CapSquare`), `StrokeJoin` (`Paint.JoinMiter`, the default: a corner
  whose miter is longer than 4 half widths is cut; `JoinRound`,
  `JoinBevel`), `Shader` (`new LinearGradient(x0, y0,
  x1, y1, colors, positions or null)`, clamped, times the paint's alpha).
  `Screen.ClipRect(l, t, r, b)` cuts what follows (rounded to pixels),
  `Save()` / `Restore()` take the clip and the matrix back; a `Clear`
  under a clip fills the clip. The matrix, as Android's Canvas:
  `Screen.Translate(dx, dy)`, `Scale(sx, sy)`, `Rotate(degrees)`
  (clockwise, about (0, 0); `ScaleAt(sx, sy, px, py)` and
  `RotateAt(degrees, px, py)` about a point) change where everything
  drawn after them lands, in its own coordinates (the last one called
  acts first), a `Clear` apart: shapes, paths and their gradients exactly
  (a stroke's width scales, a hairline stays one pixel), `FillRect`,
  text (at the size the matrix makes it; turned, its glyphs are
  resampled), images (off the pixel grid or turned: bilinear, edges anti-aliased); a `ClipRect` under a `Rotate` cuts to
  the turned rectangle (`examples/matrix`). `Screen.ClipPath(path)` /
  `Canvas.ClipPath` cut what follows (till the `Restore` of what was
  saved before) to a path's inside, edges anti-aliased (drawn as one
  picture, kept while nothing under it changes). `Screen.DrawPath(path, paint)`: a `Path` of `MoveTo`,
  `LineTo`, `QuadTo`, `CubicTo`, `Close` (and `AddRect` / `AddCircle(...,
  Path.CW | Path.CCW)`, `Reset`), filled by its `FillType`
  (`Path.Winding`, the default, or `Path.EvenOdd`), any outline, holes
  included (`examples/canvas`). Touches come to the foreground
  as messages: `what` -2 down, -3 moved, -4 lifted, `arg` the position and
  finger (`Input.X(arg)`, `Input.Y(arg)`, `Input.Finger(arg)`;
  `Input.IsTouch(what)` and the like). `examples/paint`.
- **Views:** a retained tree of views, written in the language
  (`lib/View.fr`, `ViewGroup.fr`, `Layout.fr`, `Widgets.fr`, `Controls.fr`,
  `ImageView.fr`, `Canvas.fr`).
  A `View` is a box that draws itself in `OnDraw(Canvas canvas)` (its own
  coordinates; `Canvas` has `Screen`'s drawing calls) and is drawn again
  only after `Invalidate()`: what it draws is recorded as its display list
  (a render node the VM keeps) and played each frame, cut to its box.
  `Background` (a color), `Visible`, `OnClick` (an event of
  `ClickHandler`s: `void (View view)`; a view with one takes touches, is `Pressed` while a finger
  is on it and clicked when it lifts inside; `Clickable` makes a view take
  them without one, `IsClickable` is either, and the tap calls the
  virtual `PerformClick()`, where a control does its own), `OnTouch(action, x, y)` to handle touches
  oneself. `ViewGroup`: `Add`, `AddAll(View[])`, `Remove`,
  `RemoveAll`, `ChildCount`, `ChildAt`, `Child` (the first); children are
  drawn in order over the group and a touch goes to the topmost one under
  the finger that takes it, and stays with it until the finger lifts.
- **Layout:** Flutter's protocol on that one tree (no widget / element
  trees, no `build`: the views are made once and changed through their
  properties). Constraints go down, sizes come up, the parent sets the
  position: a parent calls `child.Layout(minWidth, maxWidth, minHeight,
  maxHeight)` (`View.Unbounded`: no limit), the child answers in its
  `OnLayout(minWidth, maxWidth, minHeight, maxHeight)` with `SetSize(w,
  h)` (brought within the constraints), the parent reads `Width` /
  `Height` and places it with `MoveTo(left, top)`. `RequestLayout()` asks
  for it again; a view whose constraints and subtree didn't change isn't
  laid out again. What is a property of the child on Android is a view
  around it: `Padding(child, all, horizontal, vertical, left, top, right,
  bottom)`, `Center(child)`, `Align(child, x, y)` (-1 .. 1 each way),
  `SizedBox(width, height, child)`, `Container(child, width, height,
  padding, margin, color, radius)`, `Row` / `Column` / `Flex(direction,
  ...)` `(children, spacing, mainAxis, crossAxis, shrink)` with `MainAxis`
  (`Start`, `End`, `Center`, `SpaceBetween`, `SpaceAround`, `SpaceEvenly`)
  and `CrossAxis` (`Start`, `End`, `Center`, the default, `Stretch`),
  whose `Expanded(child, flex)` / `Flexible(child, flex, tight)` /
  `Spacer(flex)` children share the room the others leave, `Stack(children,
  x, y)` with `Positioned(child, left, top, right, bottom)`; `Wrapper` is
  the base of a layout of one child. All parameters but a `Flex`'s
  direction are optional: trees are written with named arguments,
  `new Column(spacing: 8, children: new View[] { new TextView("a"), new
  Expanded(b) })`. Widgets: `TextView(text, size, color, centered)`
  (`Text`, `TextSize`, `TextColor`, `Centered`), `Button(text, onClick,
  size, padding, color, pressedColor)` (`Color`, `PressedColor`). `new
  Window(root)` shows a tree on the whole screen (the root is given
  exactly the screen): each turn of the looper in which a view asked, it
  lays the tree out, has the invalidated views draw and shows the frame;
  touches go to the views, other messages to `window.Handler` (the window
  is the looper's handler). `examples/views`.
- **Scrolling and gestures:** `ScrollView(child, horizontal)` shows a
  child longer than the room there is (as wide as the view and as tall as
  it likes; `horizontal`: the other way) from `Offset` on (0 ..
  `MaxOffset`; `OnScroll`, a `ScrollHandler`: `void (int offset)`);
  scrolling moves the child's box, nothing is drawn again. A finger that
  moves more than `Gesture.TouchSlop` (18 pixels) along the axis scrolls:
  the view that had the touch gets `Input.Cancel` (no click; `OnTouch`'s
  `action` may now be one, `Input.IsCancel`), and lifted while moving it
  flings the child on (`Fling(pixelsPerSecond)`, `Flinging`), slowing to
  1/e every 330 ms; a touch stops a fling and scrolls at once (its speed
  from the touches' own times, `Input.Time()`: when the message being
  handled came, as Android's `MotionEvent.getEventTime`; outside one,
  `Looper.Millis()`). Past an
  end it stretches, as Android 12 does: a finger pulling on beyond the
  start or the end scales the child along the axis from that end (its
  `ScaleY` / `ScaleX` about its edge there; less the further it goes, at
  most `1 + MaxStretch`, 0.2), let go it springs back (critically damped,
  `Spring` 14 radians a second); a fling that reaches an end stretches it
  by its speed, and back (`Overscroll`: how far, the finger's pixels).
  The thumb (`ScrollBar`, `ScrollBarColor`; a `ScrollThumb`) shows while
  it scrolls and fades 300 ms after (in 250): its length the part shown,
  its place the offset; it moves and fades as a node. A view that
  takes a touch for a gesture of its own calls `Claim()`: the groups above
  stop watching it (`ViewGroup.OnClaimed`), so a `ScrollView` inside
  another keeps what it started. The pieces, after Flutter's gestures (as
  ferrite-ui-xl has them): `Gesture` (`TouchSlop`, `MinFlingVelocity` 50,
  `MaxFlingVelocity` 8000 pixels a second), `VelocityTracker` (`Add(ms, x,
  y)`, `Estimate(now)`, then `X` / `Y` in pixels a second, `OffsetX` /
  `OffsetY`, `Fling(horizontal)`: a least-squares fit of the last 100
  ms). `Looper.Millis()` is the time of the looper's turn (milliseconds;
  for differences), `Math.Exp`, `Math.Sqrt`, `Math.Abs` (floats).
  `examples/scroll`.
- **Layers** (`examples/layers`): `View.Layer = true` (Android's hardware
  layer) draws the view and all in it as one picture: played into an
  image of its box (transparent where nothing is drawn), kept while
  nothing in it changes, drawn under its translation, scale, rotation
  and alpha (smoothed, bilinear). A group fades as one (an overlap doesn't
  show what is under it) and an animated view draws one image a frame;
  the cost is the image (4 bytes a pixel, at most 2048 a side) and
  playing it again when something in it changes.
- **Springs, ripples, layout changes** (`examples/motion`): `Spring(from,
  to, onUpdate, stiffness, damping, velocity, onEnd)` (Android's
  SpringAnimation: `StiffnessHigh` .. `VeryLow`, `BouncyHigh` ..
  `NoBouncy`; solved in closed form each frame; ends within `Threshold`
  of `Target`; `AnimateTo(target)` keeps its speed, `SetValue(v,
  velocity)` before a throw). A `Button` spreads a ripple from the finger
  while pressed and fades it after (`Ripple`, `RippleColor`; the circle
  cut to the rounded box). `ViewGroup.AnimateChanges` (Android's
  animateLayoutChanges): a child added fades in, one removed fades out
  first (`RemoveNow`: at once), the children a layout moves slide from
  where they were (by their translation). `ViewGroup.Insert(index,
  child)`.
- **Text's lines and alignment** (`examples/align`): `TextView(text,
  size, color, centered, maxLines, alignX, alignY)` breaks its text at
  '\n' and, where the parent's width is less than the text's, between
  words (spaces between them as one; a word wider than a line between
  its characters); `MaxLines` (0: all) cuts it, the last line ending in
  "…"; it is as wide as its widest line (`LineCount`, `Line(i)`).
  `AlignX` puts each line in the box's width and `AlignY` the lines in
  its height, -1 (left / top) .. 0 (middle) .. 1 (right / bottom):
  Android's gravity, Flutter's TextAlign (`Centered`: `AlignX` 0). A view
  inside a larger box: `Align(child, x, y)` / `Center` / a `Stack`'s.
- **Focus, keys, text input** (`examples/input`): a `Focusable` view
  takes the keys after `RequestFocus()` (`Focused`, `OnFocusChanged`,
  `ClearFocus()`, `View.Window`); a key (what -1: a character, or
  `Input.KeyBackspace` / `KeyTab` / `KeyEnter` / `KeyEscape` / `KeyLeft` /
  `KeyRight` / `KeyHome` / `KeyEnd` / `KeyDelete`; a console's CR and DEL
  as Enter and Backspace) goes to its `OnKey(key)` first; not taken, Tab
  moves the focus to the next focusable view in the tree's order
  (Shift+Tab back), Enter or a space clicks the view with it, the rest go
  to `Window.Handler`. More keys: `KeyUp` / `KeyDown` / `KeyPageUp` /
  `KeyPageDown`; modifiers in the bits above the key: `Input.Shift`,
  `Ctrl`, `Alt` (`Code(key)`, `HasShift`, `HasCtrl`, `HasAlt`; a
  character comes shifted already, Ctrl+C as `'c' | Input.Ctrl`).
  `TextField(text, hint, size, onChanged, onSubmit, maxLines, minLines)`:
  text to edit (a tap focuses it and puts the caret there; `Text`,
  `Caret`, `Hint`; a blinking caret; Enter submits and lets the focus
  go). The selection (`SelectionStart` / `End`, `SelectedText`,
  `Select`, `SelectAll`): Shift with the moving keys, Ctrl+A, a double
  tap or a long press on a word (the finger then moves its end); Ctrl
  with Left / Right / Backspace / Delete: by words; Ctrl+X / C / V and
  the toolbar over a selection (`TextToolbar`, a `Window.ShowPopup`: Cut,
  Copy, Paste, Select all) through the `Clipboard` (`Clipboard.Text`,
  `HasText`: every app's, 64 KiB). Android's handles (`TextHandle`,
  popups too): one under each end of a selection made by a touch, each
  dragged moves its end; a tap puts one under the caret (gone after
  4 s idle) that drags it, a tap on it shows Paste / Select all; a long
  press not on a word (past a line's end, under the text) puts the
  caret there with Paste / Select all; typing or the keys' moves take
  them away. `MaxLines` 1 (the default): one line,
  scrolled sideways; more (0: no limit): lines broken between words,
  Enter a new line, Up / Down / Page Up / Down, the box from `MinLines`
  to `MaxLines` lines, then scrolled. A view's `RequestRectangle` asks a
  ScrollView around it to scroll the rectangle in sight; the window does
  it for the focused view (`RequestVisible`: a TextField's caret line)
  after each layout, so it stays above the soft keyboard. While a view that `WantsKeyboard` has the focus the window
  shows its `Keyboard` at the bottom (letters with Shift (held, or
  tapped twice quickly: caps lock, "CAPS", until tapped again;
  `HoldKey`), a page of
  digits and signs, Del (held: it repeats, `RepeatKey`), Enter; it
  slides in) and lays the tree out above
  it (`Window.SoftKeyboard` false: none, `KeyboardShown`). The keyboard
  edits the focused view's text through its `InputConnection` (Android's;
  `View.OnCreateInputConnection`, a TextField's itself, null for a
  password: keys then): the word being typed (letters, digits, `'`, `_`)
  is composed (`SetComposingText`: underlined in the field, replaced as
  it grows, Del takes from it), a space, a sign or Enter finishes it
  (`FinishComposingText`) and goes as a key; anything else that edits
  the text or moves the caret (a key from elsewhere, a touch, a handle,
  Cut / Paste, `Text`, the focus going) ends the composing, the word
  left as it is, and tells the window (`Window.InputChanged`). A strip
  over the keys shows the word and up to two words that begin with it
  among those the keyboard learned (words it finished, the field's text
  before the caret as it gets the keyboard; for the window's life, the
  newest first, capitals typed capitals shown): a tap commits it
  (`CommitText`) with a space after. `Enabled`
  false: a view takes no taps or keys and shows at `View.DisabledAlpha`
  (0.38) of its alpha (its node's).
- **Snackbar** (Material's; `examples/errors`): `Snackbar.Make(view,
  text, duration).SetAction(text, onClick).Show()`: a dark box at the
  bottom of the window `view` is in (over the content, above the soft
  keyboard, at most `Snackbar.MaxWidth` wide, centered), a line or two of
  text and at most one action; it comes up and fades in and goes after
  `Duration` (`Snackbar.Short` 1.5 s, `Long` 2.75 s, `Indefinite`: on
  `Dismiss()` or its action); one at a time in a window (a new one takes
  the place of the one showing; `Window.ShownSnackbar`), `OnDismissed`.
  As Android's it isn't a view: it shows one (`View`, a `SnackbarView`).
  The system's notices come as `Input.Notice` (what -7, the text, arg
  its kind): a `Window` shows `NoticeText` as a snackbar and
  `NoticeError` (a title, a line, the reason) as an error dialog: when an
  app stops by a fault or an exception no one catches, the app in front
  then shows `Dialog.Error(<label> has stopped, <the reason>)`.
- **Dialog** (Android's AlertDialog; `examples/dialogs`): `new
  Dialog(view, title, message, content)` with
  `SetPositiveButton(text, onClick)` / `SetNegativeButton` /
  `SetNeutralButton` (each dismisses it after its `DialogHandler`),
  `Show()`, `Dismiss()`, `Cancel()`: a card in the middle of the window
  over a scrim that dims it and takes its touches (above the soft
  keyboard; dialogs over dialogs). The user cancels it by a tap on the
  scrim or Escape: `Cancelable` false stops both,
  `CanceledOnTouchOutside` false only the tap, `ShouldCancel` (a
  `CancelHandler` returning bool) may refuse each time (unsaved changes:
  it can ask in a second dialog and `Cancel()` from there); a refused
  cancel makes the card pulse. `OnCancel`, `OnDismiss`. While it shows,
  the keys are its (the focus leaves the content and comes back after;
  Tab among its views; the window's `Handler` gets none);
  `Window.TopDialog`. As Android's it isn't a view: it shows one (`View`,
  a `DialogView`). The standard ones have an icon over a centered title
  (`DialogIcon`: `Error` a white cross on red, `Warning` a ! on an amber
  triangle, `Info` an i on blue, `Success` a check on green, `Question` a
  ? on indigo; `icon:` / `Icon` on any dialog): `Dialog.Error(view,
  title, message)`, `Warning`, `Info`, `Success` (with an OK) and
  `Dialog.Ask(view, title, message, yes, onYes, no)`; shown by `Show()`.
- **Gestures** (`examples/gestures`): `GestureDetector(child, onTap,
  onDoubleTap, onLongPress, onScale)` (Flutter's GestureDetector,
  Android's GestureDetector and ScaleGestureDetector) wraps a child that
  gets its touches as ever while it watches them: a tap (lifted within
  the slop; with `OnDoubleTap` set it waits `Gesture.DoubleTapTimeout`,
  300 ms, for a second), a double tap (a second tap 40-300 ms after the
  first, within 100 px), a long press (held still
  `Gesture.LongPressTimeout`, 500 ms: the child's touch is cancelled, the
  touch claimed), a scale (`OnScaleStart`, `OnScale(scale, focalX,
  focalY)`: the span between two fingers over the first, `OnScaleEnd`).
  `X` / `Y` say where during a handler. A view inside that claims the
  touch keeps it. Fingers past the first: the `Window` gives them, while
  the first is down, to `View.DispatchPointer(action, finger, x, y)`
  down the first finger's path (a group asks the child the first finger
  is on, then its own `OnPointer`), as Android's pointer down / up.
- **Controls and pictures** (`examples/widgets`): `CheckBox(text, value,
  onChanged, size, padding, color)`, `Switch(...)` the same and
  `RadioButton(text, group, value, size, padding, color)` are
  `CompoundButton`s (a `TextView` with a mark before its text: `Checked`,
  `OnChanged`, a `CheckHandler`: `void (bool value)`, called whenever
  `Checked` changes, `Color`, `Toggle()`; a mark of one's own overrides
  `DrawMark(canvas, x, y, width, height)` and `MarkWidth()`). A
  `RadioGroup(value, onChanged)` is the choice among the buttons made with
  it (not a view): `Value` is the chosen button's value, `OnChanged` a
  `SelectHandler`: `void (int value)`. `Slider(value, min, max, onChanged,
  steps, thumb, color)`: `Value` (`OnChanged`, a `ValueHandler`: `void
  (float value)`), `SetRange(min, max)`, `Dragging`; a tap puts the thumb
  there, a finger past the touch slop sideways drags it and claims the
  touch (inside a `ScrollView` the list then stays; a scroll that starts
  first leaves the value). `ProgressBar(value, height, color, trackColor)`:
  `Value` 0 .. 1. `Divider(thickness, color, indent, vertical)`.
  `ImageView(image, fit, width, height)` (`Source`, `Fitting`) shows an
  `Image` by a `Fit` (Flutter's `BoxFit`: `Contain`, the default, `Cover`,
  `Fill`, `None`, `ScaleDown`), as large as the picture or as `width` /
  `height` say (one given: the other by the picture's shape), smaller with
  its shape kept where there is less room.
- **Animation** (`lib/Animation.fr`, `examples/animation`): a view is
  moved, sized, turned and faded without drawing it again, by properties
  of its render node (Android's view properties): `TranslationX` /
  `TranslationY` (pixels from its place in the layout; alone, to the
  nearest pixel), `ScaleX` / `ScaleY`, `Rotation` (degrees clockwise)
  about the pivot (`PivotX` / `PivotY`, -1 .. 1 across the box, 0 the
  middle), `Alpha` (0 .. 1: times the alpha of each thing it draws, no
  layer, so where two overlap the one under shows through), all with what
  is inside it. The layout doesn't know (the box stays, and a parent
  still cuts its children to its own box); touches do: a view is hit
  where it is drawn (`Contains`, `LocalX`, `LocalY`). `view.FadeTo(alpha,
  duration, curve, onEnd)`, `SlideTo(x, y, ...)`, `ScaleTo(scale, ...)`,
  `RotateTo(degrees, ...)` animate them from what they are (300 ms,
  `Curves.FastOutSlowIn` unless given) and return the `Animator`; a new
  one of a kind takes over from the last. `Animator(from, to, duration,
  onUpdate, curve, delay, repeat, reverse, onEnd)` (Android's
  `ValueAnimator`) is any value over time: `Start()` (returns it),
  `Cancel()` (stops where it is, no `OnEnd`), `End()` (to its end at
  once), `Running`, `Value`; `OnUpdate` (a `ValueHandler`) gets each
  frame's value, the last one `To`; `Repeat` more runs (-1: until
  cancelled), with `Reverse` every other one back. A running animator
  keeps the looper busy, so the app alive. `Curve.At(t)` takes time 0 .. 1
  to progress (Flutter's curves, the same numbers): `Curves.Linear`,
  `Ease`, `EaseIn`, `EaseOut`, `EaseInOut`, `FastOutSlowIn`, `Decelerate`,
  `Accelerate`, `Overshoot`, `Anticipate`, `BounceOut`, `BounceIn`,
  `ElasticOut`; `new Cubic(x1, y1, x2, y2)` (CSS's cubic-bezier),
  `Bounce`, `Elastic(period)`, `Flipped(curve)`, or a subclass.
  `Animator.MixColor(from, to, t)` is a color between two. Frames:
  `Looper.PostFrame(action)` runs with the next frame's work (Android's
  `Choreographer`): everything posted until then together, a frame's time
  (16.7 ms; on the board the display's, at its vsync) after the last such
  turn, before the window draws; none while the app's window isn't on the
  screen (what was posted runs when it is again); a step
  posts itself again from there (`ScrollView`'s fling does). In the
  widgets: a `Switch`'s thumb slides, `ProgressBar.AnimateTo(value,
  duration)`, `ProgressBar.Indeterminate`; a `CompoundButton` subclass
  hears of a change in `CheckedChanged()`. `Math.Sin` / `Cos` (radians),
  `Math.Pi`, `Math.Floor`.
- **Closures:** as C#, a lambda captures variables, not values: captured
  locals and parameters live in an environment object per scope (one per
  loop pass), shared by every lambda that uses them; `this` is captured too.
  A lambda / method group compiles to a class `Outer<lambdaN>` deriving from
  the delegate, so calling one is a virtual call.
- **Type tests:** `e is T` (bool; false for null), `e as T` (null when not a
  `T`), `(T)e` (an upcast is free; a downcast is checked and faults with
  `InvalidCast`, null passes). Casting between unrelated classes is a compile
  error.
- **Methods:** no overloading (a name is unique along the class chain,
  except overrides). Calls: `F()` (own or inherited; static or on `this`),
  `obj.F()`, `Class.F()` (static), `base.F()`. `extern` methods (no body) are
  natives implemented by the host, resolved by `Class.Method` at load;
  an app's own are bound to its package's native libraries
  (`lib/*.so`, its `native/` crate: the function
  `fr_Namespace_Class_Method`, docs/plan.md "Native libraries"), on the
  board in user mode only.
- **Optional and named arguments:** a parameter may have a default,
  `int F(int a, int b = 2, string s = null)`: a constant of its type (a
  number, also negative, a char, a string, `true`, `false`, `null`; an int
  for a `float`), and every parameter after one that has a default has
  one too. A call may leave such parameters out, and may give arguments by
  name, `F(1, s: "x")`, `new Box(height: 2, width: 3)`, `: base(width: w)`,
  `"abc".PadLeft(pad: '.', width: 5)`: the positional ones first, then the
  named ones in any order. The arguments are evaluated in the parameters'
  order (not, as in C#, in the order written). The names and defaults are
  the declaration's that the call's static type finds (an override's own
  aren't used through a base reference); a library's are in its module,
  so they work across packages. Delegates are called by position.
- **Statements:** `int x = e;`, `var x = e;`, `T x;` (zero / null),
  assignment and `+= -= *= /= %= &= |= ^= <<= >>= >>>=`, `++` / `--` (prefix,
  postfix; on locals, fields and elements; `+=` also on strings), calls,
  `new`, `if` / `else`, `while`, `for`, `foreach (T x in e)` (`var` too;
  over an array or a string's bytes; `e` is evaluated once), `break`,
  `continue`, `return`, blocks. A non-void method must return on every path.
- **Expressions:** `+ - * / %` (int: C# truncating division, `/` and `%` by
  zero fault; float: IEEE, no fault), `& | ^ ~ << >> >>>` (ints), comparisons,
  `== !=` on objects and arrays (identity), on strings (contents), `&& || !`
  (short-circuit), `?:`, field access chains, `a[i]`, `new C(args)`,
  `new T[n]`.
- **Null-conditional and coalescing:** `a?.b`, `a?.M(args)`, chains
  (`a?.b?.C().d`): as C#, when an object before a `?.` is null the whole
  chain is null and the rest of it (arguments too) isn't evaluated. With
  no nullable value types the chain's value must be a reference (`p?.x`
  of an `int` is an error) unless `??` follows it: `s?.Length ?? 0`. As
  a statement anything goes (`OnChanged?.Invoke(x);`, a result dropped).
  `a ?? b`: `a` unless it's null (or its chain gave out), else `b`,
  evaluated only then; `b` must be assignable to `a`'s type; under `||`,
  over `?:`, from the right (`a ?? b ?? c`). Assigning through a chain
  (C# 14): `a?.b = v`, `a?.b.c[i] += v`, `a?.OnTap += h`: when an object
  in it is null nothing of the assignment runs (`v`, the index neither);
  its value is a `?.` chain's (`(a?.v = 1) ?? -1`); `++` / `--` aren't
  allowed there, as in C#. `a?[i]` is a `?.` for an element (`b?.kids?[0]
  ?.arr?[0] ?? -1`; the index isn't evaluated when `a` is null).
  `a ??= b`: `b` (evaluated only then) into `a` when `a` is null, on any
  place of a type that can be null (a property's setter runs only then);
  its value is `a`'s afterwards; `a?.b ??= c` too.
- **Memory:** garbage collected (precise mark-compact, per process). No
  `free`.
- **Exceptions** (C#'s, `examples/errors`): `throw e;` (an `Exception`:
  `Ferrite.Exception` or a subclass; null throws a
  `NullReferenceException`), `try { } catch (T e) { } catch (T) { }
  catch { } finally { }` (a `catch` or a `finally` at least; the first
  `catch` whose class takes it; `throw;` in a `catch` throws its exception
  again). A `finally` runs however its `try` is left: at its end, after a
  `catch`, on `return` (the value as it was before), `break`, `continue`,
  or an exception going on; it may not be left by `return`, `break` or
  `continue` itself. An exception no `catch` takes ends the process
  (`uncaught Class: message in Method at pc`). The framework has
  `Exception` (`Message`, given or its class's), `ArgumentException`
  (`ArgumentNullException`, `ArgumentOutOfRangeException`),
  `InvalidOperationException`, `NotSupportedException`,
  `NotImplementedException`, `ArithmeticException`, and those the VM throws
  for its faults: `NullReferenceException`, `DivideByZeroException`,
  `IndexOutOfRangeException`, `InvalidCastException`, `OverflowException`
  (a negative array size, `byte.Parse` out of range), `FormatException`
  (`int.Parse`, a number format). No stack trace yet, no `when`, no
  `using`.
- **Faults:** a stack overflow, running out of memory (and a bad access,
  a missing permission) end the program (`FaultAt`: method + pc); they
  aren't exceptions.

## Next

- The framework loaded once and shared by all processes (the boot image);
  permissions granted by the user at install, not just declared.
- Generics; a stack trace in an exception.
- Several compile errors per run, warnings.
