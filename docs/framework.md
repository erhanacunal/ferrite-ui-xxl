# The framework

What `lib/*.fr` (namespace `Ferrite`, package `ferrite.framework`) gives an
app: the looper, processes and their messages, the system's services, the
screen, sound, HTTP, and the views. The language itself is in
[language.md](language.md); how the device runs it, in
[how-it-works.md](how-it-works.md). Each part names the example that shows
it (`examples/<name>`).

The framework is a library module like any other, linked to every app at
load. A few of its methods are `extern`: the VM or the host implements them
(resolved by the class's full name and the method's).

The exceptions (`lib/Exception.fr`: `Message`, `StackTrace`) and
`IDisposable` (`lib/Disposable.fr`, what `using` disposes) are the
language's: [language.md](language.md), "Exceptions and faults".

- [The looper](#the-looper), [Messages from outside](#messages-from-outside),
  [Shared memory](#shared-memory), [Binder](#binder)
- [The system's services](#the-systems-services), [Packages](#packages),
  [Notifications](#notifications), [Battery and device](#battery-and-device)
- [The screen](#the-screen-before-views), [Images](#images),
  [Drawing](#drawing-shapes-paths-clips-the-matrix), [Touches](#touches),
  [Sound](#sound), [HTTP](#http), [JSON and XML](#json-and-xml), [Files](#files),
  [Storage](#storage), [SQLite](#sqlite), [Collections](#collections),
  [Threads](#threads)
- [Views](#views), [Layout](#layout), [Scrolling and gestures](#scrolling-and-gestures),
  [Layers](#layers), [Springs, ripples, layout changes](#springs-ripples-layout-changes),
  [Text's lines and alignment](#texts-lines-and-alignment),
  [Focus, keys, text input](#focus-keys-text-input), [Snackbar](#snackbar),
  [Dialog](#dialog), [Gestures](#gestures),
  [Controls and pictures](#controls-and-pictures), [Animation](#animation)

## The looper

An app's `Main()` may return with work posted, which then runs one at a
time on the app's thread: `Looper.Post(action)`, `Looper.PostDelayed(ms,
action)` (an `Action`: a lambda or a method group), by time then posting
order. The app ends when nothing is left to run or wait for, or once the
running method returns after `Looper.Quit()` (what's posted is dropped). A
fault ends the app. The queue is the VM's (posted actions are roots);
while it waits, the app takes no CPU (`Vm::resume` returns `Slice::Wait`).
`PostDelayed` counts from when it is called, so a handler re-posting
itself drifts by its own lateness (as Android's `postDelayed`).
`examples/clock`.

`Looper.PostMicrotask(action)` (Dart's `scheduleMicrotask`): once the
running method returns, before the looper's next message, in order (one
posted by a microtask too); what an `await` goes on with.

## Tasks: `async` and `await`

`lib/Task.fr` (docs/language.md, "`async` and `await`"). `Task` (C#'s,
Dart's `Future`): `IsCompleted`, `IsCompletedSuccessfully`, `IsFaulted`,
`Error`, `GetResult()` (its exception thrown), `ContinueWith(Action<Task>)`
(a microtask once it completes); `Task<T>`: `Result`. Completed once, by
hand too: `Complete()`, `SetResult(value)`, `SetException(e)` (C#'s
TaskCompletionSource, Dart's Completer; a second time an
`InvalidOperationException`). A task is the looper's thread's: complete
it there (another thread: `Looper.Post`). `Task.Delay(ms)`,
`Task.Yield()` (done after what is due now), `Task.Completed()`,
`Task.FromResult(v)`, `Task.FromException(e)`, `Task.WhenAll(tasks)` (the
first failure its), `Task.WhenAny(tasks)` (a `Task<Task>`),
`Task.Run<T>(func)` (on a `Thread`, its outcome posted to the looper).
`await` saves the method's frame in a `Continuation` (the VM's `suspend`)
and gives it to the task (`OnCompleted`); `Continuation.Resume()` makes it
a microtask, once. The VM keeps a continuation's method and pc by its
handle (`Vm::suspended`, gone with the object), its registers in its own
arrays. Lang tests `async_*`.

## Threads

`Thread.fr` (docs/threads.md): `new Thread(action, name)` (or a subclass
overriding `Run()`), `Start()` (once; 64 threads at most in a process:
`InvalidOperationException`), `Join(ms = -1)` (whether it ended; a thread
not started: true), `IsAlive`, `Id` (the main thread's 1), `IsDaemon`
(set before `Start`: it doesn't keep the app alive), `Name`;
`Thread.Sleep(ms)` (by the looper's clock: the sim's its own),
`Thread.Yield()`, `Thread.CurrentId()`. The threads take turns on the
process's one core with the looper's (green threads: a thread gives the
core up when it waits, or after 10 000 instructions), so a long piece of
work on one keeps the looper answering, but isn't done sooner (on the
board each gets ~10 ms at a time: the runtime's clock). The app lives while a thread that isn't a daemon runs, until `Looper.Quit()`;
an exception a thread doesn't catch ends it. `Looper.Post` from a thread
runs the action on the looper's (Android's `runOnUiThread`); drawing, the
screen and views' nodes are the looper's alone: another thread's
`InvalidOperationException` (measuring the screen and text, decoding
images: anyone's). A two-way Binder transaction
only on the looper's thread (another's: refused, as a native's call).

`Lock` (C# 13's `System.Threading.Lock` with `Monitor`'s `Wait` and
`Pulse`, Java's `ReentrantLock`): `Enter()` (waits while another thread
holds it), `TryEnter()`, `Exit()` (`InvalidOperationException` if the
thread doesn't hold it), `IsHeldByCurrentThread`; taken again by its
holder, counted. `Wait(ms = -1)` lets go of it till another thread
`Pulse()`s (the one waiting longest) or `PulseAll()`s, or `ms` pass,
then takes it again: whether it was pulsed. `lock (l) { ... }` takes it
for a block (docs/language.md §6). Lang tests `threads_*`.

`Concurrent.fr`, namespace `Ferrite.Concurrent` (`using
Ferrite.Concurrent;`), on `Lock`; every wait a time in ms (below 0: as
long as it takes): `HandlerThread` (Android's: a thread with a loop of
its own; `Post` / `PostDelayed` (false once it quits), `Remove(action)`,
`Quit()` (what is posted dropped), `QuitSafely()` (what is due now runs
first); it keeps the app alive till it quits), `Handler(thread = null)`
(posts to a `HandlerThread`, or to the looper from any thread;
`RemoveCallbacks(action)`), `Executor(threads = 2)` (Java's
ExecutorService: `Execute(action)`, `Submit(func)`: a `Future<T>`,
`Shutdown()`, `IsShutdown`, `AwaitIdle(ms)`; its threads made as work
comes and gone when none is left), `Future<T>` (`Get(ms)`: the result, the
work's exception as an `ExecutionException` (`Cause`), a
`TimeoutException`; `Cancel()` before it runs, `IsDone`, `IsCancelled`;
`ContinueWith(done, failed)` on the looper), `CountDownLatch(n)`
(`CountDown`, `Wait(ms)`, `Count`), `Semaphore(initial, max = 0)`
(`Wait(ms)`, `Release(n)`, `CurrentCount`), `BlockingQueue<T>(capacity =
0)` (`Add(x, ms)`, `Take(ms)`, `Poll(fallback)`, `Count`).

`Isolate.fr` (Dart's isolates, web workers; docs/threads.md, steps
12-13): `Isolate.Start(name, onMessage = null)` runs class `name` of the
app (its full name; a constructor of no arguments and `void Main()`, as
`Program`; else `ArgumentException`; 8 at once) in a VM of its own: its
own objects, looper and threads, the program shared. On the board it is
a kernel thread of the process, on the other process core: code that
runs at the same time as the app's (on the tablet two isolates count
primes 1.77 times as fast as the looper alone). Nothing is shared but
messages, copied: `Send(what, arg = 0, text = null)` to the handler it
sets (`Looper.SetHandler`; false once it has ended, or 1024 waiting),
`SendShared(what, arg, text, memory, writable = true)` with a
`SharedMemory` (the same bytes on both sides; `Isolate.Received()` in
the handler), and back `Isolate.SendToParent(what, arg, text)` /
`SendSharedToParent` (false outside an isolate) to `OnMessage` on the
app's looper. It ends as an app does (nothing left that may come,
`Looper.Quit()`), by a fault or an exception it doesn't catch, or by
`Stop()` (where it is, a loop too): `OnExit(error)` on the looper (null:
by itself; else the fault, or "stopped"), `HasExited`, `Error`;
`IsAlive`. The app lives while an isolate of its runs; one that ends
stops its isolates. `Isolate.Inside()`. In an isolate: no drawing,
views, HTTP or Binder (`InvalidOperationException`), nor the app's
native libraries (on the board); its own threads switch only where they
wait. Without a thread for it (the sim, `fr run`, the tests) the app's
looper runs it in turns of 20 000 instructions. Lang tests
`isolates_*`, `examples/isolates`.

## Messages from outside

`Looper.SetHandler(handler)` (a `MessageHandler`: `void (int what, int
arg, string text)`) receives messages sent to the app, run on the looper
like posted work (in arrival order, after what is already due); with a
handler set the app waits for them instead of ending (until `Quit()` or
`SetHandler(null)`). `Process.Send(pid, what, arg, text)` sends one to a
process (`true`: taken), `Process.Id()` is the app's own pid. `what` /
`arg` are the sender's; the system's: `what` -1 a key (`arg` its
character). Sources: other processes, `fr send` (`POST /api/send`), the
board's console keys (to the newest process), a local `fr run`'s stdin
lines (`what` 0). `examples/echo`, `examples/ping`.

## Shared memory

`SharedMemory.fr`, Android's SharedMemory / ashmem.
`SharedMemory.Create(size)` (1 byte to 64 MiB, rounded up to 4096; zeroed;
null out of range), `Size`, `Writable`, `GetByte` / `SetByte`, `GetInt` /
`SetInt` (at a multiple of 4, little-endian; a write seen after every
write before it: a flag the other process waits on), `Read` / `Write` (a
`byte[]`'s span), `ReadInts` / `WriteInts` (an `int[]`'s).
`Process.SendShared(pid, what, arg, text, memory, writable)` sends it with
a message (to read and write, or only to read; what a process may only
read it gives only to read); the handler takes it by `Process.Received()`
(null: none, or taken). Nothing is copied: on the board in user mode the
kernel maps the same pages into both processes; elsewhere (`fr run`, the
sim, a VM in the kernel) the bytes are in the heap, given between the
sim's processes, to itself only otherwise. Out of range:
`IndexOutOfRangeException`; writing one given only to read: the app stops
(`PermissionDenied`, as a write to a page mapped read only). Its memory
goes when no object in any process has it (`Vm::regions`, dropped after
the collection that frees one). `examples/ping` / `echo` (a megabyte of
ints summed by the echo where it is); the lang test `shared_memory`, the
golden `shared_memory_between_processes`.

## Binder

`Binder.fr`, Android's. A service is a `Binder` subclass whose
`OnTransact(int code, Parcel data)` returns the reply (null: an empty
one), published by `ServiceManager.Add(name, binder)` (the name its
package's id, or the id, a dot and more; false if taken) and reached by
`ServiceManager.Get(name)` as an `IBinder` (another process's: a
`BinderProxy`; its own: the `Binder` itself; null: none). `Transact(code,
data)` waits for the reply as Android's does: nothing else of the looper's
runs meanwhile, but transactions that come to the process do (on top of
the waiting call: a callback from the service, even while it serves this
call); `TransactOneway` doesn't wait. `Parcel`: `WriteInt` / `Bool` /
`String` / `Bytes` / `Binder` and the `Read*` in the same order (`Rewind`;
past its end a `RemoteException`); a `Binder` written reaches the other
side as its proxy, coming back as itself. `Binder.CallingPid()` the
process whose transaction is served. What `OnTransact` throws reaches the
caller as a `RemoteException` (the exception's class and message); a
service whose process has ended: `DeadObjectException`, `IsAlive` false,
and `BinderProxy.LinkToDeath(action)` posts `action` (Android's
DeathRecipient). A process waits while other processes hold its binders or
it has a death link. A native's call into the VM can't wait for a
transaction (a `RemoteException`). `examples/service` / `client`; the lang
test `binder_local`, the golden `binder_between_processes`.

## The system's services

`System`, with the permission `apps` (a launcher and the status bar's
buttons): `System.Apps()` the package ids of the apps there are to start,
`System.Label(id)` one's label, `System.Start(id)` starts it (or puts it
in front if it runs: its pid, -1 none), `System.Front(pid)` a window in
front, `System.Home()` the launcher in front, `System.Recents()` the
recent apps (again: back). Without a system (a local `fr run`) there are
no apps. `examples/launcher`, `examples/statusbar`. `System.Apps()` and
`Label` are the PackageManager's (below).

## Packages

`PackageManager`, Android's (`lib/PackageManager.fr`): `GetPackageIds()`,
`GetPackageInfo(id)` (a `PackageInfo`: label, version, app or library,
window, permissions, requires, system / installed (`IsUpdate`: both), its
size, its data's size and files, the pids it runs as; null: no such
package), `GetInstalledPackages()`, `GetLaunchableApps()`. With the
permission `packages`: `Uninstall(id)` (null, or why not: a system
package, one another requires; an update goes back to the image's),
`ClearData(id)`, `ForceStop(id)` (how many processes),
`SetPermission(id, name, allowed)` (the user's choice: recorded, the app
stopped; not a system image package's), never on the caller itself.
`PackageInfo`'s `Permissions` come with their `Reasons` (the manifest's,
for the user: `ReasonFor(name)`), `Granted` (`IsGranted(name)`) and
`Asked`; `Unasked` those the user wasn't asked about.
`PackageManager.StartApp(view, id)` (`apps` and `packages`: a launcher's
way) asks for those first in a dialog over `view`'s window, each with
its reason ("Allow", "Don't allow"; canceled: not started), then starts
it. `Permission.Title(name)` says what one lets an app do ("Use the
internet"). Every process hears of a package installed or removed:
`Input.IsPackagesChanged(what)`, its id the text (the launcher lists its
apps again).

## Notifications

`Notifications`, Android's NotificationManager (`lib/Notifications.fr`),
with the permission `notifications` (the user allows it; without it
nothing shows): `Notify(id, title, text)` shows one (`true`: shown; one of
the app's own with the same id replaced, put first again; at most 24 an
app, a title of 256 bytes, a text of 1024, longer cut), `Cancel(id)`,
`CancelAll()`. The system keeps them (the board's `process.rs`, the sim's
own: `ferrite_vm::notify`) until the app cancels one, the user dismisses
or opens it, or the app is force-stopped or removed; not across a
restart. Every process hears when they change:
`Input.IsNotificationsChanged(what)` (`arg` how many). The user opens one
from the status bar's panel: it goes, its app comes in front (started if
it doesn't run) and its handler gets `Input.NotificationOpened` (`arg`
the id). `examples/notify`; golden test `notifications`.

The status bar's side (the permission `windows`; Android's
NotificationListenerService and SystemUI): `Notifications.Active()` (a
`Notification`: `App`, `Id`, `Title`, `Text`, `When`; newest first),
`Open(n)`, `Dismiss(n)`. Its window is the screen's size and the system
shows only its top: `StatusBar.Height` (the strip, in units) normally,
`StatusBar.Expand(rows)` more of it (its panel pulled down; the window
manager's `expand_bar`, a FIMD window of that height on the board). The
home key, the recent apps and back (while it is open) send it
`Input.CollapsePanels`. `examples/statusbar`: the bell and the count on
the strip, the panel pulled down from it (or a tap on the bell): a tap on
a card opens it, its × dismisses it, Clear all; dragged back up, or by
its handle. Over the notifications (on their left on a wide screen,
Android's split shade) its quick settings: the brightness, tiles for the
Wi-Fi, the sound (muted, and back to where it was), Stay awake and the
battery's percentage, the gear to Settings; golden test
`quick_settings`.

The power (`PowerManager`, Android's, the permission `power`):
`PowerOff()`, `Restart()` (true: it will be, the settings saved first; a
host without a device: false). The power key held half a second (the
screen on) sends the status bar `Input.PowerMenu`: its power menu over
the whole screen (Android's global actions: Power off, Restart; a tap
beside them or back closes it). Golden test `power_menu`; `fr sim`'s F4.

The device's settings (`Settings`, the permission `settings` to change
one): `Brightness`, `Volume`, `StayAwake`, `ScreenTimeout`,
`BatteryPercent`, `Dns`, `Gpu`, `WifiEnabled`. The WiFi (`Wifi`, Android's
WifiManager): `Enabled` / `SetEnabled(on)` (off: the network left and
kept, not joined; joining one turns it on; on the board the HTTP API goes
with it), `State`, `Ssid`, `Scan`, `Networks`, `Connect`, `Forget`.

## Battery and device

The battery (`Battery`, Android's BatteryManager): `Level`, `Millivolts`,
`Status` (`Discharging`, `Charging`, `Full`, `Fault`, `Unknown`),
`IsPlugged`, `History(charging)` (a sample every `SampleMinutes`, a day),
`MinutesLeft()`. The device: `Device.Model`, `Cpu`, `CpuMhz`, `Gpu`,
`Firmware`, `Uptime` (seconds), `MemoryTotal` / `MemoryHeap` /
`MemoryUsed` (KiB). The storage's size and what is free:
`Device.StorageTotal` / `StorageFree` / `StorageSystem` (KiB).

## The screen (before views)

`Screen.Clear(color)`, `Screen.FillRect(x, y, w, h, color)` (0xAARRGGBB as
on Android: 0xFF.. opaque, a lower alpha blended; clipped) record a frame,
`Screen.Show()` hands it to the display, which shows the foreground app's
latest (the newest app that has shown one); `Screen.Width()` / `Height()`:
the app's window (an app's: the screen; the status bar's: its strip).
`Screen.Inset(edge)` (0 left, 1 top, 2 right, 3 bottom; `InsetLeft()`,
`InsetTop()`, ...) is how much of the window's edge the system covers (the
status bar along an app's top); a message `Input.Insets`
(`Input.IsInsets(what)`) comes when they change, and `Window` keeps its
content inside them. `Screen.DrawText(x, y, text, size, color)` draws text
in the default font (Roboto, FreeType, anti-aliased) at `size` pixels per
em, its baseline from (x, y); `Screen.TextWidth(text, size)`,
`TextAscent(size)`, `LineHeight(size)` measure (`examples/text`).

## Images

`Image.Load(name)` decodes a PNG, JPEG or GIF of the package's `res/` (a
library's too; null if missing or unreadable), once, in software
(`Image.FromBytes(data)` one from bytes);
`image.Width` / `Height`; `Screen.DrawImage(image, x, y)` draws it,
`Screen.DrawImageScaled(image, x, y, w, h)` stretched (nearest pixel), its
alpha blended. The pixels go when the `Image` is unreferenced (collected);
a frame keeps what it draws (`examples/gallery`).

An animated GIF (Android's AnimatedImageDrawable) shows one frame at a
time: `image.Frame` (get / set, 0 .. `FrameCount - 1`; any other picture
has one frame), `FrameDelay(i)` in milliseconds (browsers' 100 for a delay
under 20), `LoopCount` (how many times it plays again; 0: for ever),
`Duration` (one play). The frames are composed as browsers do (each
frame's box, its transparent colour, what is left of it: kept, cleared,
the one before put back) one after another as they are asked for, from
the last one composed (going back: from the first); only the GIF's bytes
and its screen are kept, not every frame (`crates/image`'s `Gif`, the VM's
`Vm::gifs`). An `ImageView` plays one by itself while it is drawn
(`Animating`, on unless said), by the looper's clock from when it was
first drawn; not drawn, it asks for nothing (`examples/gif`).

## Drawing: shapes, paths, clips, the matrix

A frame is the whole picture. Shapes are as Android's Canvas (float pixels,
anti-aliased): `Screen.DrawRect` / `DrawRoundRect(l, t, r, b, rx, ry)` /
`DrawCircle` / `DrawOval` / `DrawArc(l, t, r, b, start, sweep, useCenter)`
/ `DrawLine(x0, y0, x1, y1)`, each with a `Paint`: `Color`, `Alpha`,
`Style` (`Paint.Fill`, `Stroke`, `FillAndStroke`), `StrokeWidth` (0 a
hairline), `StrokeCap` (`Paint.CapButt`, `CapRound`, `CapSquare`),
`StrokeJoin` (`Paint.JoinMiter`, the default: a corner whose miter is
longer than 4 half widths is cut; `JoinRound`, `JoinBevel`), `Shader`
(`new LinearGradient(x0, y0, x1, y1, colors, positions or null)`, clamped,
times the paint's alpha). `Screen.ClipRect(l, t, r, b)` cuts what follows
(rounded to pixels), `Save()` / `Restore()` take the clip and the matrix
back; a `Clear` under a clip fills the clip. The matrix, as Android's
Canvas: `Screen.Translate(dx, dy)`, `Scale(sx, sy)`, `Rotate(degrees)`
(clockwise, about (0, 0); `ScaleAt(sx, sy, px, py)` and `RotateAt(degrees,
px, py)` about a point) change where everything drawn after them lands, in
its own coordinates (the last one called acts first), a `Clear` apart:
shapes, paths and their gradients exactly (a stroke's width scales, a
hairline stays one pixel), `FillRect`, text (at the size the matrix makes
it; turned, its glyphs are resampled), images (off the pixel grid or
turned: bilinear, edges anti-aliased); a `ClipRect` under a `Rotate` cuts
to the turned rectangle (`examples/matrix`). `Screen.ClipPath(path)` /
`Canvas.ClipPath` cut what follows (till the `Restore` of what was saved
before) to a path's inside, edges anti-aliased (drawn as one picture, kept
while nothing under it changes). `Screen.DrawPath(path, paint)`: a `Path`
of `MoveTo`, `LineTo`, `QuadTo`, `CubicTo`, `Close` (and `AddRect` /
`AddCircle(..., Path.CW | Path.CCW)`, `Reset`), filled by its `FillType`
(`Path.Winding`, the default, or `Path.EvenOdd`), any outline, holes
included (`examples/canvas`).

## Touches

Touches come to the foreground as messages: `what` -2 down, -3 moved, -4
lifted, `arg` the position and finger (`Input.X(arg)`, `Input.Y(arg)`,
`Input.Finger(arg)`; `Input.IsTouch(what)` and the like).
`examples/paint`.

## Sound

`Sound` (Android's SoundPool, `lib/Sound.fr`): `Sound.Load(name)` reads a
WAV of `res/` (PCM 8 to 32 bits, mono or stereo, any rate, up to a minute;
null if it can't), `FromBytes(data)`, `Tone(hz, millis)`; `sound.Millis`;
`sound.Play(volume = 1, loop = false)` gives a stream id (0 where there is
no sound), `Sound.Stop(id)`, `Sound.IsPlaying(id)`. Several play at once,
each at its volume times the system's (`Settings.Volume`; the volume keys,
`Input.VolumeChanged` to every process); a process's stop when it ends.
Decoded once at the output's 48 kHz (`crates/audio`: `decode_wav`, `tone`,
the `Mixer`), kept by the object's handle as an image's pixels
(`Vm::sounds`); played by the system (`System::sound_play` / `sound_stop`
/ `sound_playing`: the board's `audio.rs`, the sim's mixer that nobody
hears). Lang test `sounds`, `examples/sounds`.

## HTTP

`Http` (OkHttp's way, `lib/Http.fr`, the permission `internet`):
`Http.Get(url, onResponse, onError)`, `Http.Post(url, contentType, body,
...)`, `Http.Send(request, ...)` with an `HttpRequest` (`Method`, `Url`,
`Body`, `TimeoutMs`, `.Header(name, value)`, `.Text(text, contentType)`)
give an `HttpCall` (`Cancel()`, `Done`); one callback runs on the looper:
an `HttpResponse` (`Status`, `Ok`, `Url` after the redirects, `Body`,
`Text`, `Header(name)`) or the error's text (no network, a host not found,
a refused certificate, `Timed out`). The app doesn't end while a request
is on its way. For `await`: `Http.GetAsync(url)`, `PostAsync(url,
contentType, body)`, `SendAsync(request)` give a `Task<HttpResponse>`
(no answer: an `HttpException`, its message the error's text).
The VM keeps each call (`Vm::http`: its action a root) and
asks the system (`System::http_start` / `http_cancel`; `Vm::http_done`
brings the outcome); `crates/net` is the client (the board's `net.rs`, the
host's `crates/cc/src/net.rs`). Lang test `http_requests`,
`examples/http`.

## JSON and XML

Written in the language (`lib/Json.fr`, `lib/Xml.fr`). There is no
reflection, so no serializer: a class reads and writes its own fields,
from a reader's tokens or a tree's lookups.

**JSON** (RFC 8259, strict: no comments, trailing commas or single
quotes). `JsonReader` (Newtonsoft's JsonTextReader; `new
JsonReader(text)`, `JsonReader.FromUtf8(bytes)`): `Read()` the next token
(false at the end), `TokenType` (`JsonToken.StartObject`, `EndObject`,
`StartArray`, `EndArray`, `PropertyName`, `String`, `Integer` (no
fraction or exponent; it may not fit an int), `Float`, `Boolean`,
`Null`), `Value` (a string's text, a name, a number's text), `Depth`;
`GetString()` / `GetInt()` / `GetFloat()` / `GetBool()` the current
token's, `ReadAsString()` / `ReadAsInt()` / ... the next one's,
`Expect(token)`, `Skip()` (a property's value, a container to its end).
`JsonWriter(indented = false)`: `WriteStartObject()`,
`WritePropertyName(name)`, `WriteString` / `WriteInt` / `WriteFloat` /
`WriteBool` / `WriteNull`, `WriteRawValue(json)`, the ends, each returning
the writer; a token out of place is an `InvalidOperationException`;
`ToString()` the text. The tree (System.Text.Json.Nodes'):
`JsonNode.Parse(text)` / `ReadFrom(reader)` gives a `JsonObject`
(properties in order: `Get(name)`, `Set(name, node)`, `SetString` /
`SetInt` / ..., `Remove`, `NameAt(i)` / `ValueAt(i)`), a `JsonArray`
(`At(i)`, `Add(node)`, `AddString` / ..., `Insert`, `Set`, `RemoveAt`)
or a `JsonValue` (`AsString()` / `AsInt()` / `AsFloat()` / `AsBool()`,
`IsNull`; a number keeps its text, so one past an int's range is written
back as read). On any node: `Get(name)` / `At(i)` (null where there is
nothing), `GetString(name, def)` / `GetInt` / `GetFloat` / `GetBool` /
`GetObject` / `GetArray` (the default where it isn't of that type),
`ToJson(indented)`. Text that isn't JSON: a `JsonException` (a
`FormatException`) with its `Line` and `Column`.

**XML** (1.0 with namespaces; a DOCTYPE read past, its entities not
known; the five predefined ones and character references are).
`XmlReader(text, ignoreWhitespace = true, ignoreComments = false)`
(.NET's; `XmlReader.FromUtf8(bytes)`): `Read()` the next node,
`NodeType` (`XmlNodeType.Element`, `EndElement`, `Text`, `CDATA`,
`Comment`, `ProcessingInstruction`, `XmlDeclaration`, `DocumentType`,
`Whitespace`, .NET's numbers), `Name` (as written), `LocalName`, `Prefix`,
`NamespaceURI`, `Value`, `IsEmptyElement` (`<a/>`: no EndElement
follows), `Depth`, `AttributeCount`, `GetAttribute(name)`,
`AttributeName(i)` / `AttributeValue(i)`, `LookupNamespace(prefix)`;
`ReadElementText()` (an element's text, its descendants' too, left on its
end), `Skip()`, `ReadToElement()`. Line ends read as "
". What isn't
well-formed (a tag that doesn't match, a second root, text outside it, an
unknown entity, an attribute twice, an unbound prefix): an
`XmlException` with `Line` and `Column`. `XmlWriter(indented = false)`:
`WriteStartDocument()`, `WriteStartElement(name)`,
`WriteAttributeString(name, value)`, `WriteString(text)` (escaped),
`WriteCData`, `WriteComment`, `WriteProcessingInstruction`,
`WriteElementString(name, text)`, `WriteRaw`, `WriteEndElement()` (`<a/>`
when empty); indented: an element a line, not inside one that holds text.
The tree (LINQ to XML's XElement): `XmlElement.Parse(text)` the root
(comments, instructions and white space between elements dropped),
`ReadFrom(reader)`, `new XmlElement(name)`; `Name`, `LocalName`,
`NamespaceURI`, `GetAttribute(name, def)` / `SetAttribute(name, value)`
(null: removed), the children (`Count`, `NodeAt(i)`: `XmlElement`s and
`XmlText`s), `Add`, `AddElement(name)` (the new child), `AddText`,
`SetText`, `Element(name)` / `Elements(name)` (by name or local name),
`ElementText(name, def)`, `Text` (all its text), `ToXml(indented)`.

Lang tests `json_read_written_and_as_nodes`,
`xml_read_written_and_as_elements`.

## Files

`Files` (`lib/Files.fr`, Android's internal storage): the app's own files,
under its package id (the board's USERDATA `xxl/data/<id>/`, the host's in
memory or `--data DIR`), seen by no other app. Names: 1 to 64 of `a-z 0-9
. _ -`, not starting with a dot nor ending in `.new` (else an
`ArgumentException`). Whole: `Read(name)` / `ReadText`, `Write(name, data)`
/ `WriteText` (at most 1 MiB; a write replaces the file at once: a power
cut leaves the old one or the new one), `Delete`, `Exists`, `List()`. A
part at a time, in place, any size up to 2 GiB: `Size(name)` (-1: none),
`ReadAt(name, offset, count)` (at most `Files.PartMax`, 1 MiB, a call;
fewer at the end; null: no file), `WriteAt(name, offset, data[, start,
count])` (the file made if it isn't there, zeros up to `offset`; lasting
when it returns, but a power cut during it may leave a part of it),
`Append(name, data)`, `SetLength(name, length)`. Under them `Vm::files`'
`read_at` / `write_at` / `set_len` / `sync` (`msg::Call::FileReadAt`, ...:
a process's own files only, 1 MiB a call, none past 2 GiB, `permit`); the
board's in place on ext4 (`bsp/common/files.rs`: `write_at` uncommitted
until `sync` commits the journal). `Preferences` (a `NAME.prefs`) is
Android's SharedPreferences on them. Lang tests `app_files`,
`file_parts_and_a_large_database`.

## Storage

`Storage` (`lib/Storage.fr`, Android's shared storage and java.io.File /
.NET's File and Directory on it): folders and files by path, any size up
to 2 GiB (`examples/files`, the system's file manager). `/` is the shared
storage, with the permission `storage` (the board's USERDATA
`xxl/shared/`, the host's `@shared/` beside the apps' with `--data`, else
in memory); `/Ferrite/data/<id>/` is app `<id>`'s own files (`Files`' are
the ones at its top): an app's own without a permission, every app's with
`all_files` (Android's MANAGE_EXTERNAL_STORAGE: a file manager).
`Storage.Root`, `AppsData`, `AppData(id)`. A path starts with `/`, its
parts 1 to 255 bytes, not `.` or `..`, no `/`, `\` or control character
(else an `ArgumentException`); a place the app may not reach throws
`UnauthorizedAccessException`. `/`, `/Ferrite` and `/Ferrite/data` are the
system's: nothing is made there but in `/` itself (where `Ferrite` is
taken, in any case). `List(path)` (a `StorageEntry[]` by name: `Name`,
`Path`, `IsDirectory`, `Size`, `Modified` (seconds since 2000 UTC, 0 not
known), `ModifiedLocal`, `Extension`; null: not a folder; names starting
with a dot are listed too), `Info`, `Exists`, `IsDirectory`, `Size`;
`ReadAt` / `WriteAt` / `Append` / `SetLength` as `Files`' (in place,
`PartMax` a call); `Read` / `ReadText` whole (at most `ReadMax`, 16 MiB),
`Write` / `WriteText` (any size: written beside it as `.~NAME`, then moved
over it); `CreateDirectory` (those above too), `Delete(path, recursive)`,
`Move(from, to)` (another folder, another app's; a file there replaced),
`Copy(from, to)` (a folder with what is in it); `Combine`, `Parent`,
`NameOf`, `ExtensionOf`, `IsValidName`. Under them `Vm::files`'
`entries` / `entry` / `read_in` / `write_in` / `set_len_in` / `sync_in` /
`make_dir` / `remove` / `rename` / `apps` by a volume (`""` the shared
one, else an app's id) and a path in it (`crates/vm/src/storage.rs` says
what a path names; `msg::Call::StorageList`, ...; `permit` checks the
volume's permission and each part again). Lang test `shared_storage`,
golden `files`.

## SQLite

`SqliteDatabase` (`lib/Sqlite.fr`, Android's SQLiteDatabase in the
language's way): SQLite 3.54 (`vendor/sqlite`, public domain) with FTS5,
the JSON and the math functions, in the VM (`crates/sqlite`,
`crates/vm/src/sql.rs`), so the same on the board, the simulator and `fr
run`. `new SqliteDatabase("notes.db")` opens the app's file of that name
(made if it isn't there; Files' names), `new SqliteDatabase()` one in
memory. SQLite reads and writes the file a page at a time through our VFS
(`crates/sqlite`'s `Store`, the app's files by `Files::read_at` /
`write_at` / `set_len` / `sync`), only what a query needs, its page cache
kept while the file doesn't change; a commit is SQLite's own: the pages
it changes copied first into a rollback journal, `NAME-journal` beside
the database (emptied after each commit), so a power cut leaves the last
commit (a half-done one rolled back when the database is next opened).
Up to 2 GiB (past it: "database or disk is full", `Code` 13). Each
commit syncs the file system a few times: put many changes in one
transaction. Two connections to one file lock each other as SQLite's do
(a writer waits for the readers: "database is locked", `Code` 5); `ATTACH
'other.db'` is another of the app's files. Without a place for files (a
local `fr run` without `--data`) it stays in memory.

`Execute(sql)` runs every statement in `sql`; `Execute(sql, args)` its one
statement with the `?`s bound to `args` (as text: a column's type converts
"5" to 5; null: NULL). `Prepare(sql)` gives a `SqliteStatement` (one
statement: more is an `ArgumentException`); `Query(sql, args)` one
bound; `QueryInt` / `QueryString(sql, args, def)` the first row's first
column. `Changes`, `LastInsertRowId`, `Version` (PRAGMA user_version),
`HasTable(name)`; transactions as Android's: `BeginTransaction()`, then
`SetTransactionSuccessful()` and `EndTransaction()` in a `finally`
(committed only if marked successful; nested ones are the outermost's),
`InTransaction`; `Close()` (its statements with it; a database the
collector frees is closed too); an `IDisposable`: `Dispose()` closes it,
so `using (var db = new SqliteDatabase("notes.db")) { ... }`.

`SqliteStatement`: parameters from 1 (`?`, `?N`; `:name` / `@name` /
`$name` by `ParameterIndex`), `BindInt` / `BindFloat` / `BindBool` /
`BindString` / `BindBlob` / `BindNull`, `BindAll(string[])`,
`ClearBindings()` (each returns the statement); `Read()` the next row
(false at the end), `Execute()` to its end (the rows changed), `Reset()`;
columns from 0: `ColumnCount`, `ColumnName(i)`, `ColumnIndex(name)`,
`ColumnType(i)` (`SqliteType.Integer`, `Float`, `Text`, `Blob`, `Null`),
`IsNull`, `GetInt` (an integer past an int's range: an
`OverflowException`; `GetString` gives it as text), `GetFloat` (SQLite's
double as a float), `GetBool`, `GetString`, `GetBlob`; `Close()` (and
`Dispose()`, `using`). What
SQLite refuses: a `SqliteException`, `Code` SQLite's extended result code
(`Code & 255` the primary one: 19 a constraint, 1 the SQL, 26 not a
database) and its message. 'now' and 'localtime' are the system's clock
and zone. Lang test `sqlite_databases`, `cargo test -p ferrite-sqlite`.
On a thread with others beside it, an `Execute` or a step that takes
long runs on a thread of the runtime's while the others (the looper too)
go on; the other SQLite calls wait for it (docs/threads.md, Phase 1.5).
`Image.Load` / `FromBytes` of 16 KiB or more the same.

## Collections

`lib/Collections.fr`, namespace `Ferrite.Collections` (`using
Ferrite.Collections;`), in the language: C#'s generic collections
(docs/generics.md). Values are compared with `==` (numbers by value,
strings by content, objects by identity) and hashed by `GetHashCode()`
(the same way). `foreach` goes over each by its `GetEnumerator()`, over
the items as they are when it reaches them (a change while it goes isn't
detected). A misuse throws as C#'s: `ArgumentOutOfRangeException`,
`InvalidOperationException` (an empty queue or stack),
`KeyNotFoundException`, `ArgumentException` (a key added twice).

| Class | What |
|---|---|
| `List<T>` | `Count`, `Capacity`, `list[i]`, `Add`, `AddRange(T[])`, `Insert`, `RemoveAt`, `Remove`, `RemoveAll(Predicate<T>)`, `Clear`, `IndexOf`, `LastIndexOf`, `Contains`, `Find`, `FindIndex`, `Exists`, `ForEach(Action<T>)`, `Reverse`, `Sort(Comparison<T>)` (stable, a merge sort), `ToArray` |
| `Dictionary<K, V>` | `Count`, `d[key]` (get: `KeyNotFoundException`; set: adds or replaces), `Add`, `ContainsKey`, `ContainsValue`, `GetValueOrDefault(key, fallback)` (there are no `out` parameters for `TryGetValue`), `Remove`, `Clear`, `Keys` / `Values` (copies, in order), `EntryAt(i)`; `foreach` gives `KeyValuePair<K, V>` (`Key`, `Value`) |
| `HashSet<T>` | `Count`, `Add` (whether it was new), `Remove`, `Contains`, `Clear`, `ItemAt(i)`, `ToArray` |
| `Queue<T>` | `Count`, `Enqueue`, `Dequeue`, `Peek`, `ItemAt(i)` from the front, `Contains`, `Clear`, `ToArray` |
| `Stack<T>` | `Count`, `Push`, `Pop`, `Peek`, `ItemAt(i)` from the top, `Contains`, `Clear`, `ToArray` (top first); `foreach` from the top |

`Dictionary` and `HashSet` are hash tables over arrays (power-of-two
buckets, chains by index), their entries kept in the order added; a
removed one's place is taken by the last, so the order is the order added
until a removal. A `Dictionary`'s entry is a `KeyValuePair` object
(made when added or replaced: `foreach` makes nothing).

The delegates beside them, in `Ferrite` (`lib/Action.fr`): `Action`,
`Action<in T>`, `Action<in A, in B>`, `Func<out R>`, `Func<in A, out R>`,
`Func<in A, in B, out R>`, `Predicate<in T>`, `Comparison<in T>`
(variant as .NET's: a `Func<View, Button>` is a `Func<Button, View>`).

```csharp
using Ferrite.Collections;

var counts = new Dictionary<string, int>();
foreach (string w in words) {
    counts[w] = counts.GetValueOrDefault(w, 0) + 1;
}
var top = new List<string>();
top.AddRange(counts.Keys);
top.Sort((a, b) => counts[b] - counts[a]);
```

Lang tests `collections`, `collections_used_wrongly`.

## Views

A retained tree of views, written in the language (`lib/View.fr`,
`ViewGroup.fr`, `Layout.fr`, `Widgets.fr`, `Controls.fr`, `ImageView.fr`,
`Canvas.fr`). A `View` is a box that draws itself in `OnDraw(Canvas
canvas)` (its own coordinates; `Canvas` has `Screen`'s drawing calls) and
is drawn again only after `Invalidate()`: what it draws is recorded as its
display list (a render node the VM keeps) and played each frame, cut to
its box. `Background` (a color), `Visible`, `OnClick` (an event of
`ClickHandler`s: `void (View view)`; a view with one takes touches, is
`Pressed` while a finger is on it and clicked when it lifts inside;
`Clickable` makes a view take them without one, `IsClickable` is either,
and the tap calls the virtual `PerformClick()`, where a control does its
own), `OnTouch(action, x, y)` to handle touches oneself. `ViewGroup`:
`Add`, `AddAll(View[])`, `Remove`, `RemoveAll`, `ChildCount`, `ChildAt`,
`Child` (the first); children are drawn in order over the group and a
touch goes to the topmost one under the finger that takes it, and stays
with it until the finger lifts.

## Layout

Flutter's protocol on that one tree (no widget / element trees, no
`build`: the views are made once and changed through their properties).
Constraints go down, sizes come up, the parent sets the position: a parent
calls `child.Layout(minWidth, maxWidth, minHeight, maxHeight)`
(`View.Unbounded`: no limit), the child answers in its `OnLayout(minWidth,
maxWidth, minHeight, maxHeight)` with `SetSize(w, h)` (brought within the
constraints), the parent reads `Width` / `Height` and places it with
`MoveTo(left, top)`. `RequestLayout()` asks for it again; a view whose
constraints and subtree didn't change isn't laid out again. What is a
property of the child on Android is a view around it: `Padding(child, all,
horizontal, vertical, left, top, right, bottom)`, `Center(child)`,
`Align(child, x, y)` (-1 .. 1 each way), `SizedBox(width, height, child)`,
`Container(child, width, height, padding, margin, color, radius)`, `Row` /
`Column` / `Flex(direction, ...)` `(children, spacing, mainAxis,
crossAxis, shrink)` with `MainAxis` (`Start`, `End`, `Center`,
`SpaceBetween`, `SpaceAround`, `SpaceEvenly`) and `CrossAxis` (`Start`,
`End`, `Center`, the default, `Stretch`), whose `Expanded(child, flex)` /
`Flexible(child, flex, tight)` / `Spacer(flex)` children share the room
the others leave, `Stack(children, x, y)` with `Positioned(child, left,
top, right, bottom)`; `Wrapper` is the base of a layout of one child. All
parameters but a `Flex`'s direction are optional: trees are written with
named arguments, `new Column(spacing: 8, children: new View[] { new
TextView("a"), new Expanded(b) })`. Widgets: `TextView(text, size, color,
centered)` (`Text`, `TextSize`, `TextColor`, `Centered`), `Button(text,
onClick, size, padding, color, pressedColor)` (`Color`, `PressedColor`).
`new Window(root)` shows a tree on the whole screen (the root is given
exactly the screen): each turn of the looper in which a view asked, it
lays the tree out, has the invalidated views draw and shows the frame;
touches go to the views, other messages to `window.Handler` (the window is
the looper's handler). `examples/views`.

## Scrolling and gestures

`ScrollView(child, horizontal)` shows a child longer than the room there
is (as wide as the view and as tall as it likes; `horizontal`: the other
way) from `Offset` on (0 .. `MaxOffset`; `OnScroll`, a `ScrollHandler`:
`void (int offset)`); scrolling moves the child's box, nothing is drawn
again. A finger that moves more than `Gesture.TouchSlop` (18 pixels) along
the axis scrolls: the view that had the touch gets `Input.Cancel` (no
click; `OnTouch`'s `action` may now be one, `Input.IsCancel`), and lifted
while moving it flings the child on (`Fling(pixelsPerSecond)`,
`Flinging`), slowing to 1/e every 330 ms; a touch stops a fling and
scrolls at once (its speed from the touches' own times, `Input.Time()`:
when the message being handled came, as Android's
`MotionEvent.getEventTime`; outside one, `Looper.Millis()`). Past an end
it bounces, as UIScrollView does (Flutter's `BouncingScrollPhysics`): a
finger pulling on beyond the start or the end takes the child on along the
axis (its `TranslationY` / `TranslationX`), less the further it goes (the
rubber band: `over` pixels pulled move it `room * (1 - 1 / (1 +
Resistance * over / room))`, `Resistance` 0.55, never as far as the room);
let go it springs back (critically damped, `Spring` 18 radians a second);
a fling that reaches an end goes on past it by its speed, and back
(`Overscroll`: how far, the finger's pixels). The thumb
(`ScrollBar`, `ScrollBarColor`; a `ScrollThumb`) shows while it scrolls
and fades 300 ms after (in 250): its length the part shown, its place the
offset; it moves and fades as a node. A view that takes a touch for a
gesture of its own calls `Claim()`: the groups above stop watching it
(`ViewGroup.OnClaimed`), so a `ScrollView` inside another keeps what it
started. The pieces, after Flutter's gestures (as ferrite-ui-xl has them):
`Gesture` (`TouchSlop`, `MinFlingVelocity` 50, `MaxFlingVelocity` 8000
pixels a second), `VelocityTracker` (`Add(ms, x, y)`, `Estimate(now)`,
then `X` / `Y` in pixels a second, `OffsetX` / `OffsetY`,
`Fling(horizontal)`: a least-squares fit of the last 100 ms).
`Looper.Millis()` is the system's clock now (milliseconds, for
differences; it moves inside a turn too: `Vm::time_us`, the host's clock
read live; the sim's is the turn's time, to stay the same run to run), `Math.Exp`, `Math.Sqrt`, `Math.Abs` (floats).
`examples/scroll`.

## Layers

`examples/layers`. `View.Layer = true` (Android's hardware layer) draws
the view and all in it as one picture: played into an image of its box
(transparent where nothing is drawn), kept while nothing in it changes,
drawn under its translation, scale, rotation and alpha (smoothed,
bilinear). A group fades as one (an overlap doesn't show what is under it)
and an animated view draws one image a frame; the cost is the image (4
bytes a pixel, at most 2048 a side) and playing it again when something in
it changes.

## Springs, ripples, layout changes

`examples/motion`. `Spring(from, to, onUpdate, stiffness, damping,
velocity, onEnd)` (Android's SpringAnimation: `StiffnessHigh` ..
`VeryLow`, `BouncyHigh` .. `NoBouncy`; solved in closed form each frame;
ends within `Threshold` of `Target`; `AnimateTo(target)` keeps its speed,
`SetValue(v, velocity)` before a throw). A `Button` spreads a ripple from
the finger while pressed and fades it after (`Ripple`, `RippleColor`; the
circle cut to the rounded box). `ViewGroup.AnimateChanges` (Android's
animateLayoutChanges): a child added fades in, one removed fades out first
(`RemoveNow`: at once), the children a layout moves slide from where they
were (by their translation). `ViewGroup.Insert(index, child)`.

## Text's lines and alignment

`examples/align`. `TextView(text, size, color, centered, maxLines,
alignX, alignY)` breaks its text at '\n' and, where the parent's width is
less than the text's, between words (spaces between them as one; a word
wider than a line between its characters); `MaxLines` (0: all) cuts it,
the last line ending in "…"; it is as wide as its widest line
(`LineCount`, `Line(i)`). `AlignX` puts each line in the box's width and
`AlignY` the lines in its height, -1 (left / top) .. 0 (middle) .. 1
(right / bottom): Android's gravity, Flutter's TextAlign (`Centered`:
`AlignX` 0). A view inside a larger box: `Align(child, x, y)` / `Center` /
a `Stack`'s.

## Focus, keys, text input

`examples/input`. A `Focusable` view takes the keys after
`RequestFocus()` (`Focused`, `OnFocusChanged`, `ClearFocus()`,
`View.Window`); a key (what -1: a character, or `Input.KeyBackspace` /
`KeyTab` / `KeyEnter` / `KeyEscape` / `KeyLeft` / `KeyRight` / `KeyHome` /
`KeyEnd` / `KeyDelete`; a console's CR and DEL as Enter and Backspace)
goes to its `OnKey(key)` first; not taken, Tab moves the focus to the next
focusable view in the tree's order (Shift+Tab back), Enter or a space
clicks the view with it, the rest go to `Window.Handler`. More keys:
`KeyUp` / `KeyDown` / `KeyPageUp` / `KeyPageDown`; modifiers in the bits
above the key: `Input.Shift`, `Ctrl`, `Alt` (`Code(key)`, `HasShift`,
`HasCtrl`, `HasAlt`; a character comes shifted already, Ctrl+C as `'c' |
Input.Ctrl`). `TextField(text, hint, size, onChanged, onSubmit, maxLines,
minLines)`: text to edit (a tap focuses it and puts the caret there;
`Text`, `Caret`, `Hint`; a blinking caret; Enter submits and lets the
focus go). The selection (`SelectionStart` / `End`, `SelectedText`,
`Select`, `SelectAll`): Shift with the moving keys, Ctrl+A, a double tap
or a long press on a word (the finger then moves its end); Ctrl with Left
/ Right / Backspace / Delete: by words; Ctrl+X / C / V and the toolbar
over a selection (`TextToolbar`, a `Window.ShowPopup`: Cut, Copy, Paste,
Select all) through the `Clipboard` (`Clipboard.Text`, `HasText`: every
app's, 64 KiB). Android's handles (`TextHandle`, popups too): one under
each end of a selection made by a touch, each dragged moves its end; a tap
puts one under the caret (gone after 4 s idle) that drags it, a tap on it
shows Paste / Select all; a long press not on a word (past a line's end,
under the text) puts the caret there with Paste / Select all; typing or
the keys' moves take them away. `MaxLines` 1 (the default): one line,
scrolled sideways; more (0: no limit): lines broken between words, Enter a
new line, Up / Down / Page Up / Down, the box from `MinLines` to
`MaxLines` lines, then scrolled. A view's `RequestRectangle` asks a
ScrollView around it to scroll the rectangle in sight; the window does it
for the focused view (`RequestVisible`: a TextField's caret line) after
each layout, so it stays above the soft keyboard. While a view that
`WantsKeyboard` has the focus the window shows its `Keyboard` at the
bottom (letters with Shift (held, or tapped twice quickly: caps lock,
"CAPS", until tapped again; `HoldKey`), a page of digits and signs, Del
(held: it repeats, `RepeatKey`), Enter; it slides in) and lays the tree
out above it (`Window.SoftKeyboard` false: none, `KeyboardShown`). The
keyboard edits the focused view's text through its `InputConnection`
(Android's; `View.OnCreateInputConnection`, a TextField's itself, null for
a password: keys then): the word being typed (letters, digits, `'`, `_`)
is composed (`SetComposingText`: underlined in the field, replaced as it
grows, Del takes from it), a space, a sign or Enter finishes it
(`FinishComposingText`) and goes as a key; anything else that edits the
text or moves the caret (a key from elsewhere, a touch, a handle, Cut /
Paste, `Text`, the focus going) ends the composing, the word left as it
is, and tells the window (`Window.InputChanged`). A strip over the keys
shows the word and up to two words that begin with it among those the
keyboard learned (words it finished, the field's text before the caret as
it gets the keyboard; for the window's life, the newest first, capitals
typed capitals shown): a tap commits it (`CommitText`) with a space after.
`Enabled` false: a view takes no taps or keys and shows at
`View.DisabledAlpha` (0.38) of its alpha (its node's).

## Snackbar

Material's (`examples/errors`): `Snackbar.Make(view, text,
duration).SetAction(text, onClick).Show()`: a dark box at the bottom of
the window `view` is in (over the content, above the soft keyboard, at
most `Snackbar.MaxWidth` wide, centered), a line or two of text and at
most one action; it comes up and fades in and goes after `Duration`
(`Snackbar.Short` 1.5 s, `Long` 2.75 s, `Indefinite`: on `Dismiss()` or
its action); one at a time in a window (a new one takes the place of the
one showing; `Window.ShownSnackbar`), `OnDismissed`. As Android's it isn't
a view: it shows one (`View`, a `SnackbarView`). The system's notices come
as `Input.Notice` (what -7, the text, arg its kind): a `Window` shows
`NoticeText` as a snackbar and `NoticeError` (a title, a line, the reason)
as an error dialog: when an app stops by a fault or an exception no one
catches, the app in front then shows `Dialog.Error(<label> has stopped,
<the reason>)`.

## Dialog

Android's AlertDialog (`examples/dialogs`): `new Dialog(view, title,
message, content)` with `SetPositiveButton(text, onClick)` /
`SetNegativeButton` / `SetNeutralButton` (each dismisses it after its
`DialogHandler`), `Show()`, `Dismiss()`, `Cancel()`: a card in the middle
of the window over a scrim that dims it and takes its touches (above the
soft keyboard; dialogs over dialogs). The user cancels it by a tap on the
scrim or Escape: `Cancelable` false stops both, `CanceledOnTouchOutside`
false only the tap, `ShouldCancel` (a `CancelHandler` returning bool) may
refuse each time (unsaved changes: it can ask in a second dialog and
`Cancel()` from there); a refused cancel makes the card pulse. `OnCancel`,
`OnDismiss`. While it shows, the keys are its (the focus leaves the
content and comes back after; Tab among its views; the window's `Handler`
gets none); `Window.TopDialog`. As Android's it isn't a view: it shows one
(`View`, a `DialogView`). The standard ones have an icon over a centered
title (`DialogIcon`: `Error` a white cross on red, `Warning` a ! on an
amber triangle, `Info` an i on blue, `Success` a check on green,
`Question` a ? on indigo; `icon:` / `Icon` on any dialog):
`Dialog.Error(view, title, message)`, `Warning`, `Info`, `Success` (with
an OK) and `Dialog.Ask(view, title, message, yes, onYes, no)`; shown by
`Show()`.

## Gestures

`examples/gestures`. `GestureDetector(child, onTap, onDoubleTap,
onLongPress, onScale)` (Flutter's GestureDetector, Android's
GestureDetector and ScaleGestureDetector) wraps a child that gets its
touches as ever while it watches them: a tap (lifted within the slop; with
`OnDoubleTap` set it waits `Gesture.DoubleTapTimeout`, 300 ms, for a
second), a double tap (a second tap 40-300 ms after the first, within 100
px), a long press (held still `Gesture.LongPressTimeout`, 500 ms: the
child's touch is cancelled, the touch claimed), a scale (`OnScaleStart`,
`OnScale(scale, focalX, focalY)`: the span between two fingers over the
first, `OnScaleEnd`). `X` / `Y` say where during a handler. A view inside
that claims the touch keeps it. Fingers past the first: the `Window` gives
them, while the first is down, to `View.DispatchPointer(action, finger, x,
y)` down the first finger's path (a group asks the child the first finger
is on, then its own `OnPointer`), as Android's pointer down / up.

## Controls and pictures

`examples/widgets`. `CheckBox(text, value, onChanged, size, padding,
color)`, `Switch(...)` the same and `RadioButton(text, group, value, size,
padding, color)` are `CompoundButton`s (a `TextView` with a mark before
its text: `Checked`, `OnChanged`, a `CheckHandler`: `void (bool value)`,
called whenever `Checked` changes, `Color`, `Toggle()`; a mark of one's
own overrides `DrawMark(canvas, x, y, width, height)` and `MarkWidth()`).
A `RadioGroup(value, onChanged)` is the choice among the buttons made with
it (not a view): `Value` is the chosen button's value, `OnChanged` a
`SelectHandler`: `void (int value)`. `Slider(value, min, max, onChanged,
steps, thumb, color)`: `Value` (`OnChanged`, a `ValueHandler`: `void
(float value)`), `SetRange(min, max)`, `Dragging`; a tap puts the thumb
there, a finger past the touch slop sideways drags it and claims the touch
(inside a `ScrollView` the list then stays; a scroll that starts first
leaves the value). `ProgressBar(value, height, color, trackColor)`:
`Value` 0 .. 1. `Divider(thickness, color, indent, vertical)`.
`ImageView(image, fit, width, height)` (`Source`, `Fitting`) shows an
`Image` by a `Fit` (Flutter's `BoxFit`: `Contain`, the default, `Cover`,
`Fill`, `None`, `ScaleDown`), as large as the picture or as `width` /
`height` say (one given: the other by the picture's shape), smaller with
its shape kept where there is less room; an animated GIF plays while it is
drawn (`Animating`).

## Animation

`lib/Animation.fr`, `examples/animation`. A view is moved, sized, turned
and faded without drawing it again, by properties of its render node
(Android's view properties): `TranslationX` / `TranslationY` (pixels from
its place in the layout; alone, to the nearest pixel), `ScaleX` /
`ScaleY`, `Rotation` (degrees clockwise) about the pivot (`PivotX` /
`PivotY`, -1 .. 1 across the box, 0 the middle), `Alpha` (0 .. 1: times
the alpha of each thing it draws, no layer, so where two overlap the one
under shows through), all with what is inside it. The layout doesn't know
(the box stays, and a parent still cuts its children to its own box);
touches do: a view is hit where it is drawn (`Contains`, `LocalX`,
`LocalY`). `view.FadeTo(alpha, duration, curve, onEnd)`, `SlideTo(x, y,
...)`, `ScaleTo(scale, ...)`, `RotateTo(degrees, ...)` animate them from
what they are (300 ms, `Curves.FastOutSlowIn` unless given) and return the
`Animator`; a new one of a kind takes over from the last. `Animator(from,
to, duration, onUpdate, curve, delay, repeat, reverse, onEnd)` (Android's
`ValueAnimator`) is any value over time: `Start()` (returns it),
`Cancel()` (stops where it is, no `OnEnd`), `End()` (to its end at once),
`Running`, `Value`; `OnUpdate` (a `ValueHandler`) gets each frame's value,
the last one `To`; `Repeat` more runs (-1: until cancelled), with
`Reverse` every other one back. A running animator keeps the looper busy,
so the app alive. `Curve.At(t)` takes time 0 .. 1 to progress (Flutter's
curves, the same numbers): `Curves.Linear`, `Ease`, `EaseIn`, `EaseOut`,
`EaseInOut`, `FastOutSlowIn`, `Decelerate`, `Accelerate`, `Overshoot`,
`Anticipate`, `BounceOut`, `BounceIn`, `ElasticOut`; `new Cubic(x1, y1,
x2, y2)` (CSS's cubic-bezier), `Bounce`, `Elastic(period)`,
`Flipped(curve)`, or a subclass. `Animator.MixColor(from, to, t)` is a
color between two. Frames: `Looper.PostFrame(action)` runs with the next
frame's work (Android's `Choreographer`): everything posted until then
together, a frame's time (16.7 ms; on the board the display's, at its
vsync) after the last such turn, before the window draws; none while the
app's window isn't on the screen (what was posted runs when it is again);
a step posts itself again from there (`ScrollView`'s fling does). In the
widgets: a `Switch`'s thumb slides, `ProgressBar.AnimateTo(value,
duration)`, `ProgressBar.Indeterminate`; a `CompoundButton` subclass hears
of a change in `CheckedChanged()`. `Math.Sin` / `Cos` (radians),
`Math.Pi`, `Math.Floor`.
