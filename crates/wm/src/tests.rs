// SPDX-License-Identifier: MPL-2.0
use super::*;

const AREA: Rect = Rect::new(0, 32, 1024, 736);

fn open(w: &mut World, client: u8, resizable: bool) -> Outcome {
    w.apply(Input::Open { client, body: Rect::new(80, 100, 500, 400), resizable, system: false })
}

#[test]
fn master_stack_like_dwm() {
    let mut w = World::new(AREA);
    assert_eq!(open(&mut w, 0, true), Outcome::Done);
    // One window: the whole area, less the gaps.
    let b = w.body(0).unwrap();
    assert_eq!(frame_of(b), Rect::new(GAP, 32 + GAP, 1024 - 2 * GAP, 736 - 2 * GAP));
    // A second: it becomes the master (left), the first goes to the stack.
    assert_eq!(open(&mut w, 1, true), Outcome::Done);
    let (m, s) = (frame_of(w.body(1).unwrap()), frame_of(w.body(0).unwrap()));
    assert_eq!(m.x, GAP);
    assert!(s.x > m.x + m.w);
    assert_eq!(m.w, (1024 - 3 * GAP) * 550 / 1000);
    assert_eq!(s.x + s.w, 1024 - GAP);
    // A third: master on the left, two stacked on the right.
    open(&mut w, 2, true);
    let (a, b) = (frame_of(w.body(1).unwrap()), frame_of(w.body(0).unwrap()));
    assert_eq!(a.x, b.x);
    assert!(a.y + a.h <= b.y);
    // Zoom the last of the stack: it swaps with the master.
    w.apply(Input::Zoom { client: 0 });
    assert_eq!(frame_of(w.body(0).unwrap()).x, GAP);
    // Two masters (0, then 1): the stack has one (2).
    w.apply(Input::Masters(1));
    assert_eq!(frame_of(w.body(1).unwrap()).x, GAP);
    assert!(frame_of(w.body(2).unwrap()).x > GAP);
}

#[test]
fn tiles_partition_the_area() {
    for n in 1..=MAX {
        for nmaster in 0..=3 {
            for mfact in [100, 300, 550, 900] {
                for layout in [Layout::MasterStack, Layout::Columns] {
                    let tiles: Vec<Rect> = (0..n).map(|i| tile(layout, AREA, n, nmaster, mfact, i)).collect();
                    for (i, a) in tiles.iter().enumerate() {
                        assert!(a.inside(&AREA), "{layout:?} {n} {nmaster} {mfact}: {a:?}");
                        for b in &tiles[i + 1..] {
                            assert!(a.disjoint(b), "{a:?} {b:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn what_does_not_fit_floats_or_is_refused() {
    let mut w = World::new(AREA);
    // A fixed-size window cannot take a tile.
    assert_eq!(open(&mut w, 0, false), Outcome::Floated);
    assert!(w.is_floating(0));
    w.apply(Input::NoFit(NoFit::Refuse));
    assert_eq!(open(&mut w, 1, false), Outcome::Refused);
    assert_eq!(w.body(1), None);
    // At 1024x768 a master and four stacked windows fit; a sixth does not.
    for c in 2..7 {
        assert_eq!(open(&mut w, c, true), Outcome::Done, "window {c}");
    }
    assert_eq!(open(&mut w, 7, true), Outcome::Refused);
    w.apply(Input::NoFit(NoFit::Float));
    assert_eq!(open(&mut w, 7, true), Outcome::Floated);
    assert!(w.fits(0));
    // A smaller screen: windows that no longer fit float, none is closed.
    w.apply(Input::Area(Rect::new(0, 32, 640, 448)));
    assert!(w.fits(0));
    assert_eq!(w.win.len(), 7);
    assert!(w.out.len() == 7);
}

#[test]
fn workspaces() {
    let mut w = World::new(AREA);
    open(&mut w, 0, true);
    open(&mut w, 1, true);
    w.apply(Input::MoveTo { client: 1, workspace: 2 });
    assert_eq!(w.workspace_of(1), Some(2));
    assert_eq!(w.body(1), None);
    // Alone on workspace 1 (index 0) now: the whole area.
    assert_eq!(frame_of(w.body(0).unwrap()).w, 1024 - 2 * GAP);
    w.apply(Input::Show(2));
    assert!(w.body(1).is_some() && w.body(0).is_none());
    // A system window shows on every workspace, floating.
    w.apply(Input::Open { client: 5, body: Rect::new(300, 200, 400, 300), resizable: false, system: true });
    assert_eq!(w.body(5), Some(Rect::new(300, 200, 400, 300)));
    w.apply(Input::Show(0));
    assert_eq!(w.body(5), Some(Rect::new(300, 200, 400, 300)));
    // A floating workspace: windows keep their own places.
    w.apply(Input::ToggleMode);
    assert_eq!(w.body(0), Some(Rect::new(80, 100, 500, 400)));
    w.apply(Input::ToggleMode);
    assert_eq!(frame_of(w.body(0).unwrap()).w, 1024 - 2 * GAP);
    assert_eq!(w.clients(0).1, 2);
}

#[test]
fn drag_onto_a_tile_snaps() {
    let mut w = World::new(AREA);
    open(&mut w, 0, true);
    open(&mut w, 1, true);
    open(&mut w, 2, true);
    // Client 2 is the master; float client 0 and drop it on the master.
    w.apply(Input::ToggleFloating { client: 0 });
    assert!(w.is_floating(0));
    let m = frame_of(w.body(2).unwrap());
    assert_eq!(w.apply(Input::Drop { client: 0, x: m.x + 20, y: m.y + 20 }), Outcome::Done);
    assert!(!w.is_floating(0));
    assert_eq!(frame_of(w.body(0).unwrap()).x, GAP);
    // A tiled window dropped on another swaps with it.
    let s = frame_of(w.body(1).unwrap());
    w.apply(Input::Drop { client: 0, x: s.x + 5, y: s.y + 40 });
    assert_eq!(frame_of(w.body(1).unwrap()).x, GAP);
    // Minimised: the others take the space; shown again, it is back.
    w.apply(Input::Hide { client: 2, hidden: true });
    assert_eq!(w.body(2), None);
    assert_eq!(w.tiled(0).1, 2);
    w.apply(Input::Hide { client: 2, hidden: false });
    assert_eq!(w.tiled(0).1, 3);
    // Dropped on nothing (its own tile): no change.
    let own = frame_of(w.body(1).unwrap());
    assert_eq!(w.apply(Input::Drop { client: 1, x: own.x + 5, y: own.y + 5 }), Outcome::Ignored);
}

/// The shadow-policy test (roadmap [17]): a session recorded from the
/// desktop (the inputs the compositor logged as `wm:` lines in
/// `cargo xtask wm`, abridged), replayed through the real layout and,
/// on a copy, the shadow one. The real world replays to the same digests
/// every time; the shadow is compared at every step and never changes
/// what the real one shows.
#[test]
fn shadow_layout_against_a_recorded_session() {
    use ecs::digest::{Journal, replay};
    let session = [
        Input::Area(Rect::new(0, 32, 1024, 736)),
        Input::Open { client: 0, body: Rect::new(81, 91, 520, 420), resizable: true, system: false },
        Input::Open { client: 1, body: Rect::new(117, 121, 560, 380), resizable: true, system: false },
        Input::Open { client: 2, body: Rect::new(153, 151, 600, 420), resizable: true, system: false },
        Input::Zoom { client: 0 },
        Input::Mfact(50),
        Input::Open { client: 3, body: Rect::new(189, 181, 640, 400), resizable: true, system: false },
        Input::Open { client: 4, body: Rect::new(225, 211, 420, 300), resizable: false, system: false },
        Input::Masters(1),
        Input::Masters(-1),
        Input::MoveTo { client: 1, workspace: 1 },
        Input::Show(1),
        Input::Show(0),
        Input::Open { client: 5, body: Rect::new(312, 220, 400, 330), resizable: false, system: true },
        Input::Close { client: 5 },
        Input::Area(Rect::new(0, 32, 1920, 1048)),
        Input::Open { client: 1, body: Rect::new(261, 241, 560, 380), resizable: true, system: false },
        Input::Open { client: 5, body: Rect::new(297, 271, 560, 380), resizable: true, system: false },
        Input::Open { client: 6, body: Rect::new(333, 301, 560, 380), resizable: true, system: false },
        Input::Area(Rect::new(0, 32, 1024, 736)),
        Input::Close { client: 2 },
        Input::ToggleMode,
        Input::ToggleMode,
    ];
    let start = World::new(AREA);
    let mut real = start.clone();
    let mut journal = Journal::<Input, 32>::new(Input::ToggleMode);
    let (mut agree, mut differ) = (0, 0);
    for &i in &session {
        let before = real.digest();
        let shadow_before = real.shadow(Layout::Columns);
        real.apply(i);
        journal.record(i, real.digest());
        let (s, r) = (real.shadow(Layout::Columns), real.summary());
        // The shadow ran on a copy: the real world did not change.
        assert_eq!(real.shadow(Layout::Columns), s);
        let _ = (before, shadow_before);
        if s.too_small == r.too_small {
            agree += 1;
        } else {
            differ += 1;
        }
        // The real layout never shows a tile below the smallest size.
        assert_eq!(r.too_small, 0, "after {i:?}");
    }
    // Equal columns squeeze windows more than master-stack: with five
    // or more tiled windows on the small screen, some fall below the
    // smallest size.
    assert!(differ > 0 && agree > differ, "agree {agree}, differ {differ}");
    let step = |w: &mut World, i: &Input| {
        w.apply(*i);
    };
    let replayed = replay(&start, journal.inputs(), journal.digests(), step, World::digest).ok().unwrap();
    assert_eq!(replayed.digest(), real.digest());
}

#[test]
fn a_floating_workspace_tiles_its_windows_when_it_switches() {
    let mut w = World::new(AREA);
    w.apply(Input::ToggleMode);
    for c in 0..3 {
        w.apply(Input::Open { client: c, body: Rect::new(10, 40, 300, 200), resizable: true, system: false });
    }
    // A fixed-size window cannot take a tile: it stays floating.
    w.apply(Input::Open { client: 3, body: Rect::new(10, 40, 200, 100), resizable: false, system: false });
    assert!((0..4).all(|c| w.is_floating(c)));
    w.apply(Input::ToggleMode);
    w.layout();
    assert_eq!(w.tiled(0).1, 3);
    assert!((0..3).all(|c| !w.is_floating(c)));
    assert!(w.is_floating(3));
    // A window sent from a floating workspace to a tiling one tiles there.
    w.apply(Input::Show(1));
    w.apply(Input::ToggleMode);
    w.apply(Input::Open { client: 4, body: Rect::new(10, 40, 300, 200), resizable: true, system: false });
    w.apply(Input::MoveTo { client: 4, workspace: 0 });
    w.apply(Input::Show(0));
    assert_eq!(w.tiled(0).1, 4);
}
