//! The window manager (docs/plan.md, "Windows and the compositor", step 3):
//! which windows show, in what order, which one has the focus, where a
//! touch goes and how a change of the app in front is animated. It decides;
//! the compositor (the board's `display.rs`) shows what it says.
//!
//! A window is a process that has shown a frame, of its app's kind
//! (`ferrite_format::window`). The apps are a stack: the top one is in
//! front and has the focus; a new one goes on top, [`Manager::raise`] puts
//! another there, one that ends leaves it. The newest status bar lies over
//! them along the top (its height: the apps' top inset).
//!
//! A change of the app in front is a [`Transition`] of one layer over the
//! app under it: the one coming slides in from the right or fades in, the
//! one going slides out to the right or fades out (Android's "open" and
//! "close"), along [`fast_out_slow_in`] in [`DURATION_US`]. Only a layer's
//! place and plane alpha change, so the FIMD shows it with no drawing: the
//! [`Scene`]'s [`planes`](Scene::planes) say which FIMD window shows which
//! layer (the bottom one, when it covers the screen, on window 0; the
//! others over it).
//!
//! Times are µs from any start (the board's `Instant`).

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

use ferrite_format::window;

/// How long a transition takes.
pub const DURATION_US: u64 = 300_000;
/// FIMD windows: 0 at the bottom (a whole-screen buffer, no place or
/// alpha), 1-4 over it.
pub const PLANES: usize = 5;
/// Fingers told apart (a touch's id).
pub const FINGERS: usize = 16;

/// How the app in front changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anim {
    /// at once
    None,
    /// in from the right, out to the right
    Slide,
    /// its alpha up, or down
    Fade,
}

impl Anim {
    pub fn by_name(name: &str) -> Option<Anim> {
        match name {
            "none" => Some(Anim::None),
            "slide" => Some(Anim::Slide),
            "fade" => Some(Anim::Fade),
            _ => None,
        }
    }
}

/// A change of the app in front, running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub anim: Anim,
    /// the app that comes (`enter`) or goes
    pub pid: u32,
    pub enter: bool,
    /// the app under it (None: the background)
    pub under: Option<u32>,
    /// when its first frame was shown ([`Manager::scene`])
    start: Option<u64>,
}

/// A window shown: its place on the screen, its size and plane alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    pub pid: u32,
    pub kind: u16,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub alpha: u8,
    /// touches go to it (not to an app that is going)
    pub input: bool,
}

impl Layer {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x - self.x < self.width && y - self.y < self.height
    }
}

/// A FIMD window's layer: `pid`'s surface at (`x`, `y`) with `alpha`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plane {
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub alpha: u8,
}

/// What the screen shows: the layers from the bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scene {
    pub layers: Vec<Layer>,
    /// a transition runs: the next frame differs
    pub animating: bool,
}

impl Scene {
    /// Which FIMD window shows which layer: the bottom one on window 0 if
    /// it covers the screen as it is (else window 0 shows the background),
    /// the others on 1.. in order. Layers not seen (off the screen,
    /// transparent) take none; past the windows there are, the lowest are
    /// left out.
    pub fn planes(&self, width: i32, height: i32) -> [Option<Plane>; PLANES] {
        let mut out = [None; PLANES];
        let seen = |l: &&Layer| {
            l.alpha > 0 && l.x < width && l.y < height && l.x + l.width > 0 && l.y + l.height > 0
        };
        let mut layers: Vec<&Layer> = self.layers.iter().filter(seen).collect();
        let plane = |l: &Layer| Plane {
            pid: l.pid,
            x: l.x,
            y: l.y,
            alpha: l.alpha,
        };
        if let Some(l) = layers.first()
            && (l.x, l.y, l.width, l.height, l.alpha) == (0, 0, width, height, 255)
        {
            out[0] = Some(plane(l));
            layers.remove(0);
        }
        let skip = layers.len().saturating_sub(PLANES - 1);
        for (o, l) in out[1..].iter_mut().zip(&layers[skip..]) {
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

/// The windows and what the screen shows of them.
pub struct Manager {
    width: i32,
    height: i32,
    bar_height: i32,
    /// the apps' windows, the one in front last
    apps: Vec<u32>,
    /// the status bars', the newest (shown) last
    bars: Vec<u32>,
    transition: Option<Transition>,
    /// how an app that starts comes, and how one that ends goes
    pub open: Anim,
    pub close: Anim,
    /// the last [`scene`](Self::scene)'s layers: what touches hit
    shown: Vec<Layer>,
    /// per finger down: its window and the window's place then
    fingers: [Option<(u32, i32, i32)>; FINGERS],
}

impl Manager {
    /// For a screen of `width` x `height`, a status bar `bar_height` high.
    pub const fn new(width: i32, height: i32, bar_height: i32) -> Manager {
        Manager {
            width,
            height,
            bar_height,
            apps: Vec::new(),
            bars: Vec::new(),
            transition: None,
            open: Anim::Slide,
            close: Anim::Slide,
            shown: Vec::new(),
            fingers: [None; FINGERS],
        }
    }

    /// A window's size by its kind: an app's is the screen, whatever lies
    /// over it.
    pub fn size(&self, kind: u16) -> (i32, i32) {
        match kind {
            window::STATUS_BAR => (self.width, self.bar_height),
            _ => (self.width, self.height),
        }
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
        for &(pid, kind) in live {
            if self.apps.contains(&pid) || self.bars.contains(&pid) {
                continue;
            }
            match kind {
                window::STATUS_BAR => self.bars.push(pid),
                _ => {
                    let under = self.apps.last().copied();
                    self.apps.push(pid);
                    self.begin(self.open, pid, true, under);
                }
            }
        }
    }

    fn remove(&mut self, pid: u32) {
        self.bars.retain(|&p| p != pid);
        let Some(i) = self.apps.iter().position(|&p| p == pid) else {
            return;
        };
        let front = i + 1 == self.apps.len();
        self.apps.remove(i);
        if front {
            let under = self.apps.last().copied();
            self.begin(self.close, pid, false, under);
        } else if let Some(t) = &mut self.transition
            && t.under == Some(pid)
        {
            // what lies under the one moving now
            t.under = self.apps.iter().rev().find(|&&p| p != t.pid).copied();
        }
    }

    /// Puts app `pid` in front, coming by `anim`. False: no such app.
    pub fn raise(&mut self, pid: u32, anim: Anim) -> bool {
        let Some(i) = self.apps.iter().position(|&p| p == pid) else {
            return false;
        };
        if i + 1 < self.apps.len() {
            let under = self.apps.last().copied();
            self.apps.remove(i);
            self.apps.push(pid);
            self.begin(anim, pid, true, under);
        }
        true
    }

    /// A transition from now on (one running ends where it is going).
    fn begin(&mut self, anim: Anim, pid: u32, enter: bool, under: Option<u32>) {
        self.transition = (anim != Anim::None).then_some(Transition {
            anim,
            pid,
            enter,
            under,
            start: None,
        });
    }

    /// The transition running, if any.
    pub fn transition(&self) -> Option<&Transition> {
        self.transition.as_ref()
    }

    /// The app in front: keys and messages go to it.
    pub fn focus(&self) -> Option<u32> {
        self.apps.last().copied()
    }

    /// The apps, the one in front last.
    pub fn apps(&self) -> &[u32] {
        &self.apps
    }

    /// What the screen shows at `now` (the first frame of a transition
    /// starts its clock; its last one, where it ends, ends it).
    pub fn scene(&mut self, now: u64) -> Scene {
        let mut layers = Vec::new();
        let (width, height) = (self.width, self.height);
        let app = |pid: u32, x: i32, alpha: u8, input: bool| Layer {
            pid,
            kind: window::APP,
            x,
            y: 0,
            width,
            height,
            alpha,
            input,
        };
        let mut animating = false;
        match &mut self.transition {
            None => layers.extend(self.apps.last().map(|&p| app(p, 0, 255, true))),
            Some(t) => {
                let start = *t.start.get_or_insert(now);
                let run = (now.saturating_sub(start) as f32 / DURATION_US as f32).min(1.0);
                let v = fast_out_slow_in(run);
                // where the moving one is: 0 in front, 1 away
                let away = if t.enter { 1.0 - v } else { v };
                let (x, alpha) = match t.anim {
                    Anim::Slide => ((width as f32 * away + 0.5) as i32, 255),
                    _ => (0, (255.0 * (1.0 - away) + 0.5) as u8),
                };
                layers.extend(t.under.map(|p| app(p, 0, 255, true)));
                layers.push(app(t.pid, x, alpha, t.enter));
                animating = run < 1.0;
                if !animating {
                    self.transition = None;
                }
            }
        }
        if let Some(&bar) = self.bars.last() {
            layers.push(Layer {
                pid: bar,
                kind: window::STATUS_BAR,
                x: 0,
                y: 0,
                width: self.width,
                height: self.bar_height,
                alpha: 255,
                input: true,
            });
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
    /// window's place (as it is now, or as it was when it left the screen).
    pub fn touch(&mut self, what: i32, x: i32, y: i32, finger: usize) -> Option<(u32, i32, i32)> {
        let f = finger % FINGERS;
        if what == -2 {
            self.fingers[f] = self
                .shown
                .iter()
                .rev()
                .find(|l| l.input && l.alpha > 0 && l.contains(x, y))
                .map(|l| (l.pid, l.x, l.y));
        }
        let (pid, ox, oy) = self.fingers[f].as_mut()?;
        if let Some(l) = self.shown.iter().find(|l| l.pid == *pid) {
            (*ox, *oy) = (l.x, l.y);
        }
        let to = (*pid, x - *ox, y - *oy);
        if what == -4 {
            self.fingers[f] = None;
        }
        Some(to)
    }
}

#[cfg(test)]
mod tests;
