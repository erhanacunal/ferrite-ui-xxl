//! Golden tests of the screen and of each window: the board on the host
//! (`ferrite_cc::sim`) boots the status bar and the launcher, starts two
//! apps from the launcher, switches between them, shows the recent apps
//! and closes one there; at each step a hash of the screen's pixels and of
//! the windows' is compared with `tests/golden.txt`.
//!
//! A difference fails the test and writes the pictures (BMP) into
//! `target/golden/`, the screen's and the windows' that differ, to look
//! at. `FERRITE_BLESS=1 cargo test -p ferrite-cc --test golden` writes the
//! pictures of every step there and takes the new hashes as the golden
//! ones (after looking at them).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ferrite_cc::sim::{self, Dirs, HEIGHT, LAUNCHER, STATUS_BAR, Sim, WIDTH};

const VIEWS: &str = "com.example.views";
const ANIMATION: &str = "com.example.animation";

fn golden_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden.txt")
}

fn out_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/golden")
}

/// The steps' hashes, compared (or blessed) at the end.
struct Golden {
    want: BTreeMap<String, u64>,
    got: BTreeMap<String, u64>,
    bless: bool,
    wrong: Vec<String>,
}

impl Golden {
    fn new() -> Golden {
        let text = std::fs::read_to_string(golden_file()).unwrap_or_default();
        let want = (text.lines())
            .filter_map(|l| {
                let (name, h) = l.split_once(' ')?;
                Some((name.to_string(), u64::from_str_radix(h.trim(), 16).ok()?))
            })
            .collect();
        let bless = std::env::var_os("FERRITE_BLESS").is_some_and(|v| v != "0");
        let _ = std::fs::create_dir_all(out_dir());
        Golden {
            want,
            got: BTreeMap::new(),
            bless,
            wrong: Vec::new(),
        }
    }

    /// One picture: its hash against the golden one.
    fn check(&mut self, name: &str, pixels: &[u32], w: usize, h: usize) {
        let got = sim::hash(&pixels[..w * h]);
        let same = self.want.get(name) == Some(&got);
        if !same {
            self.wrong.push(format!(
                "{name}: {got:016x}, golden {}",
                self.want.get(name).map_or("none".into(), |h| format!("{h:016x}"))
            ));
        }
        if !same || self.bless {
            let path = out_dir().join(format!("{name}.bmp"));
            std::fs::write(&path, sim::bmp(pixels, w, h)).unwrap();
        }
        assert!(self.got.insert(name.into(), got).is_none(), "{name} twice");
    }

    /// The screen and the windows of `apps` (by package).
    fn step(&mut self, s: &Sim, name: &str, apps: &[&str]) {
        self.check(&format!("{name}.screen"), s.screen(), WIDTH as usize, HEIGHT as usize);
        for app in apps {
            let pid = s.pid(app).unwrap_or_else(|| panic!("{name}: {app} doesn't run"));
            let (px, w, h) = s.window(pid).unwrap_or_else(|| panic!("{name}: {app} has no window"));
            let short = app.rsplit('.').next().unwrap();
            self.check(&format!("{name}.{short}"), px, w, h);
        }
    }

    fn finish(self) {
        if self.bless {
            let text: String = (self.got.iter())
                .map(|(n, h)| format!("{n} {h:016x}\n"))
                .collect();
            std::fs::write(golden_file(), text).unwrap();
            eprintln!("blessed {} pictures (in {})", self.got.len(), out_dir().display());
            return;
        }
        let missing: Vec<&String> = self.want.keys().filter(|k| !self.got.contains_key(*k)).collect();
        assert!(
            self.wrong.is_empty() && missing.is_empty(),
            "pictures differ from the golden ones (written into {}):\n{}\nnot made: {missing:?}\n\
             (if they are right: FERRITE_BLESS=1 cargo test -p ferrite-cc --test golden)",
            out_dir().display(),
            self.wrong.join("\n")
        );
    }
}

/// The middle of the launcher's tile `i` (5 in a row, as the launcher
/// lays them out).
fn tile(i: i32) -> (i32, i32) {
    // 32 px padding, columns sharing the width; the first row under the
    // title (40 px text, 24 px spacing) and the bar
    let w = (WIDTH - 64) / 5;
    (32 + w * (i % 5) + w / 2, BAR + 32 + 47 + 24 + 88 + 200 * (i / 5))
}

const BAR: i32 = sim::BAR_HEIGHT;
const SECOND: u64 = 1_000_000;

#[test]
fn launcher_two_apps_switching() {
    let packages = Dirs::examples(&["statusbar", "launcher", "views", "animation"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new();
    s.boot(&[]).unwrap();
    s.run_for(SECOND);
    g.step(&s, "1-home", &[STATUS_BAR, LAUNCHER]);

    // the launcher's tiles: views, animation (the order of the packages)
    s.tap(tile(0).0, tile(0).1);
    assert!(s.pid(VIEWS).is_some(), "{:?}", s.log);
    s.run_for(150_000);
    g.step(&s, "2-views-opening", &[]);
    s.settle(SECOND);
    g.step(&s, "3-views", &[VIEWS]);

    // a tap on its button: + 10
    s.tap(WIDTH / 2, HEIGHT - 40);
    s.run_for(100_000);
    g.step(&s, "4-views-50", &[VIEWS]);

    s.home();
    s.run_for(150_000);
    g.step(&s, "5-home-going", &[]);
    s.settle(SECOND);
    s.tap(tile(1).0, tile(1).1);
    s.settle(SECOND);
    assert!(s.pid(ANIMATION).is_some(), "{:?}", s.log);
    g.step(&s, "6-animation", &[]);

    // the recent apps: the two apps' cards, not the launcher
    s.recents();
    s.settle(SECOND);
    g.step(&s, "7-recents", &[]);
    let cards: Vec<u32> = s.scene().layers.iter().filter(|l| l.scale < 1.0).map(|l| l.pid).collect();
    assert_eq!(cards, [s.pid(VIEWS).unwrap(), s.pid(ANIMATION).unwrap()]);

    // the animation's card (in front, in the middle) swiped up: it ends
    let (cx, cy) = (WIDTH / 2, HEIGHT / 2);
    s.drag((cx, cy), (cx, cy - 300), 6);
    s.settle(SECOND);
    g.step(&s, "8-closed", &[]);
    assert!(s.pid(ANIMATION).is_none());
    assert!(s.ended.iter().any(|e| e.1 == ANIMATION && e.2 == "killed"));

    // the views' card, now in the middle: a tap, it is in front again
    s.tap(cx, cy);
    s.settle(SECOND);
    g.step(&s, "9-views-again", &[VIEWS, STATUS_BAR]);
    assert_eq!(s.wm.focus(), s.pid(VIEWS));
    g.finish();
}

#[test]
fn the_sim_is_deterministic() {
    let run = || {
        let packages = Dirs::examples(&["statusbar", "launcher", "views", "animation"]).unwrap();
        let mut s = Sim::new(Box::new(packages));
        s.boot(&[ANIMATION]).unwrap();
        s.run_for(SECOND / 2);
        s.recents();
        s.run_for(SECOND / 10);
        (sim::hash(s.screen()), s.log.clone())
    };
    assert_eq!(run(), run());
}
