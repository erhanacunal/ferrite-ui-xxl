//! Golden tests of the screen and of each window: the board on the host
//! (`ferrite_cc::sim`) boots the status bar and the launcher, starts two
//! apps from the launcher, switches between them, shows the recent apps
//! and closes one there (`switching`); a list pulled past its ends (it bounces) and
//! its thumb (`scroll`); a RecyclerView of ten thousand rows flung,
//! tapped, changed (`recycler`). At each step a hash of the screen's pixels and of
//! the windows' is compared with `tests/golden/<test>.txt`.
//!
//! A difference fails the test and writes the pictures (BMP) into
//! `target/golden/<test>/`, the screen's and the windows' that differ, to
//! look at. `FERRITE_BLESS=1 cargo test -p ferrite-cc --test golden` writes the
//! pictures of every step there and takes the new hashes as the golden
//! ones (after looking at them).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ferrite_wm::keys;
use ferrite_cc::sim::{self, Dirs, HEIGHT, LAUNCHER, STATUS_BAR, Sim, WIDTH};

const VIEWS: &str = "com.example.views";
const ANIMATION: &str = "com.example.animation";
const ERRORS: &str = "com.example.errors";
const DIALOGS: &str = "com.example.dialogs";
const FREECELL: &str = "com.example.freecell";
const SETTINGS: &str = "ferrite.settings";

/// The golden hashes of test `name`.
fn golden_file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/{name}.txt"))
}

/// Where test `name`'s pictures go.
fn out_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/golden").join(name)
}

/// The steps' hashes, compared (or blessed) at the end.
struct Golden {
    name: String,
    want: BTreeMap<String, u64>,
    got: BTreeMap<String, u64>,
    bless: bool,
    wrong: Vec<String>,
}

impl Golden {
    fn new_in(name: &str) -> Golden {
        let text = std::fs::read_to_string(golden_file(name)).unwrap_or_default();
        let want = (text.lines())
            .filter_map(|l| {
                let (name, h) = l.split_once(' ')?;
                Some((name.to_string(), u64::from_str_radix(h.trim(), 16).ok()?))
            })
            .collect();
        let bless = std::env::var_os("FERRITE_BLESS").is_some_and(|v| v != "0");
        let _ = std::fs::create_dir_all(out_dir(name));
        Golden {
            name: name.into(),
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
            let path = out_dir(&self.name).join(format!("{name}.bmp"));
            std::fs::write(&path, sim::bmp(pixels, w, h)).unwrap();
        }
        assert!(self.got.insert(name.into(), got).is_none(), "{name} twice");
    }

    /// The screen and the windows of `apps` (by package).
    fn step(&mut self, s: &Sim, name: &str, apps: &[&str]) {
        self.check(&format!("{name}.screen"), s.screen(), WIDTH as usize, HEIGHT as usize);
        for app in apps {
            let pid = s.pid(app).unwrap_or_else(|| {
                let last = &s.log[s.log.len().saturating_sub(6)..];
                panic!("{name}: {app} doesn't run: {last:#?}")
            });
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
            let file = golden_file(&self.name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
            eprintln!("blessed {} pictures (in {})", self.got.len(), out_dir(&self.name).display());
            return;
        }
        let missing: Vec<&String> = self.want.keys().filter(|k| !self.got.contains_key(*k)).collect();
        assert!(
            self.wrong.is_empty() && missing.is_empty(),
            "pictures differ from the golden ones (written into {}):\n{}\nnot made: {missing:?}\n\
             (if they are right: FERRITE_BLESS=1 cargo test -p ferrite-cc --test golden)",
            out_dir(&self.name).display(),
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
/// The OK of the system's dialog for an app that stopped (`errors`).
const STOPPED_OK: (i32, i32) = (868, 528);
/// The buttons of `examples/dialogs`' standard dialogs: Error, Warning,
/// Info, Success, Ask.
const STANDARD: [(i32, i32); 5] = [(74, 536), (188, 536), (296, 536), (406, 536), (514, 536)];
const SECOND: u64 = 1_000_000;

#[test]
fn launcher_two_apps_switching() {
    let packages = Dirs::examples(&["statusbar", "launcher", "views", "animation"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("switching");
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
    // the apps frozen meanwhile: the animation's card the same a second
    // later, its process run not one instruction more
    let still = sim::hash(s.screen());
    let steps = s.steps(s.pid(ANIMATION).unwrap());
    s.run_for(SECOND);
    assert_eq!(sim::hash(s.screen()), still);
    assert_eq!(s.steps(s.pid(ANIMATION).unwrap()), steps);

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

/// Android's back key: out of the recent apps to the app in front, then
/// (no dialog, no keyboard) the app leaves for the launcher.
#[test]
fn back_leaves_recents_then_the_app() {
    let packages = Dirs::examples(&["statusbar", "launcher", "views"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    s.boot(&[VIEWS]).unwrap();
    s.settle(SECOND);
    let views = s.pid(VIEWS).unwrap();
    assert_eq!(s.wm.focus(), Some(views));
    s.recents();
    s.settle(SECOND);
    assert!(s.wm.recents());
    s.back();
    s.settle(SECOND);
    assert!(!s.wm.recents());
    assert_eq!(s.wm.focus(), Some(views));
    s.back();
    s.settle(SECOND);
    assert_ne!(s.wm.focus(), Some(views), "{:?}", s.log);
    assert!(s.pid(VIEWS).is_some(), "it went behind, not away: {:?} {:?}", s.ended, s.log);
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

#[test]
fn scroll_bounces_and_shows_its_thumb() {
    const SCROLL: &str = "com.example.scroll";
    let packages = Dirs::examples(&["statusbar", "launcher", "scroll"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    s.wm.open = ferrite_wm::Anim::None;
    s.boot(&[SCROLL]).unwrap();
    s.settle(SECOND);
    let mut g = Golden::new_in("scroll");
    g.step(&s, "1-top", &[]);
    // pulled down at the top: it goes on down, less than the finger, the
    // thumb shows
    s.touch(-2, 900, 300);
    for y in (320..=600).step_by(20) {
        s.run_for(sim::FRAME_US);
        s.touch(-3, 900, y);
    }
    s.run_for(sim::FRAME_US);
    g.step(&s, "2-pulled", &[]);
    // let go: it springs back
    s.touch(-4, 900, 600);
    s.run_for(100_000);
    g.step(&s, "3-springing", &[]);
    s.run_for(400_000);
    g.step(&s, "4-back", &[]);
    // a slow drag up: it scrolls, the thumb further down
    s.drag((900, 700), (900, 400), 30);
    g.step(&s, "5-scrolled", &[]);
    // nothing for two seconds (the drag's little fling ends): the thumb
    // has faded
    s.run_for(2 * SECOND);
    g.step(&s, "6-faded", &[]);
    // flung back to the top hard: it reaches it fast, goes on past it,
    // springs
    s.drag((900, 300), (900, 700), 4);
    s.run_for(50_000);
    g.step(&s, "7-flung-past", &[]);
    s.run_for(100_000);
    g.step(&s, "8-flung-springing", &[]);
    s.run_for(SECOND);
    g.step(&s, "9-flung-rest", &[]);
    let _ = s.pid(SCROLL).expect("it runs");
    g.finish();
}

#[test]
fn a_recycler_view_of_ten_thousand_rows() {
    const LIST: &str = "com.example.list";
    let packages = Dirs::examples(&["statusbar", "launcher", "list"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    s.wm.open = ferrite_wm::Anim::None;
    s.boot(&[LIST]).unwrap();
    s.settle(SECOND);
    let mut g = Golden::new_in("recycler");
    g.step(&s, "1-top", &[]);
    // a slow drag up: it scrolls, rows come in at the bottom
    s.drag((900, 700), (900, 300), 30);
    s.run_for(2 * SECOND);
    g.step(&s, "2-dragged", &[]);
    // flung hard, three times: far down, the views the same few
    for _ in 0..3 {
        s.drag((900, 750), (900, 250), 4);
        s.run_for(SECOND / 2);
    }
    s.run_for(3 * SECOND);
    g.step(&s, "3-flung", &[]);
    // a row's button (the second row's, on the right)
    s.tap(1204, 370);
    s.run_for(SECOND);
    g.step(&s, "4-tapped", &[]);
    // the row above it (index 80, "Row 81") removed: the tapped one moves
    // up into its place
    let pid = s.pid(LIST).expect("it runs");
    s.send(Some(pid), 3, 80, None);
    // (the app's animations aren't the window manager's: run for them)
    s.run_for(SECOND);
    g.step(&s, "5-removed", &[]);
    // a row put at the start, out of sight: what shows stays where it is
    let removed = sim::hash(s.screen());
    s.send(Some(pid), 4, 0, None);
    s.run_for(SECOND);
    assert_eq!(sim::hash(s.screen()), removed);
    // the last row, and pulled on past it: it goes on up
    s.send(Some(pid), 2, 9999, None);
    s.settle(SECOND);
    g.step(&s, "6-end", &[]);
    s.touch(-2, 900, 600);
    for y in (300..=580).rev().step_by(20) {
        s.run_for(sim::FRAME_US);
        s.touch(-3, 900, y);
    }
    s.run_for(sim::FRAME_US);
    g.step(&s, "7-pulled-past", &[]);
    // let go, and flung back while it springs: what is past the end goes
    // all the same (rows drawn as before, nothing moved)
    s.touch(-4, 900, 300);
    s.run_for(50_000);
    s.send(Some(pid), 1, -3000, None);
    s.run_for(2 * SECOND);
    g.step(&s, "7a-flung-from-past", &[]);
    // back to the start: the new row first
    s.send(Some(pid), 2, 0, None);
    s.settle(SECOND);
    g.step(&s, "8-start", &[]);
    // the tapped row again (index 81 now), bound from the app's count
    s.send(Some(pid), 2, 81, None);
    s.settle(SECOND);
    g.step(&s, "9-tapped-again", &[]);
    // removed again, caught halfway: the one that went fading out where
    // it was, those below sliding up into its place
    s.send(Some(pid), 3, 82, None);
    s.run_for(120_000);
    g.step(&s, "10-removing", &[]);
    s.run_for(SECOND);
    // smoothly to row 90: it scrolls till the row shows whole, at the end
    s.send(Some(pid), 5, 90, None);
    s.run_for(80_000);
    g.step(&s, "11-smooth-going", &[]);
    s.run_for(SECOND);
    g.step(&s, "12-smooth-there", &[]);
    // far away (row 5000): jumped near it first, then the rest smoothly
    s.send(Some(pid), 5, 5000, None);
    s.run_for(2 * SECOND);
    g.step(&s, "13-smooth-far", &[]);
    // three across: a grid, the same row first
    s.send(Some(pid), 6, 3, None);
    s.run_for(SECOND);
    g.step(&s, "14-grid", &[]);
    // flung in the grid, then a row put in: those after it move on one
    s.send(Some(pid), 1, 4000, None);
    s.run_for(3 * SECOND);
    g.step(&s, "15-grid-flung", &[]);
    s.send(Some(pid), 4, 5040, None);
    s.run_for(120_000);
    g.step(&s, "16-grid-inserting", &[]);
    s.run_for(SECOND);
    g.step(&s, "17-grid-inserted", &[]);
    g.finish();
}

#[test]
fn input_fields_and_the_soft_keyboard() {
    const INPUT: &str = "com.example.input";
    let packages = Dirs::examples(&["statusbar", "launcher", "input"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    s.wm.open = ferrite_wm::Anim::None;
    s.boot(&[INPUT]).unwrap();
    // (not settle: the caret blinks)
    s.run_for(SECOND);
    let mut g = Golden::new_in("input");
    // the name field has the focus: the keyboard slid in under the form
    g.step(&s, "1-keyboard", &[]);
    // keys on the soft keyboard: Shift, a, then the second row's s, d
    let rows = |r: i32| HEIGHT - 8 - (3 - r) * 66 - 29;
    let key = |r: i32, k: i32, indent: i32| {
        // a row of ten keys (two parts each) and spacing: the key's middle
        let w = (WIDTH - 16 - 9 * 8) as f32 / 20.0;
        (8 + ((indent as f32 + 2.0 * k as f32 + 1.0) * w) as i32 + 8 * k, rows(r))
    };
    let (x, y) = (8 + 30, rows(2));
    s.tap(x, y);
    for (k, indent) in [(0, 1), (1, 1), (2, 1)] {
        let (x, y) = key(1, k, indent);
        s.tap(x, y);
    }
    s.run_for(100_000);
    g.step(&s, "2-typed", &[INPUT]);
    // console keys: Enter to the city, "Ank", Enter sends
    let pid = s.pid(INPUT);
    for k in [10, 'A' as i32, 'n' as i32, 'k' as i32, 13] {
        s.send(pid, -1, k, None);
        s.run_for(sim::FRAME_US);
    }
    s.run_for(SECOND);
    g.step(&s, "3-sent", &[INPUT]);
    // Tab to the notes (name, city, notes); two lines, the second
    // broken between words
    let typed = |s: &mut Sim, keys: &[i32]| {
        for &k in keys {
            s.send(pid, -1, k, None);
            s.run_for(sim::FRAME_US);
        }
    };
    let text = |t: &str| t.chars().map(|c| c as i32).collect::<Vec<_>>();
    typed(&mut s, &[keys::TAB, keys::TAB, keys::TAB]);
    typed(&mut s, &text("First line"));
    typed(&mut s, &[keys::ENTER]);
    typed(&mut s, &text("then a second one, long enough to be broken between its words in the box, on the next line of it, and then some more"));
    for line in ["third", "fourth", "fifth"] {
        typed(&mut s, &[keys::ENTER]);
        typed(&mut s, &text(line));
    }
    s.run_for(SECOND);
    // five lines and one more: four show, the box scrolled to the caret
    g.step(&s, "4-notes", &[INPUT]);
    // a word selected (Ctrl+Shift+Left), copied; at the start, pasted
    typed(&mut s, &[keys::LEFT | keys::SHIFT | keys::CTRL]);
    s.run_for(SECOND / 2);
    g.step(&s, "5-selected", &[INPUT]);
    typed(&mut s, &['c' as i32 | keys::CTRL, keys::HOME | keys::CTRL, 'v' as i32 | keys::CTRL, ' ' as i32]);
    s.run_for(SECOND);
    g.step(&s, "6-pasted", &[INPUT]);
    // a double tap on "First": selected, the toolbar over it
    s.tap(150, 302);
    s.tap(150, 302);
    s.run_for(SECOND / 2);
    g.step(&s, "7-toolbar", &[INPUT]);
    // Cut: the word gone (on the clipboard), the toolbar too
    s.tap(107, 252);
    s.run_for(SECOND / 2);
    g.step(&s, "8-cut", &[INPUT]);
    // Shift+Tab: the focus back to the city, the clipboard pasted there
    typed(&mut s, &[keys::TAB | keys::SHIFT, keys::END, 'v' as i32 | keys::CTRL]);
    s.run_for(SECOND / 2);
    g.step(&s, "9-back", &[INPUT]);
    // the soft keyboard's Del held 520 ms: once, then at 400, 450, 500
    let (x, y) = (1180, rows(2));
    s.touch(-2, x, y);
    s.run_for(520_000);
    s.touch(-4, x, y);
    s.run_for(SECOND / 2);
    g.step(&s, "10-del-held", &[INPUT]);
    // a long press on the notes' "line" (the focus there), the finger on
    // into the next line: the selection from the word's start to it, the
    // toolbar when it lifts
    s.touch(-2, 120, 302);
    s.run_for(600_000);
    for x in [300, 500, 700] {
        s.touch(-3, x, 335);
        s.run_for(sim::FRAME_US);
    }
    s.touch(-4, 700, 335);
    s.run_for(SECOND / 2);
    g.step(&s, "11-long-press", &[INPUT]);
    // the end's handle dragged along its line: the selection to "line"
    let drag = |s: &mut Sim, from: (i32, i32), to: (i32, i32)| {
        s.touch(-2, from.0, from.1);
        s.run_for(sim::FRAME_US);
        for i in 1..=8 {
            let x = from.0 + (to.0 - from.0) * i / 8;
            let y = from.1 + (to.1 - from.1) * i / 8;
            s.touch(-3, x, y);
            s.run_for(sim::FRAME_US);
        }
        s.touch(-4, to.0, to.1);
        s.run_for(SECOND / 2);
    };
    drag(&mut s, (716, 366), (1110, 366));
    g.step(&s, "12-end-dragged", &[INPUT]);
    // the start's handle up a line, onto "fifth"
    drag(&mut s, (88, 333), (40, 300));
    g.step(&s, "13-start-dragged", &[INPUT]);
    // a tap in the text: the caret there, its handle under it
    s.tap(200, 368);
    s.run_for(SECOND / 2);
    g.step(&s, "14-caret", &[INPUT]);
    // its handle dragged down a line (past "third"'s end: there), then
    // tapped: Paste, Select all over it
    drag(&mut s, (208, 400), (400, 432));
    s.tap(92, 440);
    s.run_for(SECOND / 2);
    g.step(&s, "15-caret-tapped", &[INPUT]);
    // Select all: the handles at the text's ends (the first in sight)
    s.tap(203, 352);
    s.run_for(SECOND / 2);
    g.step(&s, "16-all", &[INPUT]);
    // typing takes them away
    typed(&mut s, &text("x"));
    s.run_for(SECOND / 2);
    g.step(&s, "17-typed-over", &[INPUT]);
    // a long press past the line's end: no word, the caret at the end,
    // Paste / Select all over it
    s.touch(-2, 600, 240);
    s.run_for(600_000);
    s.touch(-4, 600, 240);
    s.run_for(SECOND / 2);
    g.step(&s, "18-long-press-past", &[INPUT]);
    // the soft keyboard composes: a space, then "an" underlined; the
    // strip has it and the words learned that begin with it ("AnkF",
    // "ank": the city's text, before)
    for (x, y) in [(640, 764), (134, 632), (896, 698)] {
        s.tap(x, y);
    }
    s.run_for(SECOND / 2);
    g.step(&s, "19-composing", &[INPUT]);
    // the strip's middle word in its place, a space after it
    s.tap(640, 510);
    s.run_for(SECOND / 2);
    g.step(&s, "20-picked", &[INPUT]);
    // Shift held: caps lock ("CAPS"), two capitals
    let shift = (8 + 30, rows(2));
    s.touch(-2, shift.0, shift.1);
    s.run_for(600_000);
    s.touch(-4, shift.0, shift.1);
    s.run_for(sim::FRAME_US);
    for k in [0, 1] {
        let (x, y) = key(1, k, 1);
        s.tap(x, y);
    }
    s.run_for(SECOND / 2);
    g.step(&s, "21-caps", &[INPUT]);
    // Shift tapped: off, a small letter
    s.tap(shift.0, shift.1);
    let (x, y) = key(1, 2, 1);
    s.tap(x, y);
    s.run_for(SECOND / 2);
    g.step(&s, "22-caps-off", &[INPUT]);
    g.finish();
}

/// An app's snackbars (a caught exception, with an action; a new one in
/// the place of the one showing), and the system's error dialog in the
/// app in front (the launcher) when an app stops by an exception no one
/// catches.
#[test]
fn errors() {
    let packages = Dirs::examples(&["statusbar", "launcher", "errors"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("errors");
    s.boot(&[]).unwrap();
    s.run_for(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.settle(SECOND);
    // "Parse \"x\"": a FormatException, caught
    s.tap(100, 234);
    s.run_for(400_000);
    g.step(&s, "1-caught", &[ERRORS]);
    // its action: again (a new one in its place)
    s.tap(WIDTH / 2 + 260, HEIGHT - 16 - 30);
    s.run_for(400_000);
    assert!(s.log.iter().all(|l| !l.contains("ended")), "{:?}", s.log);
    g.step(&s, "2-again", &[ERRORS]);
    // "Uncaught": the app ends, the launcher tells
    s.tap(100, 614);
    s.run_for(SECOND);
    let pid = s.pid(ERRORS);
    assert!(pid.is_none(), "{:?}", s.log);
    assert!(
        s.log.iter().any(|l| l.contains("uncaught Ferrite.InvalidOperationException")),
        "{:?}",
        s.log
    );
    g.step(&s, "3-stopped", &[LAUNCHER]);
    // it stays till its OK
    s.run_for(4 * SECOND);
    s.tap(STOPPED_OK.0, STOPPED_OK.1);
    s.run_for(500_000);
    g.step(&s, "4-gone", &[LAUNCHER]);
    g.finish();
}

/// Dialogs: one with three buttons; one only its buttons close (a tap on
/// the scrim and Escape refused: the card pulses); a form whose change a
/// cancel would lose (ShouldCancel: a second dialog over it, above the
/// soft keyboard), discarded from there.
#[test]
fn dialogs() {
    let packages = Dirs::examples(&["statusbar", "launcher", "dialogs"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("dialogs");
    s.boot(&[]).unwrap();
    s.run_for(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.settle(SECOND);
    let pid = s.pid(DIALOGS).unwrap();
    // "Delete the photo": three buttons
    s.tap(100, 234);
    s.run_for(500_000);
    g.step(&s, "1-confirm", &[DIALOGS]);
    // "Delete": its handler, then it goes
    s.tap(852, 462);
    s.run_for(500_000);
    g.step(&s, "2-deleted", &[DIALOGS]);
    // "Only buttons close it": the scrim, then Escape, refused
    s.tap(100, 310);
    s.run_for(500_000);
    s.tap(1100, 700);
    s.run_for(50_000);
    g.step(&s, "3-pulse", &[DIALOGS]);
    s.send(Some(pid), -1, 27, None);
    s.run_for(500_000);
    g.step(&s, "4-still", &[DIALOGS]);
    // only "Not now" closes it
    s.tap(752, 474);
    s.run_for(500_000);
    // a tap on the scrim of "About" closes it (cancelable)
    s.tap(100, 156);
    s.run_for(500_000);
    s.tap(1100, 700);
    s.run_for(500_000);
    g.step(&s, "5-about-canceled", &[DIALOGS]);
    // "Edit the name": a change, then a cancel is asked about
    s.tap(100, 462);
    s.run_for(500_000);
    for c in "!?".chars() {
        s.send(Some(pid), -1, c as i32, None);
    }
    s.run_for(300_000);
    g.step(&s, "6-form", &[DIALOGS]);
    s.send(Some(pid), -1, 27, None);
    s.run_for(500_000);
    g.step(&s, "7-discard", &[DIALOGS]);
    // both go; the keyboard doesn't come back for the field that went
    s.tap(846, 462);
    s.run_for(600_000);
    g.step(&s, "8-discarded", &[DIALOGS]);
    // the standard ones (Escape closes each)
    for (i, name) in ["error", "warning", "info", "success", "ask"].iter().enumerate() {
        s.tap(STANDARD[i].0, STANDARD[i].1);
        s.run_for(500_000);
        g.step(&s, &format!("9-{name}"), &[DIALOGS]);
        s.send(Some(pid), -1, 27, None);
        s.run_for(500_000);
    }
    g.finish();
}

/// FreeCell: a deal (cards that can go home at once fly there), a tap
/// (the card to its best place), a drag onto a free cell, an undo.
#[test]
fn freecell() {
    let packages = Dirs::examples(&["statusbar", "launcher", "freecell"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("freecell");
    s.boot(&[]).unwrap();
    s.run_for(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.settle(2 * SECOND);
    assert!(s.pid(FREECELL).is_some(), "{:?}", s.log);
    g.step(&s, "1-deal", &[FREECELL]);
    // a tap on the 8 of clubs (column 5's top): to a free cell
    s.tap(715, 600);
    s.run_for(SECOND);
    g.step(&s, "2-tap", &[FREECELL]);
    // the 7 of clubs dragged onto the second free cell
    s.drag((1020, 600), (260, 200), 12);
    s.run_for(SECOND);
    g.step(&s, "3-drag", &[FREECELL]);
    // undo: it goes back
    s.tap(1033, 67);
    s.run_for(SECOND);
    g.step(&s, "4-undo", &[FREECELL]);
    // "New" in a game under way: asked first
    s.tap(1222, 67);
    s.run_for(500_000);
    g.step(&s, "5-new-asked", &[FREECELL]);
    // "New game": the new deal, each column's cards over those under them
    // (also one that was already where it goes)
    s.tap(830, 502);
    s.run_for(2 * SECOND);
    g.step(&s, "6-new-deal", &[FREECELL]);
    // the games played and won are the app's file: kept when it ends, read
    // when it starts again (a third game then)
    let stats = || {
        let f = ferrite_cc::files::read(FREECELL, "stats.prefs").unwrap_or_default();
        String::from_utf8(f).unwrap()
    };
    assert_eq!(stats(), "played=2\nwon=0\n");
    let pid = s.pid(FREECELL).unwrap();
    assert!(s.send(Some(pid), 0, 0, None));
    s.settle(2 * SECOND);
    assert!(s.pid(FREECELL).is_none(), "{:?}", s.log);
    s.tap(tile(0).0, tile(0).1);
    s.settle(2 * SECOND);
    assert_eq!(stats(), "played=3\nwon=0\n");
    g.step(&s, "7-started-again", &[FREECELL]);
    g.finish();
}

/// Settings: Network & internet (the sim's WiFi); the Display section,
/// the brightness slider dragged, the system's setting changed with it;
/// the GPU's switch off where there is none (the sim).
#[test]
fn settings() {
    let packages = Dirs::examples(&["statusbar", "launcher", "settings"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("settings");
    s.boot(&[]).unwrap();
    s.run_for(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.settle(2 * SECOND);
    assert!(s.pid(SETTINGS).is_some(), "{:?}", s.log);
    assert_eq!(s.setting("brightness").as_deref(), Some("50"));
    g.step(&s, "1-network", &[SETTINGS]);
    let pid = s.pid(SETTINGS);
    // DNS servers: the user's
    s.tap(600, 302);
    s.run_for(SECOND);
    g.step(&s, "1a-dns", &[SETTINGS]);
    s.tap(497, 424);
    s.run_for(SECOND / 2);
    for k in "4.2.2.5, 8.8.8.8".chars() {
        s.send(pid, -1, k as i32, None);
        s.run_for(sim::FRAME_US);
    }
    s.run_for(SECOND);
    g.step(&s, "1b-dns-typed", &[SETTINGS]);
    s.tap(859, 390);
    s.run_for(SECOND);
    assert_eq!(s.setting("net.dns").as_deref(), Some("4.2.2.5, 8.8.8.8"));
    g.step(&s, "1c-dns-set", &[SETTINGS]);
    // Forget: asked first, then the network is gone
    s.tap(1176, 217);
    s.run_for(SECOND);
    g.step(&s, "2-forget-asked", &[SETTINGS]);
    s.tap(852, 541);
    s.run_for(SECOND);
    assert_eq!(s.setting_info("wifi").as_deref(), Some("off"));
    g.step(&s, "3-forgotten", &[SETTINGS]);
    // Workshop: its password asked for, typed (console keys)
    s.tap(600, 508);
    s.run_for(SECOND);
    for k in "wrongpass".chars() {
        s.send(pid, -1, k as i32, None);
        s.run_for(sim::FRAME_US);
    }
    s.run_for(SECOND);
    g.step(&s, "4-password", &[SETTINGS]);
    // Connect: the wrong one, it says so
    s.tap(843, 340);
    s.run_for(SECOND);
    assert_eq!(s.setting_info("wifi").as_deref(), Some("failed"));
    g.step(&s, "5-wrong-password", &[SETTINGS]);
    // the failed network tapped: asked again, the password shown this time
    s.tap(700, 217);
    s.run_for(SECOND);
    s.tap(404, 280);
    for k in "ferrite123".chars() {
        s.send(pid, -1, k as i32, None);
        s.run_for(sim::FRAME_US);
    }
    s.run_for(SECOND);
    g.step(&s, "6-password-shown", &[SETTINGS]);
    s.tap(843, 340);
    s.run_for(SECOND);
    assert_eq!(s.setting_info("wifi").as_deref(), Some("connected"));
    assert_eq!(s.setting_info("wifi.ssid").as_deref(), Some("Workshop"));
    g.step(&s, "7-connected", &[SETTINGS]);
    // the second section, Display
    s.tap(220, 287);
    s.run_for(SECOND);
    g.step(&s, "8-display", &[SETTINGS]);
    // the thumb dragged to the right: the backlight follows
    s.drag((846, 275), (1030, 275), 10);
    s.run_for(SECOND);
    let b: u32 = s.setting("brightness").unwrap().parse().unwrap();
    assert!((75..=85).contains(&b), "brightness {b}");
    g.step(&s, "9-brighter", &[SETTINGS]);
    // the GPU's row: nothing (there is none)
    s.tap(800, 620);
    s.run_for(SECOND);
    assert_eq!(s.setting("gpu").as_deref(), Some("off"));
    // staying awake while charging: off
    s.tap(800, 490);
    s.run_for(SECOND);
    assert_eq!(s.setting("screen.stay_awake").as_deref(), Some("off"));
    // the screen's timeout: the choices, one minute taken
    s.tap(600, 405);
    s.run_for(SECOND);
    g.step(&s, "9a-timeouts", &[SETTINGS]);
    s.tap(470, 345);
    s.run_for(SECOND);
    assert_eq!(s.setting("screen.timeout").as_deref(), Some("60"));
    g.step(&s, "9b-a-minute", &[SETTINGS]);
    // Sound: the volume, its slider dragged to the left
    s.tap(220, 382);
    s.run_for(SECOND);
    g.step(&s, "9c-sound", &[SETTINGS]);
    s.drag((846, 275), (600, 275), 10);
    s.run_for(SECOND);
    let v: u32 = s.setting("volume").unwrap().parse().unwrap();
    assert!((5..=20).contains(&v), "volume {v}");
    g.step(&s, "9d-quieter", &[SETTINGS]);
    // Date & time: the network's time, the zone
    s.tap(220, 477);
    s.run_for(SECOND);
    g.step(&s, "10-time", &[SETTINGS]);
    // by hand: the time picked, an hour on
    s.tap(800, 170);
    s.run_for(SECOND);
    assert_eq!(s.setting("time.auto").as_deref(), Some("off"));
    s.tap(600, 336);
    s.run_for(SECOND);
    g.step(&s, "11-time-picker", &[SETTINGS]);
    s.tap(578, 360);
    s.run_for(SECOND / 2);
    s.tap(869, 523);
    s.run_for(SECOND);
    // 12-hour time: the bar says so too
    s.tap(800, 598);
    s.run_for(2 * SECOND);
    assert_eq!(s.setting("time.24h").as_deref(), Some("off"));
    g.step(&s, "12-an-hour-on", &[SETTINGS]);
    s.tap(600, 468);
    s.run_for(SECOND);
    g.step(&s, "13-zones", &[SETTINGS]);
    // Berlin: two hours back; the network's time again
    s.tap(530, 315);
    s.run_for(SECOND);
    assert_eq!(s.setting("time.zone").as_deref(), Some("60"));
    g.step(&s, "14-berlin", &[SETTINGS]);
    s.tap(800, 170);
    s.run_for(2 * SECOND);
    g.step(&s, "15-automatic", &[SETTINGS]);
    // Battery: the level, the last day; the status bar's percentage off
    s.tap(220, 667);
    s.run_for(SECOND);
    g.step(&s, "16-battery", &[SETTINGS]);
    s.tap(1183, 587);
    s.run_for(2 * SECOND);
    g.step(&s, "17-no-percentage", &[SETTINGS]);
    // About, past the list's end: the device, its software and hardware
    s.drag((220, 700), (220, 400), 10);
    s.run_for(SECOND);
    s.tap(220, 762);
    s.run_for(SECOND);
    g.step(&s, "18-about", &[SETTINGS]);
    g.finish();
}

/// Settings' Apps, on the PackageManager: the list, FreeCell's info (an
/// installed app, running, with a file), force stop, clear storage,
/// uninstall.
#[test]
fn apps() {
    let packages = Dirs::examples(&["statusbar", "launcher", "settings", "freecell"])
        .unwrap()
        .installed(&[FREECELL]);
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("apps");
    s.boot(&[FREECELL]).unwrap();
    s.run_for(SECOND);
    assert!(s.pid(FREECELL).is_some(), "{:?}", s.log);
    s.start(SETTINGS).unwrap();
    s.settle(2 * SECOND);
    s.tap(220, 572);
    s.run_for(SECOND);
    g.step(&s, "1-list", &[SETTINGS]);
    // the storage, the apps by size
    s.tap(220, 762);
    s.run_for(SECOND);
    g.step(&s, "1a-storage", &[SETTINGS]);
    s.tap(700, 370);
    s.run_for(SECOND);
    g.step(&s, "1b-by-size", &[SETTINGS]);
    // FreeCell's info, in Apps
    s.tap(600, 219);
    s.run_for(SECOND);
    g.step(&s, "2-info", &[SETTINGS]);
    // force stop: asked first
    s.tap(630, 266);
    s.run_for(SECOND);
    g.step(&s, "3-stop-asked", &[SETTINGS]);
    s.tap(831, 502);
    s.run_for(SECOND);
    assert!(s.pid(FREECELL).is_none(), "{:?}", s.log);
    assert!(s.log.iter().any(|l| l.contains("freecell ended: killed")), "{:?}", s.log);
    // its storage: asked, then gone
    s.tap(1143, 761);
    s.run_for(SECOND);
    g.step(&s, "4-stopped-clear-asked", &[SETTINGS]);
    assert!(!ferrite_cc::files::list(FREECELL).is_empty());
    s.tap(852, 502);
    s.run_for(SECOND);
    assert!(ferrite_cc::files::list(FREECELL).is_empty());
    g.step(&s, "5-cleared", &[SETTINGS]);
    // uninstalled: back to the list, without it
    s.tap(752, 266);
    s.run_for(SECOND);
    g.step(&s, "6-uninstall-asked", &[SETTINGS]);
    s.tap(869, 502);
    s.run_for(SECOND);
    assert!(s.log.iter().any(|l| l.contains("freecell: uninstalled")), "{:?}", s.log);
    g.step(&s, "7-uninstalled", &[SETTINGS]);
    // the launcher (the PackageManager's apps) without it
    s.tap(113, 16);
    s.settle(2 * SECOND);
    g.step(&s, "8-home", &[]);
    g.finish();
}

/// The permissions an installed app asks for (Files, installed here): asked with their
/// reasons at its first start from the launcher (it starts only then, with what was
/// allowed), not again; in Settings' info a switch each, one turned off stopping it.
#[test]
fn permissions() {
    let packages = Dirs::examples(&["statusbar", "launcher", "files", "settings"])
        .unwrap()
        .installed(&["ferrite.files"]);
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("permissions");
    s.boot(&[]).unwrap();
    s.settle(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.run_for(SECOND);
    g.step(&s, "1-asked", &[]);
    assert!(s.pid("ferrite.files").is_none(), "{:?}", s.log);
    s.tap(ALLOW.0, ALLOW.1);
    s.settle(2 * SECOND);
    g.step(&s, "2-allowed", &[]);
    assert!(s.pid("ferrite.files").is_some(), "{:?}", s.log);
    // not asked again
    s.home();
    s.settle(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.settle(SECOND);
    g.step(&s, "3-again", &[]);
    // Settings, Apps, Files' info: its permissions
    s.home();
    s.settle(SECOND);
    s.tap(tile(1).0, tile(1).1);
    s.settle(2 * SECOND);
    s.tap(220, 572);
    s.run_for(SECOND);
    s.tap(600, 219);
    s.run_for(SECOND);
    s.drag((900, 700), (900, 300), 10);
    s.run_for(3 * SECOND);
    g.step(&s, "4-info", &[SETTINGS]);
    // every app's files refused: it stops
    s.tap(ALL_FILES_SWITCH.0, ALL_FILES_SWITCH.1);
    s.run_for(SECOND);
    g.step(&s, "5-refused", &[SETTINGS]);
    assert!(s.pid("ferrite.files").is_none(), "{:?}", s.log);
    g.finish();
}

/// The permission dialog's Allow (`PackageManager.StartApp`), Settings' switch of Files'
/// `all_files` (its info scrolled to the end).
const ALLOW: (i32, i32) = (846, 540);
const ALL_FILES_SWITCH: (i32, i32) = (1183, 622);

/// `SharedMemory` between two of the sim's processes (`examples/ping`, `echo`): the round
/// trips, a megabyte of ints summed by the echo where it is, the same region given only to
/// read.
#[test]
fn shared_memory_between_processes() {
    let packages = Dirs::examples(&["statusbar", "launcher", "echo", "ping"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    s.boot(&["com.example.echo"]).unwrap();
    s.settle(SECOND);
    s.start("com.example.ping").unwrap();
    s.settle(SECOND);
    let (echo, ping) = (s.pid("com.example.echo").unwrap(), s.pid("com.example.ping").unwrap());
    assert!(s.send(Some(ping), 0, 0, Some(&echo.to_string())));
    s.run_for(30 * SECOND);
    let log = s.log.join("\n");
    assert!(log.contains("100 round trips to"), "{log}");
    assert!(log.contains("shared 1028 KiB 20 times"), "{log}");
    assert!(log.contains("given only to read: the echo may not write it"), "{log}");
}

/// Work beside the UI (`examples/worker`, docs/threads.md step 10): the primes counted on a
/// thread, then on an isolate, the looper's frames and the busy bar going on meanwhile; a
/// thread's uncaught exception ends the app, its report naming the thread.
#[test]
fn worker() {
    const WORKER: &str = "com.example.worker";
    let packages = Dirs::examples(&["statusbar", "launcher", "worker"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("worker");
    s.boot(&[WORKER]).unwrap();
    s.run_for(SECOND);
    let pid = s.pid(WORKER).unwrap();
    g.step(&s, "1-started", &[WORKER]);
    assert!(s.send(Some(pid), 1, 100_000, None));
    s.run_for(SECOND / 10);
    g.step(&s, "2-on-a-thread", &[WORKER]);
    s.run_for(5 * SECOND);
    g.step(&s, "3-thread-done", &[WORKER]);
    assert!(s.send(Some(pid), 2, 100_000, None));
    s.run_for(SECOND / 10);
    g.step(&s, "4-on-an-isolate", &[WORKER]);
    s.run_for(5 * SECOND);
    g.step(&s, "5-isolate-done", &[WORKER]);
    assert!(s.send(Some(pid), 3, 0, None));
    s.run_for(SECOND);
    assert!(s.pid(WORKER).is_none(), "{:?}", s.log);
    assert!(
        s.log.iter().any(|l| l.contains("uncaught Ferrite.InvalidOperationException: The worker gave up.")
            && l.contains(", on thread ")
            && l.contains("\"failing\"")),
        "{:?}",
        s.log
    );
    g.finish();
}

/// Binder between two of the sim's processes (`examples/service`, `client`): a service by
/// name, calls and replies, a callback served while the caller waits, an exception across,
/// a large parcel, a binder back as itself, and the service's death.
#[test]
fn binder_between_processes() {
    let packages = Dirs::examples(&["statusbar", "launcher", "service", "client"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    s.boot(&["com.example.service"]).unwrap();
    s.settle(SECOND);
    s.start("com.example.client").unwrap();
    s.run_for(10 * SECOND);
    let log = s.log.join("\n");
    for line in [
        "service: published true, another's name false",
        "client: found it, a proxy true, alive true",
        "client: added 5: 5, asked by this process",
        "client: added -2: 3",
        "client: added 10, told 13 while waiting, its answer back 130",
        "client: the listener back from the service is itself: true",
        "client: Ferrite.Exception: the counter refuses 42",
        "client: 64 KiB there and back the same",
        "client: 1000 transactions",
        "service: asked to quit",
        "client: the service died, alive false",
        "client: then The object's process has ended.",
    ] {
        assert!(log.contains(line), "{line:?} not in:\n{log}");
    }
}

const FILES: &str = "ferrite.files";

/// What Files finds in the sim: folders, a text, bytes, a picture, a sound, another app's files.
fn files_to_browse() {
    use ferrite_cc::files::{make_dir, write, write_at};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    for d in ["Documents", "Download", "Music", "Pictures", "Documents/Old"] {
        assert!(make_dir("", d), "{d}");
    }
    let text: String = (1..=60).map(|i| format!("Line {i}: the quick brown fox jumps over the lazy dog.\n")).collect();
    assert!(write_at("", "Documents/notes.txt", 0, format!("Notes\n\n{text}").as_bytes()));
    let bytes: Vec<u8> = (0..300u32).map(|i| (i * 7 % 256) as u8).collect();
    assert!(write_at("", "Documents/data.bin", 0, &bytes));
    let photo = std::fs::read(root.join("gallery/res/photo.jpg")).unwrap();
    assert!(write_at("", "Pictures/photo.jpg", 0, &photo));
    let chime = std::fs::read(root.join("sounds/res/chime.wav")).unwrap();
    assert!(write_at("", "Music/chime.wav", 0, &chime));
    assert!(write("com.example.notes", "notes.prefs", b"n=1\n"));
}

/// Files: the shared storage's folders, a text, a file's bytes, a picture, a sound; a long
/// press selects, Copy, Paste in another folder; a new folder; the apps' files.
#[test]
fn files() {
    let packages = Dirs::examples(&["statusbar", "launcher", "files"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("files");
    files_to_browse();
    s.boot(&[]).unwrap();
    s.run_for(SECOND);
    s.tap(tile(0).0, tile(0).1);
    s.settle(2 * SECOND);
    assert!(s.pid(FILES).is_some(), "{:?}", s.log);
    g.step(&s, "01-root", &[FILES]);
    // Documents (the first, by name): its folder, then its files
    s.tap(600, 173);
    s.run_for(SECOND);
    g.step(&s, "02-documents", &[FILES]);
    // notes.txt: its lines
    s.tap(600, 327);
    s.run_for(SECOND);
    g.step(&s, "03-text", &[FILES]);
    s.back();
    s.run_for(SECOND);
    // data.bin: not text, its bytes
    s.tap(600, 250);
    s.run_for(SECOND);
    g.step(&s, "04-hex", &[FILES]);
    s.back();
    s.run_for(SECOND);
    // a long press on notes.txt selects it
    s.touch(-2, 600, 327);
    s.run_for(SECOND);
    s.touch(-4, 600, 327);
    s.run_for(SECOND);
    g.step(&s, "05-selected", &[FILES]);
    // Copy; Music (the places on the left): Paste here at the bottom
    s.tap(1043, 60);
    s.run_for(SECOND);
    s.tap(120, 417);
    s.run_for(SECOND);
    g.step(&s, "06-to-paste", &[FILES]);
    s.tap(1190, 770);
    s.run_for(SECOND);
    g.step(&s, "07-pasted", &[FILES]);
    let size = |p: &str| ferrite_cc::files::entry("", p).map(|e| e.size);
    assert_eq!(size("Music/notes.txt"), size("Documents/notes.txt"));
    // New folder: its name asked
    s.tap(1251, 60);
    s.run_for(SECOND);
    g.step(&s, "08-new-folder", &[FILES]);
    s.back();
    s.run_for(SECOND);
    // the sound: play, half a second on
    s.tap(600, 173);
    s.run_for(SECOND);
    s.tap(640, 584);
    s.run_for(SECOND / 2);
    g.step(&s, "09-sound", &[FILES]);
    s.back();
    s.run_for(SECOND);
    // the picture
    s.tap(120, 353);
    s.run_for(SECOND);
    s.tap(600, 173);
    s.run_for(SECOND);
    g.step(&s, "10-picture", &[FILES]);
    s.back();
    s.run_for(SECOND);
    // the apps' files, by their labels
    s.tap(120, 481);
    s.run_for(SECOND);
    g.step(&s, "11-apps", &[FILES]);
    // Documents again: Old's info (its size counted), then Delete asked
    s.tap(120, 289);
    s.run_for(SECOND);
    let files = s.pid(FILES);
    assert!(s.send(files, 2, 0, None));
    s.run_for(SECOND);
    s.tap(1199, 60);
    s.run_for(SECOND);
    g.step(&s, "12-info", &[FILES]);
    s.back();
    s.run_for(SECOND);
    s.tap(1251, 60);
    s.run_for(SECOND);
    g.step(&s, "13-delete-asked", &[FILES]);
    g.finish();
}

/// Notifications (`examples/notify`, the status bar's panel): two posted, the bell and their
/// count on the strip; the panel pulled down from the strip; one updated while it shows (to
/// the top); a tap on it opens it (the app told which, the panel closed); back closes the
/// panel; the app ended and one opened starts it again; all cancelled, the bell gone.
#[test]
fn notifications() {
    const NOTIFY: &str = "com.example.notify";
    let packages = Dirs::examples(&["statusbar", "launcher", "notify"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("notifications");
    s.boot(&[NOTIFY]).unwrap();
    s.settle(SECOND);
    let pid = s.pid(NOTIFY).unwrap();
    assert!(s.send(Some(pid), 1, 0, None));
    s.run_for(SECOND / 10);
    assert!(s.send(Some(pid), 1, 0, None));
    s.run_for(SECOND / 2);
    g.step(&s, "1-posted", &[NOTIFY, STATUS_BAR]);
    // pulled down from the strip (the panel's own animation: half a second is plenty)
    s.drag((640, 10), (640, 420), 12);
    s.run_for(SECOND / 2);
    assert!(s.wm.bar_open());
    g.step(&s, "2-panel", &[]);
    // the first updated: to the top
    assert!(s.send(Some(pid), 2, 0, None));
    s.run_for(SECOND / 2);
    g.step(&s, "3-updated", &[]);
    // a tap on it: the app told, the panel closed
    s.tap(640, 120);
    s.run_for(SECOND / 2);
    assert!(!s.wm.bar_open());
    g.step(&s, "4-opened", &[NOTIFY, STATUS_BAR]);
    // opened again by a tap on the bell, closed by back
    s.tap(BELL.0, BELL.1);
    s.run_for(SECOND / 2);
    assert!(s.wm.bar_open());
    g.step(&s, "5-bell", &[]);
    s.back();
    s.run_for(SECOND / 2);
    assert!(!s.wm.bar_open());
    // the app ends (its notification stays); opened: it starts again
    assert!(s.send(Some(pid), 4, 0, None));
    s.run_for(SECOND / 2);
    assert!(s.pid(NOTIFY).is_none());
    s.drag((640, 10), (640, 420), 12);
    s.run_for(SECOND / 2);
    g.step(&s, "6-ended", &[]);
    s.tap(640, 120);
    s.run_for(SECOND / 2);
    let again = s.pid(NOTIFY).expect("started again");
    assert_ne!(again, pid);
    g.step(&s, "7-started-again", &[NOTIFY, STATUS_BAR]);
    // all cancelled: the bell gone
    assert!(s.send(Some(again), 1, 0, None));
    s.run_for(SECOND / 2);
    assert!(s.send(Some(again), 3, 0, None));
    s.run_for(SECOND / 2);
    g.step(&s, "8-cancelled", &[STATUS_BAR]);
    g.finish();
}

/// The quick settings at the top of the status bar's panel (on the left
/// on the wide screen): Wi-Fi off, the sound muted and back, the
/// brightness by a tap on its slider, the gear to Settings.
#[test]
fn quick_settings() {
    const SETTINGS: &str = "ferrite.settings";
    let packages = Dirs::examples(&["statusbar", "launcher", "settings"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("quick_settings");
    s.boot(&[]).unwrap();
    s.settle(SECOND);
    s.drag((640, 10), (640, 420), 12);
    s.run_for(SECOND / 2);
    assert!(s.wm.bar_open());
    g.step(&s, "1-open", &[]);
    // Wi-Fi off: the network kept, not joined
    s.tap(110, 118);
    s.run_for(SECOND / 2);
    assert_eq!(s.setting("wifi.enabled").as_deref(), Some("off"));
    assert_eq!(s.setting_info("wifi").as_deref(), Some("off"));
    assert!(s.setting_info("wifi.ssid").is_some());
    g.step(&s, "2-wifi-off", &[]);
    // the sound muted, then back to where it was
    s.tap(326, 118);
    s.run_for(SECOND / 2);
    assert_eq!(s.setting("volume").as_deref(), Some("0"));
    g.step(&s, "3-muted", &[]);
    s.tap(326, 118);
    s.run_for(SECOND / 2);
    assert_eq!(s.setting("volume").as_deref(), Some("50"));
    // Stay awake off, the brightness at a quarter of its track
    s.tap(110, 187);
    s.tap(134, 60);
    s.run_for(SECOND / 2);
    assert_eq!(s.setting("screen.stay_awake").as_deref(), Some("off"));
    let b: u32 = s.setting("brightness").unwrap().parse().unwrap();
    assert!((20..=30).contains(&b), "brightness {b}");
    g.step(&s, "4-awake-off-dimmer", &[]);
    // the gear: Settings in front (Wi-Fi off on its first page), the panel closed
    s.tap(404, 60);
    s.settle(SECOND);
    assert!(!s.wm.bar_open());
    assert!(s.pid(SETTINGS).is_some());
    g.step(&s, "5-settings", &[SETTINGS, STATUS_BAR]);
    g.finish();
}

/// The power key held: the status bar's power menu over the whole screen;
/// closed by a tap beside its buttons and by back; Restart and Power off
/// asked of the system (the sim does neither: the menu goes).
#[test]
fn power_menu() {
    let packages = Dirs::examples(&["statusbar", "launcher"]).unwrap();
    let mut s = Sim::new(Box::new(packages));
    let mut g = Golden::new_in("power_menu");
    s.boot(&[]).unwrap();
    s.settle(SECOND);
    s.power_menu();
    s.run_for(SECOND / 2);
    assert!(s.wm.bar_open());
    g.step(&s, "1-menu", &[]);
    // a tap beside the buttons
    s.tap(200, 600);
    s.run_for(SECOND / 2);
    assert!(!s.wm.bar_open());
    g.step(&s, "2-closed", &[STATUS_BAR]);
    // back
    s.power_menu();
    s.run_for(SECOND / 2);
    s.back();
    s.run_for(SECOND / 2);
    assert!(!s.wm.bar_open());
    assert_eq!(s.power_asked(), None);
    // Restart, then Power off
    s.power_menu();
    s.run_for(SECOND / 2);
    s.tap(RESTART.0, RESTART.1);
    s.run_for(SECOND / 2);
    assert_eq!(s.power_asked(), Some(false));
    assert!(!s.wm.bar_open());
    s.power_menu();
    s.run_for(SECOND / 2);
    s.tap(POWER_OFF.0, POWER_OFF.1);
    s.run_for(SECOND / 2);
    assert_eq!(s.power_asked(), Some(true));
    g.step(&s, "3-asked", &[]);
    g.finish();
}

/// The power menu's buttons.
const POWER_OFF: (i32, i32) = (570, 360);
const RESTART: (i32, i32) = (710, 360);

/// The status bar's bell (after Recents), when there are notifications.
const BELL: (i32, i32) = (270, 16);
