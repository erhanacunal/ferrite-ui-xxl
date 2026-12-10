//! The window manager (docs/plan.md, "Windows and the compositor", steps
//! 3-4): which windows show, in what order, where and how large, which one
//! has the focus, where a touch goes and how a change is animated. It
//! decides; the compositor (the board's `display.rs`) shows what it says.
//!
//! A window is a process that has shown a frame, of its app's kind
//! (`ferrite_format::window`). The apps are a stack: the top one is in
//! front and has the focus; a new one goes on top, [`Manager::raise`] puts
//! another there, one that ends leaves it. The launcher (the home screen)
//! is one of them, but not among the recent apps: [`Manager::home`] puts it
//! in front, the app that was shrinking away. The newest status bar lies
//! over them along the top (its height: the apps' top inset).
//!
//! What the screen shows is a [`Scene`]: layers, each a window at a
//! [`Pose`] (its corner, its scale, its alpha). A change is a move of
//! layers from one pose to another along [`fast_out_slow_in`] in
//! [`DURATION_US`]: the app coming slides in from the right, fades in or
//! grows from the middle ([`Anim`]), over the one it covers; the one going
//! does the opposite over the one it uncovers (Android's "open" and
//! "close"). The recent apps ([`Manager::show_recents`]) are the apps as
//! cards side by side, the one in front in the middle: a drag scrolls
//! them, a tap on one puts it in front (it grows to the screen), a tap
//! beside them the one that was.
//!
//! The compositor shows a layer that isn't scaled as it is, on a FIMD
//! window (a move or a fade is register writes); the rest the GPU draws
//! into the screen's buffer ([`Scene::split`], [`compose`]: a gfx list of
//! SURFACE ops).
//!
//! Times are µs from any start (the board's `Instant`).

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

use ferrite_format::window;

mod compose;
pub mod keys;

pub use compose::compose;

/// How long a transition takes.
pub const DURATION_US: u64 = 300_000;
/// FIMD windows: 0 at the bottom (a whole-screen buffer, no place or
/// alpha), 1-4 over it.
pub const PLANES: usize = 5;
/// Fingers told apart (a touch's id).
pub const FINGERS: usize = 16;
/// A card's scale in the recent apps, and the room between two (px).
pub const CARD: f32 = 0.5;
pub const CARD_GAP: f32 = 48.0;
/// The scale an app grows from or shrinks to ([`Anim::Scale`]).
pub const ZOOM: f32 = 0.8;
/// How far a finger goes before it drags rather than taps (px).
pub const SLOP: i32 = 16;

/// How the app in front changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anim {
    /// at once
    None,
    /// in from the right, out to the right
    Slide,
    /// its alpha up, or down
    Fade,
    /// grows from [`ZOOM`] in the middle as it fades in; shrinks back as
    /// it fades out
    Scale,
}

impl Anim {
    pub fn by_name(name: &str) -> Option<Anim> {
        match name {
            "none" => Some(Anim::None),
            "slide" => Some(Anim::Slide),
            "fade" => Some(Anim::Fade),
            "scale" => Some(Anim::Scale),
            _ => None,
        }
    }
}

/// Where a layer is: its corner on the screen, its scale (from the
/// corner) and its alpha (0..=1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub alpha: f32,
}

impl Pose {
    /// The screen's, as it is.
    pub const FULL: Pose = Pose {
        x: 0.0,
        y: 0.0,
        scale: 1.0,
        alpha: 1.0,
    };

    /// From this to `to` by `v` (0: this, 1: `to`).
    pub fn lerp(&self, to: &Pose, v: f32) -> Pose {
        let at = |a: f32, b: f32| a + (b - a) * v;
        Pose {
            x: at(self.x, to.x),
            y: at(self.y, to.y),
            scale: at(self.scale, to.scale),
            alpha: at(self.alpha, to.alpha),
        }
    }

    fn faded(self, alpha: f32) -> Pose {
        Pose { alpha, ..self }
    }
}

/// `v` to the nearest whole number.
fn round(v: f32) -> i32 {
    if v >= 0.0 {
        (v + 0.5) as i32
    } else {
        (v - 0.5) as i32
    }
}

/// A window shown: its place on the screen, its size, scale and plane
/// alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layer {
    pub pid: u32,
    pub kind: u16,
    pub x: i32,
    pub y: i32,
    /// the window's own size; on the screen times `scale`
    pub width: i32,
    pub height: i32,
    /// the rows of it shown, from its top: its height, but the status
    /// bar's (its strip, more while its panel is pulled down)
    pub rows: i32,
    pub scale: f32,
    pub alpha: u8,
    /// touches go to it (not to an app that is going, nor a card)
    pub input: bool,
}

impl Layer {
    fn at(pid: u32, kind: u16, (width, height): (i32, i32), p: Pose, input: bool) -> Layer {
        Layer {
            pid,
            kind,
            x: round(p.x),
            y: round(p.y),
            width,
            height,
            rows: height,
            scale: p.scale,
            alpha: round(255.0 * p.alpha).clamp(0, 255) as u8,
            input,
        }
    }

    /// Its size on the screen.
    pub fn shown_size(&self) -> (i32, i32) {
        if self.scale == 1.0 {
            return (self.width, self.rows);
        }
        (
            round(self.width as f32 * self.scale),
            round(self.rows as f32 * self.scale),
        )
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        let (w, h) = self.shown_size();
        x >= self.x && y >= self.y && x - self.x < w && y - self.y < h
    }

    fn pose(&self) -> Pose {
        Pose {
            x: self.x as f32,
            y: self.y as f32,
            scale: self.scale,
            alpha: self.alpha as f32 / 255.0,
        }
    }

    /// Shown as it is: whole pixels, not scaled (a FIMD window can).
    pub fn direct(&self) -> bool {
        self.scale == 1.0
    }

    /// Anything of it on a `width` x `height` screen.
    fn seen(&self, width: i32, height: i32) -> bool {
        let (w, h) = self.shown_size();
        self.alpha > 0 && self.x < width && self.y < height && self.x + w > 0 && self.y + h > 0
    }
}

/// A FIMD window's layer: `pid`'s surface at (`x`, `y`) with `alpha`, its
/// first `rows` rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plane {
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub alpha: u8,
    pub rows: i32,
}

/// How a scene is shown ([`Scene::split`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Split {
    /// the bottom layers the GPU draws into the screen's buffer, which
    /// window 0 shows ([`compose`]); none: window 0 is `planes[0]`
    pub composed: Vec<Layer>,
    /// what each FIMD window shows (window 0's None: the composition, or
    /// the background)
    pub planes: [Option<Plane>; PLANES],
}

/// What the screen shows: the layers from the bottom.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub layers: Vec<Layer>,
    /// a transition runs: the next frame differs
    pub animating: bool,
}

impl Scene {
    /// How a `width` x `height` screen shows it. Layers not seen (off the
    /// screen, transparent) aren't in it. The FIMD shows a layer that isn't
    /// scaled on a window: the bottom one on window 0 if it covers the
    /// screen as it is, the others on 1.. in order. A scaled layer, and
    /// those under it, the GPU composes into window 0's buffer, as it does
    /// the lowest ones past the windows there are.
    pub fn split(&self, width: i32, height: i32) -> Split {
        let seen: Vec<Layer> = self
            .layers
            .iter()
            .filter(|l| l.seen(width, height))
            .copied()
            .collect();
        let plane = |l: &Layer| Plane {
            pid: l.pid,
            x: l.x,
            y: l.y,
            alpha: l.alpha,
            rows: l.rows,
        };
        let mut out = Split::default();
        let scaled = seen.iter().rposition(|l| !l.direct()).map_or(0, |i| i + 1);
        let full = |l: &Layer| {
            (l.x, l.y, l.width, l.rows, l.alpha) == (0, 0, width, height, 255) && l.direct()
        };
        let over = if scaled == 0 && seen.first().is_some_and(full) && seen.len() <= PLANES {
            out.planes[0] = Some(plane(&seen[0]));
            &seen[1..]
        } else if scaled == 0 && seen.len() < PLANES {
            &seen[..]
        } else {
            let n = scaled.max(seen.len().saturating_sub(PLANES - 1));
            out.composed = seen[..n].to_vec();
            &seen[n..]
        };
        for (o, l) in out.planes[1..].iter_mut().zip(over) {
            *o = Some(plane(l));
        }
        out
    }

    /// The pids shown.
    pub fn pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.layers.iter().map(|l| l.pid)
    }
}

/// Flutter's `fastOutSlowIn` (Android's `FastOutSlowInInterpolator`): the
/// cubic Bezier (0.4, 0), (0.2, 1), as `Animation.fr`'s `Cubic`.
pub fn fast_out_slow_in(t: f32) -> f32 {
    cubic(0.4, 0.0, 0.2, 1.0, t)
}

fn cubic(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let bezier = |a: f32, b: f32, m: f32| {
        3.0 * a * (1.0 - m) * (1.0 - m) * m + 3.0 * b * (1.0 - m) * m * m + m * m * m
    };
    // where along the curve x is t: halved until it is within 0.001
    let (mut low, mut high, mut mid) = (0.0, 1.0, 0.5);
    for _ in 0..20 {
        mid = (low + high) / 2.0;
        let x = bezier(x1, x2, mid);
        if (t - x).abs() < 0.001 {
            break;
        }
        if x < t {
            low = mid;
        } else {
            high = mid;
        }
    }
    bezier(y1, y2, mid)
}

/// An app's layer in a transition.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Moving {
    pid: u32,
    from: Pose,
    to: Pose,
    input: bool,
}

/// A transition: the apps' layers (from the bottom) going from a pose to
/// another.
#[derive(Clone, Debug, PartialEq)]
struct Move {
    layers: Vec<Moving>,
    /// when its first frame was shown ([`Manager::scene`])
    start: Option<u64>,
}

/// A finger on the recent apps (no window's).
#[derive(Clone, Copy, Debug)]
struct Drag {
    finger: usize,
    x0: i32,
    y0: i32,
    scroll0: f32,
    /// the card it went down on
    card: Option<u32>,
    /// which way it goes, once past [`SLOP`]
    way: Way,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// not yet past the slop: a tap
    Still,
    /// across: it scrolls the cards
    Across,
    /// up: it lifts its card (high enough, the app is closed)
    Up,
}

/// The windows and what the screen shows of them.
pub struct Manager {
    width: i32,
    height: i32,
    bar_height: i32,
    /// the status bar's rows shown (its strip, more while its panel is
    /// pulled down: [`expand_bar`](Self::expand_bar))
    bar_rows: i32,
    /// the apps' windows, the one in front last
    apps: Vec<u32>,
    /// the status bars', the newest (shown) last
    bars: Vec<u32>,
    /// the launcher's (one of `apps`)
    home: Option<u32>,
    /// how apps about to show their first frame come ([`expect`](Self::expect))
    expected: Vec<(u32, Anim)>,
    moving: Option<Move>,
    /// the recent apps show, scrolled by this much (px to the right)
    recents: Option<f32>,
    /// how an app that starts comes, and how one that ends goes
    pub open: Anim,
    pub close: Anim,
    /// a scaled layer can be shown at each frame's pace (the GPU composes
    /// it); else a scale becomes a fade, and the recent apps come and go
    /// at once
    pub can_scale: bool,
    /// the last [`scene`](Self::scene)'s layers: what touches hit
    shown: Vec<Layer>,
    /// per finger down: its window, the window's place and scale then
    fingers: [Option<(u32, i32, i32, f32)>; FINGERS],
    drag: Option<Drag>,
    /// the card a finger lifts, and how far (px up)
    lift: Option<(u32, f32)>,
    /// apps closed (their cards swiped away) whose processes are to end
    /// ([`take_closed`](Self::take_closed))
    closed: Vec<u32>,
    /// closed apps whose windows are still live: not taken again
    dropped: Vec<u32>,
}

impl Manager {
    /// For a screen of `width` x `height`, a status bar `bar_height` high.
    pub const fn new(width: i32, height: i32, bar_height: i32) -> Manager {
        Manager {
            width,
            height,
            bar_height,
            bar_rows: bar_height,
            apps: Vec::new(),
            bars: Vec::new(),
            home: None,
            expected: Vec::new(),
            moving: None,
            recents: None,
            open: Anim::Slide,
            close: Anim::Slide,
            can_scale: true,
            shown: Vec::new(),
            fingers: [None; FINGERS],
            drag: None,
            lift: None,
            closed: Vec::new(),
            dropped: Vec::new(),
        }
    }

    /// A window's size by its kind: the screen, whatever lies over it (the
    /// status bar's too: only its top shows, [`expand_bar`](Self::expand_bar)).
    pub fn size(&self, kind: u16) -> (i32, i32) {
        let _ = kind;
        (self.width, self.height)
    }

    /// The status bar's window shown `rows` px down from its top (its strip
    /// at least, the screen at most): whether that changed.
    pub fn expand_bar(&mut self, rows: i32) -> bool {
        let rows = rows.clamp(self.bar_height, self.height);
        let changed = rows != self.bar_rows;
        self.bar_rows = rows;
        changed
    }

    /// Whether the status bar's panel shows (pulled down past its strip).
    pub fn bar_open(&self) -> bool {
        !self.bars.is_empty() && self.bar_rows > self.bar_height
    }

    /// The status bar shown (its process).
    pub fn bar(&self) -> Option<u32> {
        self.bars.last().copied()
    }

    /// The windows are `live` (pid, kind; oldest first): a new app goes in
    /// front ([`open`](Self::open)), one gone leaves ([`close`](Self::close)
    /// if it was in front).
    pub fn sync(&mut self, live: &[(u32, u16)]) {
        let gone: Vec<u32> = (self.apps.iter().chain(&self.bars))
            .copied()
            .filter(|p| !live.iter().any(|w| w.0 == *p))
            .collect();
        for pid in gone {
            self.remove(pid);
        }
        self.dropped.retain(|p| live.iter().any(|w| w.0 == *p));
        for &(pid, kind) in live {
            if self.apps.contains(&pid) || self.bars.contains(&pid) || self.dropped.contains(&pid) {
                continue;
            }
            match kind {
                window::STATUS_BAR => {
                    // (a new one starts as a strip)
                    self.bars.push(pid);
                    self.bar_rows = self.bar_height;
                }
                _ => {
                    if kind == window::LAUNCHER {
                        self.home = Some(pid);
                    }
                    let anim = match self.expected.iter().position(|e| e.0 == pid) {
                        Some(i) => self.expected.swap_remove(i).1,
                        None => self.open,
                    };
                    self.recents = None;
                    let under = self.apps.last().copied();
                    self.apps.push(pid);
                    self.enter(anim, pid, under);
                }
            }
        }
    }

    /// App `pid`, about to show its first frame, comes by `anim` (not
    /// [`open`](Self::open)): one a launcher started grows.
    pub fn expect(&mut self, pid: u32, anim: Anim) {
        self.expected.retain(|e| e.0 != pid);
        self.expected.push((pid, anim));
    }

    fn remove(&mut self, pid: u32) {
        self.bars.retain(|&p| p != pid);
        self.expected.retain(|e| e.0 != pid);
        if self.home == Some(pid) {
            self.home = None;
        }
        let Some(i) = self.apps.iter().position(|&p| p == pid) else {
            return;
        };
        let front = i + 1 == self.apps.len();
        self.apps.remove(i);
        if self.recents.is_some() {
            // its card goes; none left: the recent apps too
            if let Some(m) = &mut self.moving {
                m.layers.retain(|l| l.pid != pid);
            }
            if self.cards().is_empty() {
                self.recents = None;
            }
        } else if front {
            let under = self.apps.last().copied();
            self.leave(self.close, pid, under);
        } else if let Some(m) = &mut self.moving {
            // what lies under the one moving now
            m.layers.retain(|l| l.pid != pid);
            let top = m.layers.last().map(|l| l.pid);
            if m.layers.len() == 1
                && let Some(&under) = self.apps.iter().rev().find(|&&p| Some(p) != top)
            {
                m.layers.insert(0, still(under));
            }
        }
    }

    /// Puts app `pid` in front, coming by `anim` (from the recent apps: it
    /// grows from its card). False: no such app.
    pub fn raise(&mut self, pid: u32, anim: Anim) -> bool {
        let Some(i) = self.apps.iter().position(|&p| p == pid) else {
            return false;
        };
        if self.recents.is_some() {
            self.pick(pid);
        } else if i + 1 < self.apps.len() {
            let under = self.apps.last().copied();
            self.apps.remove(i);
            self.apps.push(pid);
            self.enter(anim, pid, under);
        }
        true
    }

    /// `anim` as it can be shown ([`can_scale`](Self::can_scale)).
    fn shown_as(&self, anim: Anim) -> Anim {
        match anim {
            Anim::Scale if !self.can_scale => Anim::Fade,
            a => a,
        }
    }

    /// How the recent apps come and go.
    fn recents_anim(&self) -> Anim {
        if self.can_scale { Anim::Scale } else { Anim::None }
    }

    /// Where an app is before it comes, or after it goes, by `anim`.
    fn away(&self, anim: Anim) -> Pose {
        match self.shown_as(anim) {
            Anim::Slide => Pose {
                x: self.width as f32,
                ..Pose::FULL
            },
            Anim::Scale => Pose {
                x: self.width as f32 * (1.0 - ZOOM) / 2.0,
                y: self.height as f32 * (1.0 - ZOOM) / 2.0,
                scale: ZOOM,
                alpha: 0.0,
            },
            _ => Pose::FULL.faded(0.0),
        }
    }

    /// App `pid` comes in front of `under` (a transition running ends
    /// where it was going).
    fn enter(&mut self, anim: Anim, pid: u32, under: Option<u32>) {
        let mut layers: Vec<Moving> = under.map(still).into_iter().collect();
        layers.push(Moving {
            pid,
            from: self.away(anim),
            to: Pose::FULL,
            input: true,
        });
        self.go(anim, layers);
    }

    /// App `pid` goes from in front of `under`.
    fn leave(&mut self, anim: Anim, pid: u32, under: Option<u32>) {
        let mut layers: Vec<Moving> = under.map(still).into_iter().collect();
        layers.push(Moving {
            pid,
            from: Pose::FULL,
            to: self.away(anim),
            input: false,
        });
        self.go(anim, layers);
    }

    fn go(&mut self, anim: Anim, layers: Vec<Moving>) {
        self.moving = (anim != Anim::None).then_some(Move {
            layers,
            start: None,
        });
    }

    /// Whether a transition runs.
    pub fn animating(&self) -> bool {
        self.moving.is_some()
    }

    /// The app in front: keys and messages go to it.
    pub fn focus(&self) -> Option<u32> {
        self.apps.last().copied()
    }

    /// The apps, the one in front last.
    pub fn apps(&self) -> &[u32] {
        &self.apps
    }

    /// The launcher's window, if one shows.
    pub fn launcher(&self) -> Option<u32> {
        self.home
    }

    /// The apps closed since the last call (their cards swiped away in the
    /// recent apps, or [`close`](Self::close)): their processes are to end.
    /// Their windows are gone from the screen already.
    pub fn take_closed(&mut self) -> Vec<u32> {
        core::mem::take(&mut self.closed)
    }

    /// Closes app `pid` (not the launcher): in the recent apps its card
    /// flies up and the others close the gap; else as if it ended. False:
    /// no such app.
    pub fn close(&mut self, pid: u32) -> bool {
        if !self.cards().contains(&pid) {
            return false;
        }
        match self.recents {
            Some(_) => {
                let up = self.lift.filter(|l| l.0 == pid).map_or(0.0, |l| l.1);
                self.close_card(pid, up);
            }
            None => self.remove(pid),
        }
        self.lift = None;
        self.closed.push(pid);
        self.dropped.push(pid);
        true
    }

    /// The recent apps without `pid`'s card, lifted `up`: it goes on up and
    /// fades, the others move into the gap; none left, the recent apps end
    /// (the launcher fades in, if there is one).
    fn close_card(&mut self, pid: u32, up: f32) {
        let scroll = self.recents.unwrap_or(0.0);
        let old = self.cards();
        let was: Vec<Pose> = (0..old.len()).map(|i| self.card(i, scroll)).collect();
        let at = old.iter().position(|&p| p == pid).unwrap_or(0);
        let gone = self.lifted(was[at], up);
        self.apps.retain(|&p| p != pid);
        let cards = self.cards();
        let w = self.width as f32;
        let most = (cards.len().max(1) - 1) as f32 * (w * CARD + CARD_GAP);
        let scroll = scroll.clamp(0.0, most);
        let mut layers = Vec::new();
        if cards.is_empty() {
            self.recents = None;
            if let Some(home) = self.home {
                layers.push(Moving {
                    pid: home,
                    from: Pose::FULL.faded(0.0),
                    to: Pose::FULL,
                    input: true,
                });
            }
        } else {
            self.recents = Some(scroll);
        }
        for (j, &p) in cards.iter().enumerate() {
            let i = old.iter().position(|&o| o == p).unwrap_or(j);
            layers.push(Moving {
                pid: p,
                from: self.now_or(p, was[i]),
                to: self.card(j, scroll),
                input: false,
            });
        }
        let h = self.height as f32;
        layers.push(Moving {
            pid,
            from: gone,
            to: Pose {
                y: gone.y - h * CARD,
                ..gone.faded(0.0)
            },
            input: false,
        });
        self.go(self.recents_anim(), layers);
    }

    /// A card lifted `up` px by a finger: it fades as it nears the top.
    fn lifted(&self, card: Pose, up: f32) -> Pose {
        let room = card.y + self.height as f32 * CARD;
        Pose {
            y: card.y - up,
            alpha: (1.0 - up / room).clamp(0.0, 1.0),
            ..card
        }
    }

    /// A lifted card let go: high enough (a third of its height), its app
    /// closes; else it goes back down.
    fn let_go(&mut self, pid: u32, up: f32) {
        if up > self.height as f32 * CARD / 3.0 {
            self.close(pid);
            return;
        }
        let Some(scroll) = self.recents else {
            return;
        };
        let layers = (self.cards().iter().enumerate())
            .map(|(i, &p)| {
                let card = self.card(i, scroll);
                Moving {
                    pid: p,
                    from: if p == pid { self.lifted(card, up) } else { card },
                    to: card,
                    input: false,
                }
            })
            .collect();
        self.go(self.recents_anim(), layers);
    }

    /// The apps among the recent ones (not the launcher), in order.
    fn cards(&self) -> Vec<u32> {
        self.apps.iter().copied().filter(|&p| Some(p) != self.home).collect()
    }

    /// The launcher in front: the app that was shrinks away over it (from
    /// the recent apps: it fades in under their cards). False: no launcher.
    pub fn home(&mut self) -> bool {
        let Some(home) = self.home else {
            return false;
        };
        if self.recents.is_some() {
            self.pick(home);
        } else if self.focus() != Some(home) {
            let top = self.focus();
            self.apps.retain(|&p| p != home);
            self.apps.push(home);
            if let Some(top) = top {
                self.leave(Anim::Scale, top, Some(home));
            }
        }
        true
    }

    /// Whether the recent apps show.
    pub fn recents(&self) -> bool {
        self.recents.is_some()
    }

    /// The `i`th app's card in the recent apps scrolled by `scroll`: the
    /// one in front in the middle, the older ones to its left.
    fn card(&self, i: usize, scroll: f32) -> Pose {
        let (w, h) = (self.width as f32, self.height as f32);
        let behind = (self.cards().len() - 1 - i) as f32;
        Pose {
            x: (w - w * CARD) / 2.0 - behind * (w * CARD + CARD_GAP) + scroll,
            y: (h - h * CARD) / 2.0,
            scale: CARD,
            alpha: 1.0,
        }
    }

    /// The pose app `pid` is shown at now (else the screen's).
    fn now(&self, pid: u32) -> Pose {
        let l = self.shown.iter().find(|l| l.pid == pid);
        l.map_or(Pose::FULL, Layer::pose)
    }

    /// The recent apps: the app in front shrinks to its card, the others'
    /// fade in beside it. False: no app.
    pub fn show_recents(&mut self) -> bool {
        let cards = self.cards();
        if cards.is_empty() {
            return false;
        }
        if self.recents.is_none() {
            self.recents = Some(0.0);
            let top = self.focus();
            // the launcher in front: it fades under the cards
            let mut layers: Vec<Moving> = (top.filter(|&t| Some(t) == self.home))
                .map(|home| Moving {
                    pid: home,
                    from: Pose::FULL,
                    to: Pose::FULL.faded(0.0),
                    input: false,
                })
                .into_iter()
                .collect();
            for (i, &pid) in cards.iter().enumerate() {
                let to = self.card(i, 0.0);
                let from = if Some(pid) == top { self.now(pid) } else { to.faded(0.0) };
                layers.push(Moving {
                    pid,
                    from,
                    to,
                    input: false,
                });
            }
            self.go(self.recents_anim(), layers);
        }
        true
    }

    /// Out of the recent apps with `pid` in front: its card grows to the
    /// screen, the others fade where they are.
    pub fn pick(&mut self, pid: u32) {
        if !self.apps.contains(&pid) {
            return;
        }
        let Some(scroll) = self.recents.take() else {
            return;
        };
        let cards = self.cards();
        let mut layers: Vec<Moving> = Vec::new();
        if Some(pid) == self.home {
            // the launcher: it fades in under the cards
            layers.push(Moving {
                pid,
                from: Pose::FULL.faded(0.0),
                to: Pose::FULL,
                input: true,
            });
        }
        for (i, &p) in cards.iter().enumerate().filter(|c| *c.1 != pid) {
            let from = self.now_or(p, self.card(i, scroll));
            layers.push(Moving {
                pid: p,
                from,
                to: from.faded(0.0),
                input: false,
            });
        }
        if let Some(at) = cards.iter().position(|&p| p == pid) {
            layers.push(Moving {
                pid,
                from: self.now_or(pid, self.card(at, scroll)),
                to: Pose::FULL,
                input: true,
            });
        }
        self.apps.retain(|&p| p != pid);
        self.apps.push(pid);
        self.go(self.recents_anim(), layers);
    }

    fn now_or(&self, pid: u32, or: Pose) -> Pose {
        let l = self.shown.iter().find(|l| l.pid == pid);
        l.map_or(or, Layer::pose)
    }

    /// What the screen shows at `now` (the first frame of a transition
    /// starts its clock; its last one, where it ends, ends it).
    pub fn scene(&mut self, now: u64) -> Scene {
        let mut layers = Vec::new();
        let size = (self.width, self.height);
        let mut animating = false;
        if let Some(m) = &mut self.moving {
            let start = *m.start.get_or_insert(now);
            let run = (now.saturating_sub(start) as f32 / DURATION_US as f32).min(1.0);
            let v = fast_out_slow_in(run);
            for l in &m.layers {
                let p = l.from.lerp(&l.to, v);
                layers.push(Layer::at(l.pid, window::APP, size, p, l.input));
            }
            animating = run < 1.0;
            if !animating {
                self.moving = None;
            }
        } else if let Some(scroll) = self.recents {
            for (i, &pid) in self.cards().iter().enumerate() {
                let mut card = self.card(i, scroll);
                if let Some((p, up)) = self.lift
                    && p == pid
                {
                    card = self.lifted(card, up);
                }
                layers.push(Layer::at(pid, window::APP, size, card, false));
            }
        } else if let Some(&top) = self.apps.last() {
            layers.push(Layer::at(top, window::APP, size, Pose::FULL, true));
        }
        if let Some(&bar) = self.bars.last() {
            let mut l = Layer::at(bar, window::STATUS_BAR, size, Pose::FULL, true);
            l.rows = self.bar_rows;
            layers.push(l);
        }
        self.shown.clone_from(&layers);
        Scene { layers, animating }
    }

    /// What the status bar covers of the apps' top: its height while one
    /// shows.
    pub fn inset_top(&self) -> i32 {
        if self.bars.is_empty() {
            0
        } else {
            self.bar_height
        }
    }

    /// Where a touch goes (`what` -2 a finger down, -3 it moved, -4 it
    /// lifted; (`x`, `y`) on the screen): the window that takes input under
    /// the finger where it went down, until it lifts, and the point in that
    /// window (as it is placed now, or was when it left the screen). None:
    /// no window there, or the recent apps took it (a drag scrolls them, a
    /// tap picks an app).
    pub fn touch(&mut self, what: i32, x: i32, y: i32, finger: usize) -> Option<(u32, i32, i32)> {
        let f = finger % FINGERS;
        if what == -2 {
            let hit = self.shown.iter().rev().find(|l| l.input && l.contains(x, y));
            self.fingers[f] = hit.map(|l| (l.pid, l.x, l.y, l.scale));
            if hit.is_none()
                && self.drag.is_none()
                && let Some(scroll) = self.recents
            {
                let cards = self.cards();
                let card = self.shown.iter().rev().find(|l| cards.contains(&l.pid) && l.contains(x, y));
                self.drag = Some(Drag {
                    finger: f,
                    x0: x,
                    y0: y,
                    scroll0: scroll,
                    card: card.map(|l| l.pid),
                    way: Way::Still,
                });
            }
        }
        if let Some(d) = &mut self.drag
            && d.finger == f
        {
            let (dx, dy) = (x - d.x0, y - d.y0);
            if d.way == Way::Still && (dx.abs() > SLOP || dy.abs() > SLOP) {
                d.way = match d.card {
                    Some(_) if dy < 0 && dy.abs() > dx.abs() => Way::Up,
                    _ => Way::Across,
                };
            }
            let d = *d;
            if what == -4 {
                self.drag = None;
            }
            if self.recents.is_some() {
                match (d.way, d.card) {
                    (Way::Across, _) => {
                        let w = self.width as f32;
                        let most = (self.cards().len().max(1) - 1) as f32 * (w * CARD + CARD_GAP);
                        self.recents = Some((d.scroll0 + dx as f32).clamp(0.0, most));
                    }
                    (Way::Up, Some(pid)) => {
                        let up = (-dy).max(0) as f32;
                        self.lift = Some((pid, up));
                        if what == -4 {
                            self.let_go(pid, up);
                            self.lift = None;
                        }
                    }
                    _ if what == -4 => self.tap(x, y),
                    _ => {}
                }
            }
            return None;
        }
        let (pid, ox, oy, scale) = self.fingers[f].as_mut()?;
        if let Some(l) = self.shown.iter().find(|l| l.pid == *pid) {
            (*ox, *oy, *scale) = (l.x, l.y, l.scale);
        }
        let at = |v: i32, o: i32| round((v - o) as f32 / *scale);
        let to = (*pid, at(x, *ox), at(y, *oy));
        if what == -4 {
            self.fingers[f] = None;
        }
        Some(to)
    }

    /// A tap on the recent apps: the card under it in front, else the one
    /// that was.
    fn tap(&mut self, x: i32, y: i32) {
        let cards = self.cards();
        let card = self.shown.iter().rev().find(|l| cards.contains(&l.pid) && l.contains(x, y));
        if let Some(pid) = card.map(|l| l.pid).or(self.focus()) {
            self.pick(pid);
        }
    }
}

/// App `pid` staying in front of the screen (under one that moves).
fn still(pid: u32) -> Moving {
    Moving {
        pid,
        from: Pose::FULL,
        to: Pose::FULL,
        input: true,
    }
}

#[cfg(test)]
mod tests;
