use alloc::vec;

use super::*;

const W: i32 = 1280;
const H: i32 = 800;
const BAR: i32 = 32;
const APP: u16 = window::APP;
const STATUS: u16 = window::STATUS_BAR;

fn wm() -> Manager {
    Manager::new(W, H, BAR)
}

/// (pid, x, alpha) of each layer, from the bottom.
fn places(s: &Scene) -> Vec<(u32, i32, u8)> {
    s.layers.iter().map(|l| (l.pid, l.x, l.alpha)).collect()
}

/// A scene with nothing running.
fn settle(m: &mut Manager, now: u64) -> Scene {
    m.scene(now);
    // its last frame, where it ends
    m.scene(now + DURATION_US);
    let s = m.scene(now + DURATION_US);
    assert!(!s.animating && !m.animating());
    s
}

#[test]
fn curve() {
    assert_eq!(fast_out_slow_in(0.0), 0.0);
    assert_eq!(fast_out_slow_in(1.0), 1.0);
    let half = fast_out_slow_in(0.5);
    // fast out: well past half way at half the time
    assert!((0.75..0.85).contains(&half), "{half}");
    let mut last = 0.0;
    for i in 0..=100 {
        let v = fast_out_slow_in(i as f32 / 100.0);
        assert!(v >= last - 0.002, "{i}: {v} < {last}");
        last = v;
    }
}

#[test]
fn first_app_slides_in_over_the_background() {
    let mut m = wm();
    m.sync(&[(1, APP)]);
    assert_eq!(m.focus(), Some(1));
    let s = m.scene(1000);
    assert!(s.animating);
    assert_eq!(places(&s), [(1, W, 255)]);
    let s = m.scene(1000 + DURATION_US / 2);
    let x = s.layers[0].x;
    assert!(0 < x && x < W / 2, "{x}");
    let s = m.scene(1000 + DURATION_US);
    assert!(!s.animating);
    assert_eq!(places(&s), [(1, 0, 255)]);
    assert!(!m.animating());
}

#[test]
fn a_new_app_covers_the_one_in_front() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    assert_eq!(places(&m.scene(0)), [(1, 0, 255), (2, 0, 255)]);
    m.open = Anim::Slide;
    m.sync(&[(1, APP), (2, STATUS), (3, APP)]);
    assert_eq!(m.focus(), Some(3));
    let s = m.scene(10);
    // the old one under, the new one off to the right, the bar over both
    assert_eq!(places(&s), [(1, 0, 255), (3, W, 255), (2, 0, 255)]);
    assert!(s.layers.iter().all(|l| l.input));
    let s = settle(&mut m, 20);
    assert_eq!(places(&s), [(3, 0, 255), (2, 0, 255)]);
}

#[test]
fn the_app_in_front_ends_and_slides_away() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.sync(&[(1, APP)]);
    assert_eq!(m.focus(), Some(1));
    let s = m.scene(0);
    assert_eq!(places(&s), [(1, 0, 255), (2, 0, 255)]);
    // the one going takes no touches
    assert!(!s.layers[1].input);
    let x = m.scene(DURATION_US / 2).layers[1].x;
    assert!(W / 2 < x && x < W, "{x}");
    assert_eq!(places(&m.scene(DURATION_US)), [(1, 0, 255), (2, W, 255)]);
    assert_eq!(places(&m.scene(DURATION_US + 1)), [(1, 0, 255)]);
}

#[test]
fn an_app_behind_ends_unseen() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.sync(&[(2, APP)]);
    assert!(!m.animating());
    assert_eq!(places(&m.scene(0)), [(2, 0, 255)]);
}

#[test]
fn raise_fades_in() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP), (3, APP)]);
    assert!(!m.raise(9, Anim::Fade));
    assert!(m.raise(3, Anim::Fade));
    assert!(!m.animating(), "already in front");
    assert!(m.raise(1, Anim::Fade));
    assert_eq!(m.apps(), [2, 3, 1]);
    assert_eq!(m.focus(), Some(1));
    assert_eq!(places(&m.scene(0)), [(3, 0, 255), (1, 0, 0)]);
    let a = m.scene(DURATION_US / 2).layers[1].alpha;
    assert!(128 < a && a < 255, "{a}");
    assert_eq!(places(&m.scene(DURATION_US)), [(3, 0, 255), (1, 0, 255)]);
    assert_eq!(places(&m.scene(DURATION_US)), [(1, 0, 255)]);
    // at once
    assert!(m.raise(2, Anim::None));
    assert_eq!(places(&m.scene(0)), [(2, 0, 255)]);
}

#[test]
fn raise_grows_from_the_middle() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Scale);
    let s = m.scene(0);
    let l = s.layers[1];
    assert_eq!((l.pid, l.scale, l.alpha), (1, ZOOM, 0));
    // centred
    let (w, h) = l.shown_size();
    assert_eq!((l.x * 2 + w, l.y * 2 + h), (W, H));
    let l = m.scene(DURATION_US / 2).layers[1];
    assert!(ZOOM < l.scale && l.scale < 1.0 && l.alpha > 0);
    let l = m.scene(DURATION_US).layers[1];
    assert_eq!((l.x, l.y, l.scale, l.alpha), (0, 0, 1.0, 255));
}

#[test]
fn without_scaling_a_scale_fades() {
    let mut m = wm();
    m.can_scale = false;
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Scale);
    let l = m.scene(0).layers[1];
    assert_eq!((l.x, l.scale, l.alpha), (0, 1.0, 0));
    // the recent apps at once
    m.scene(DURATION_US);
    m.show_recents();
    assert!(!m.animating());
    assert!(m.scene(DURATION_US).layers.iter().all(|l| l.kind != APP || l.scale == CARD));
    m.pick(2);
    assert!(!m.animating());
}

#[test]
fn a_transition_interrupted_starts_from_the_new_state() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    m.scene(DURATION_US / 3);
    // another app before the slide ends: it comes over the one in front
    m.raise(2, Anim::Fade);
    let s = m.scene(DURATION_US / 2);
    assert_eq!(places(&s), [(1, 0, 255), (2, 0, 0)]);
}

#[test]
fn the_app_under_a_transition_ends() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP), (3, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    // 3 was under it: 2 is now
    m.sync(&[(1, APP), (2, APP)]);
    assert_eq!(places(&m.scene(1)), [(2, 0, 255), (1, W, 255)]);
}

#[test]
fn the_coming_app_ends_during_its_transition() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP)]);
    m.open = Anim::Slide;
    m.sync(&[(1, APP), (2, APP)]);
    m.scene(0);
    m.sync(&[(1, APP)]);
    let s = m.scene(1);
    assert_eq!(places(&s), [(1, 0, 255), (2, 0, 255)]);
    assert!(!s.layers[1].input);
    assert_eq!(places(&settle(&mut m, 2)), [(1, 0, 255)]);
}

fn at(pid: u32, x: i32, alpha: u8) -> Option<Plane> {
    Some(Plane { pid, x, y: 0, alpha, rows: H })
}

/// The status bar `pid`'s plane: its strip.
fn bar(pid: u32) -> Option<Plane> {
    Some(Plane { rows: BAR, ..at(pid, 0, 255)? })
}

#[test]
fn split_direct() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    // at rest: the app on window 0, the bar on 1
    let s = m.scene(0).split(W, H);
    assert!(s.composed.is_empty());
    assert_eq!(s.planes, [at(1, 0, 255), bar(2), None, None, None]);
    m.sync(&[(1, APP), (2, STATUS), (3, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    // half way: the one under on window 0, the moving one on 1, the bar on 2
    let s = m.scene(DURATION_US / 2);
    let x = s.layers[1].x;
    assert_eq!(
        s.split(W, H).planes,
        [at(3, 0, 255), at(1, x, 255), bar(2), None, None]
    );
    // off the screen: no window
    let mut m = wm();
    m.sync(&[(1, APP)]);
    assert_eq!(m.scene(0).split(W, H), Split::default());
    // the first app fading in over the background: not window 0
    let mut m = wm();
    m.open = Anim::Fade;
    m.sync(&[(1, APP)]);
    m.scene(0);
    let s = m.scene(DURATION_US / 2);
    let a = s.layers[0].alpha;
    assert_eq!(s.split(W, H).planes[..2], [None, at(1, 0, a)]);
}

#[test]
fn split_composes_what_is_scaled_and_under_it() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP), (3, STATUS)]);
    m.raise(1, Anim::Scale);
    m.scene(0);
    let s = m.scene(DURATION_US / 2).split(W, H);
    let pids: Vec<u32> = s.composed.iter().map(|l| l.pid).collect();
    assert_eq!(pids, [2, 1]);
    // window 0 the composition, the bar over it
    assert_eq!(s.planes, [None, bar(3), None, None, None]);
}

#[test]
fn too_many_layers_compose_the_lowest() {
    let layer = |pid, alpha| Layer {
        pid,
        kind: APP,
        x: 0,
        y: 0,
        width: W,
        height: H,
        rows: H,
        scale: 1.0,
        alpha,
        input: true,
    };
    let s = Scene {
        layers: (1..=7).map(|p| layer(p, 128)).collect(),
        animating: false,
    };
    let s = s.split(W, H);
    assert_eq!(s.composed.len(), 3);
    let pids: Vec<_> = s.planes.iter().map(|p| p.map(|p| p.pid)).collect();
    assert_eq!(pids, [None, Some(4), Some(5), Some(6), Some(7)]);
}

#[test]
fn insets_and_sizes() {
    let mut m = wm();
    assert_eq!(m.inset_top(), 0);
    m.sync(&[(5, STATUS)]);
    assert_eq!(m.inset_top(), BAR);
    // (the bar's window is the screen's: its strip shows)
    assert_eq!(m.size(STATUS), (W, H));
    assert_eq!(m.size(APP), (W, H));
    // the bar is no app: no focus
    assert_eq!(m.focus(), None);
    m.sync(&[]);
    assert_eq!(m.inset_top(), 0);
}

#[test]
fn the_bars_panel_pulled_down() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    assert_eq!(m.bar(), Some(2));
    assert!(!m.bar_open());
    let rows = |m: &mut Manager| m.scene(0).layers.last().map(|l| (l.pid, l.height, l.rows));
    assert_eq!(rows(&mut m), Some((2, H, BAR)));
    // under the strip: the app's
    assert_eq!(m.touch(-2, 100, 200, 0), Some((1, 100, 200)));
    m.touch(-4, 100, 200, 0);
    // pulled down to 300: the bar's there, its inset the same
    assert!(m.expand_bar(300));
    assert!(!m.expand_bar(300));
    assert!(m.bar_open());
    assert_eq!(rows(&mut m), Some((2, H, 300)));
    assert_eq!(m.inset_top(), BAR);
    assert_eq!(m.touch(-2, 100, 200, 0), Some((2, 100, 200)));
    m.touch(-4, 100, 200, 0);
    assert_eq!(m.scene(0).split(W, H).planes[1], Some(Plane { rows: 300, ..bar(2).unwrap() }));
    // at most the screen, at least the strip
    m.expand_bar(5000);
    assert_eq!(rows(&mut m), Some((2, H, H)));
    m.expand_bar(0);
    assert_eq!(rows(&mut m), Some((2, H, BAR)));
    assert!(!m.bar_open());
    // a new bar starts as a strip
    m.expand_bar(300);
    m.sync(&[(1, APP)]);
    assert!(!m.bar_open());
    m.sync(&[(1, APP), (3, STATUS)]);
    assert_eq!(rows(&mut m), Some((3, H, BAR)));
}

#[test]
fn touches_by_window() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, STATUS)]);
    m.scene(0);
    // over the bar's lines: the bar's
    assert_eq!(m.touch(-2, 100, 10, 0), Some((2, 100, 10)));
    // moved down into the app: still the bar's, until it lifts
    assert_eq!(m.touch(-3, 100, 400, 0), Some((2, 100, 400)));
    assert_eq!(m.touch(-4, 100, 400, 0), Some((2, 100, 400)));
    assert_eq!(m.touch(-3, 100, 400, 0), None);
    // under the bar: the app's; another finger the bar's meanwhile
    assert_eq!(m.touch(-2, 50, 300, 0), Some((1, 50, 300)));
    assert_eq!(m.touch(-2, 60, 5, 1), Some((2, 60, 5)));
    assert_eq!(m.touch(-4, 50, 20, 0), Some((1, 50, 20)));
}

#[test]
fn touches_follow_a_moving_window() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Slide);
    m.scene(0);
    let x = m.scene(DURATION_US / 2).layers[1].x;
    // left of the one sliding in: the one under; on it: its own point
    assert_eq!(m.touch(-2, x - 1, 100, 0), Some((2, x - 1, 100)));
    assert_eq!(m.touch(-2, x + 5, 100, 1), Some((1, 5, 100)));
    m.scene(DURATION_US);
    assert_eq!(m.touch(-3, x + 5, 100, 1), Some((1, x + 5, 100)));
    // the one under left the screen: its place as it was
    m.scene(DURATION_US + 1);
    assert_eq!(m.touch(-4, 7, 100, 0), Some((2, 7, 100)));
}

#[test]
fn touches_on_a_scaled_window() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.raise(1, Anim::Scale);
    m.scene(0);
    let l = m.scene(DURATION_US / 4).layers[1];
    // its middle is its window's middle
    let (w, h) = l.shown_size();
    let (x, y) = m.touch(-2, l.x + w / 2, l.y + h / 2, 0).map(|t| (t.1, t.2)).unwrap();
    assert!((x - W / 2).abs() <= 2 && (y - H / 2).abs() <= 2, "{x}, {y}");
}

#[test]
fn a_going_app_takes_no_touches() {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(1, APP), (2, APP)]);
    m.sync(&[(1, APP)]);
    m.scene(0);
    assert_eq!(m.touch(-2, 10, 10, 0), Some((1, 10, 10)));
}

/// Manager with apps 1-3 (3 in front) and the bar (9), at rest.
fn three() -> Manager {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(9, STATUS), (1, APP), (2, APP), (3, APP)]);
    m.scene(0);
    m
}

#[test]
fn recents_show_the_apps_as_cards() {
    let mut m = three();
    assert!(!wm().show_recents(), "no app");
    assert!(m.show_recents());
    assert!(m.recents());
    // the app in front shrinks from the screen, the others fade in
    let s = m.scene(0);
    assert!(s.animating);
    let pose = |s: &Scene, pid| *s.layers.iter().find(|l| l.pid == pid).unwrap();
    assert_eq!(pose(&s, 3).scale, 1.0);
    assert_eq!(pose(&s, 1).alpha, 0);
    let s = settle(&mut m, 0);
    // side by side, the one in front in the middle, the bar over them
    let cards: Vec<Layer> = s.layers.iter().filter(|l| l.kind == APP).copied().collect();
    assert_eq!(cards.len(), 3);
    assert!(cards.iter().all(|l| l.scale == CARD && !l.input && l.alpha == 255));
    let (cw, ch) = cards[2].shown_size();
    assert_eq!((cards[2].x * 2 + cw, cards[2].y * 2 + ch), (W, H));
    assert!(cards[0].x < cards[1].x && cards[1].x + cw < cards[2].x);
    assert_eq!(s.layers.last().unwrap().pid, 9);
    // all composed (scaled), the bar on a window
    let split = s.split(W, H);
    assert_eq!(split.composed.len(), 2, "the oldest is off the screen");
    assert_eq!(split.planes[1], bar(9));
}

#[test]
fn recents_scroll_and_pick() {
    let mut m = three();
    m.show_recents();
    let s = settle(&mut m, 0);
    let x2 = s.layers[1].x;
    // a drag to the right: the older ones come into view (no app gets it)
    assert_eq!(m.touch(-2, 300, 400, 0), None);
    assert_eq!(m.touch(-3, 500, 400, 0), None);
    assert_eq!(m.touch(-4, 500, 400, 0), None);
    let s = m.scene(1);
    assert_eq!(s.layers[1].x, x2 + 200);
    assert!(m.recents(), "a drag picks nothing");
    // a tap on app 2's card: it grows to the screen, in front
    let l = s.layers[1];
    let (w, h) = l.shown_size();
    m.touch(-2, l.x + w / 2, l.y + h / 2, 0);
    m.touch(-4, l.x + w / 2 + 3, l.y + h / 2, 0);
    assert!(!m.recents());
    assert_eq!(m.apps(), [1, 3, 2]);
    assert_eq!(m.focus(), Some(2));
    let s = m.scene(10);
    assert_eq!(s.layers[2].pid, 2, "on top of the others");
    assert_eq!(s.layers[2].scale, CARD);
    let s = settle(&mut m, 10);
    assert_eq!(places(&s), [(2, 0, 255), (9, 0, 255)]);
}

#[test]
fn recents_swipe_a_card_up_to_close_it() {
    let mut m = with_home();
    m.show_recents();
    let s = settle(&mut m, 0);
    let card = |s: &Scene, pid| *s.layers.iter().find(|l| l.pid == pid).unwrap();
    let c3 = card(&s, 3);
    let (w, h) = c3.shown_size();
    let (x, y) = (c3.x + w / 2, c3.y + h / 2);
    // a little way up: the card follows, fading; let go, it goes back
    m.touch(-2, x, y, 0);
    m.touch(-3, x + 5, y - 60, 0);
    let l = card(&m.scene(1), 3);
    assert_eq!(l.y, c3.y - 60);
    assert!(l.alpha < 255);
    m.touch(-4, x + 5, y - 60, 0);
    assert!(m.take_closed().is_empty());
    assert_eq!(card(&settle(&mut m, 2), 3), c3);
    // far up: app 3 is closed, its card flies off, 2's takes its place
    m.touch(-2, x, y, 0);
    m.touch(-3, x, y - 200, 0);
    m.touch(-4, x, y - 200, 0);
    assert_eq!(m.take_closed(), [3]);
    assert!(m.take_closed().is_empty());
    assert!(m.recents());
    assert_eq!(m.apps(), [1, 2]);
    let s = m.scene(10);
    assert_eq!(s.layers.iter().rev().nth(1).map(|l| l.pid), Some(3), "on top, going");
    let s = settle(&mut m, 10);
    assert!(!s.pids().any(|p| p == 3));
    assert_eq!(card(&s, 2), Layer { pid: 2, ..c3 });
    // its window still live a while: not taken again
    m.sync(&[(9, STATUS), (1, HOME), (2, APP), (3, APP)]);
    assert_eq!(m.apps(), [1, 2]);
    m.sync(&[(9, STATUS), (1, HOME), (2, APP)]);
    // the last one: the recent apps end, the launcher fades in
    let c2 = card(&s, 2);
    m.touch(-2, x, y, 0);
    m.touch(-3, x, c2.y - 10, 0);
    m.touch(-4, x, c2.y - 10, 0);
    assert_eq!(m.take_closed(), [2]);
    assert!(!m.recents());
    let s = m.scene(20);
    assert_eq!((s.layers[0].pid, s.layers[0].alpha), (1, 0));
    assert_eq!(places(&settle(&mut m, 20)), [(1, 0, 255), (9, 0, 255)]);
    // across, not up: it scrolls, closes nothing
    let mut m = three();
    m.show_recents();
    settle(&mut m, 0);
    m.touch(-2, 640, 400, 0);
    m.touch(-3, 700, 380, 0);
    m.touch(-4, 700, 380, 0);
    assert!(m.take_closed().is_empty());
    assert_eq!(m.apps(), [1, 2, 3]);
    // outside the recent apps: close is as if it ended
    let mut m = three();
    assert!(m.close(3));
    assert!(!m.close(3));
    assert_eq!(m.focus(), Some(2));
    assert_eq!(m.take_closed(), [3]);
}

#[test]
fn recents_tap_beside_the_cards_goes_back() {
    let mut m = three();
    m.show_recents();
    settle(&mut m, 0);
    m.touch(-2, 640, 780, 0);
    m.touch(-4, 640, 780, 0);
    assert!(!m.recents());
    assert_eq!(m.apps(), [1, 2, 3]);
    // and over the bar: the bar's
    let mut m = three();
    m.show_recents();
    settle(&mut m, 0);
    assert_eq!(m.touch(-2, 10, 10, 0), Some((9, 10, 10)));
}

#[test]
fn recents_raise_and_a_new_app() {
    let mut m = three();
    m.show_recents();
    settle(&mut m, 0);
    assert!(m.raise(1, Anim::Slide));
    assert!(!m.recents());
    assert_eq!(m.focus(), Some(1));
    // a new app ends them as well
    let mut m = three();
    m.show_recents();
    m.sync(&[(9, STATUS), (1, APP), (2, APP), (3, APP), (4, APP)]);
    assert!(!m.recents());
    assert_eq!(m.focus(), Some(4));
    // an app ends: its card goes; the last one: no recent apps
    let mut m = three();
    m.show_recents();
    settle(&mut m, 0);
    m.sync(&[(9, STATUS), (1, APP), (3, APP)]);
    assert!(m.recents());
    assert_eq!(settle(&mut m, 1).layers.len(), 3);
    m.sync(&[(9, STATUS)]);
    assert!(!m.recents());
}

const HOME: u16 = window::LAUNCHER;

/// The launcher (1), apps 2 and 3 (3 in front), the bar (9), at rest.
fn with_home() -> Manager {
    let mut m = wm();
    m.open = Anim::None;
    m.sync(&[(9, STATUS), (1, HOME), (2, APP), (3, APP)]);
    m.scene(0);
    m
}

#[test]
fn home_shrinks_the_app_away() {
    let mut m = with_home();
    assert_eq!(m.launcher(), Some(1));
    assert!(m.home());
    assert_eq!(m.focus(), Some(1));
    assert_eq!(m.apps(), [2, 3, 1]);
    let s = m.scene(0);
    // the launcher under, the app going over it, the bar over both
    assert_eq!(places(&s), [(1, 0, 255), (3, 0, 255), (9, 0, 255)]);
    assert!(!s.layers[1].input);
    let l = m.scene(DURATION_US / 2).layers[1];
    assert!(l.scale < 1.0 && l.alpha < 255);
    assert_eq!(places(&settle(&mut m, 0)), [(1, 0, 255), (9, 0, 255)]);
    // in front already: nothing
    assert!(m.home());
    assert!(!m.animating());
    // no launcher
    assert!(!three().home());
}

#[test]
fn the_launcher_is_no_card() {
    let mut m = with_home();
    m.home();
    settle(&mut m, 0);
    // from the launcher: it fades under the cards of 2 and 3
    assert!(m.show_recents());
    let s = m.scene(0);
    assert_eq!(s.layers[0].pid, 1);
    let s = settle(&mut m, 0);
    let cards: Vec<u32> = s.layers.iter().filter(|l| l.scale == CARD).map(|l| l.pid).collect();
    assert_eq!(cards, [2, 3]);
    assert!(!s.pids().any(|p| p == 1));
    // a tap beside them: back to the launcher, fading in
    m.touch(-2, 640, 780, 0);
    m.touch(-4, 640, 780, 0);
    assert_eq!(m.focus(), Some(1));
    let l = m.scene(10).layers[0];
    assert_eq!((l.pid, l.alpha), (1, 0));
    assert_eq!(places(&settle(&mut m, 10)), [(1, 0, 255), (9, 0, 255)]);
    // only the launcher: no recent apps
    let mut m = wm();
    m.sync(&[(1, HOME)]);
    assert!(!m.show_recents());
    // the launcher ends
    let mut m = with_home();
    m.sync(&[(9, STATUS), (2, APP), (3, APP)]);
    assert_eq!(m.launcher(), None);
    assert!(!m.home());
}

#[test]
fn an_expected_app_comes_as_asked() {
    let mut m = with_home();
    m.home();
    settle(&mut m, 0);
    m.open = Anim::Slide;
    m.expect(4, Anim::Scale);
    m.sync(&[(9, STATUS), (1, HOME), (2, APP), (3, APP), (4, APP)]);
    let l = m.scene(0).layers[1];
    assert_eq!((l.pid, l.scale), (4, ZOOM));
    // the next one as `open` says
    settle(&mut m, 0);
    m.sync(&[(9, STATUS), (1, HOME), (2, APP), (3, APP), (4, APP), (5, APP)]);
    let l = m.scene(DURATION_US * 2).layers[1];
    assert_eq!((l.pid, l.x, l.scale), (5, W, 1.0));
}

#[test]
fn compose_draws_the_pictures() {
    use ferrite_gfx::{Picture, Scratch, Surface};
    let (w, h) = (40, 20);
    let red = vec![0x00ff_0000u32; (w * h) as usize];
    let blue = vec![0x0000_00ffu32; (w * h) as usize];
    let layer = |pid, x, y, scale, alpha| Layer {
        pid,
        kind: APP,
        x,
        y,
        width: w,
        height: h,
        rows: h,
        scale,
        alpha,
        input: true,
    };
    // red at half its size at (4, 2), blue half seen over the background
    let layers = [layer(1, 4, 2, 0.5, 255), layer(2, 30, 10, 1.0, 128)];
    let list = compose(&layers, 0x10_2030, w, h);
    let mut px = vec![0u32; (w * h) as usize];
    let pictures = |id| {
        let p = match id {
            1 => &red,
            2 => &blue,
            _ => return None,
        };
        Picture::new(p, w as usize, h as usize, w as usize, true)
    };
    let mut s = Surface::new(&mut px, w as usize, h as usize, w as usize).unwrap();
    list.play_over(&mut s, &mut Scratch::default(), &pictures);
    let get = |x: i32, y: i32| px[(y * w + x) as usize] & 0xff_ffff;
    assert_eq!(get(0, 0), 0x10_2030, "the background");
    assert_eq!(get(5, 3), 0xff_0000);
    assert_eq!(get(23, 11), 0xff_0000, "its last pixel");
    assert_eq!(get(24, 12), 0x10_2030, "past it");
    // half the background's, half blue
    let b = get(35, 15);
    let near = |v: u32, want: u32| v.abs_diff(want) <= 1;
    assert!(near(b >> 16, 0x08) && near(b >> 8 & 0xff, 0x10) && near(b & 0xff, 0x97), "{b:06x}");
    // under one that covers the screen: nothing but it
    let all = [layer(2, 0, 0, 1.0, 255), layer(1, 0, 0, 1.0, 255)];
    assert_eq!(compose(&all, 0, w, h).words(), compose(&all[1..], 0, w, h).words());
    // a status bar's: its first rows, the picture unscaled
    let strip = [Layer { rows: 5, ..layer(1, 0, 0, 1.0, 255) }];
    let mut px = vec![0u32; (w * h) as usize];
    let mut s = Surface::new(&mut px, w as usize, h as usize, w as usize).unwrap();
    compose(&strip, 0x10_2030, w, h).play_over(&mut s, &mut Scratch::default(), &pictures);
    let get = |x: i32, y: i32| px[(y * w + x) as usize] & 0xff_ffff;
    assert_eq!((get(39, 4), get(0, 5), get(39, 19)), (0xff_0000, 0x10_2030, 0x10_2030));
}

#[test]
fn anim_names() {
    assert_eq!(Anim::by_name("fade"), Some(Anim::Fade));
    assert_eq!(Anim::by_name("slide"), Some(Anim::Slide));
    assert_eq!(Anim::by_name("scale"), Some(Anim::Scale));
    assert_eq!(Anim::by_name("none"), Some(Anim::None));
    assert_eq!(Anim::by_name("spin"), None);
}
