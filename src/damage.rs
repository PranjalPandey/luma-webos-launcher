//! Partial redraw: which part of the logical 1920×1080 scene changed since an earlier frame.
//! Consecutive scenes are compared command by command; a back buffer holding the frame
//! `age` presents ago needs the union of the last `age` changes redrawn.
use crate::{renderer::Draw, state::Rect};
use std::{collections::VecDeque, sync::Arc};

/// EGL swap chains rotate a few buffers; older contents are redrawn in full.
const HISTORY: usize = 4;
/// Commands searched ahead to realign after an inserted or removed command (e.g. a focus ring).
const LOOKAHEAD: usize = 8;

/// Redraw region of one frame: `None` is the whole scene; an empty rect means no change.
pub type Damage = Option<Rect>;

#[derive(Default)]
pub struct Tracker {
    previous: Vec<Draw>,
    history: VecDeque<Damage>,
}

impl Tracker {
    /// Compares a new scene with the last scene presented and records its change bounds.
    pub fn compare(&mut self, commands: &[Draw], clip_padding: f32) {
        let damage = if self.previous.is_empty() {
            None
        } else {
            let estimated = diff(&self.previous, commands);
            if estimated.is_some_and(|r| r.w * r.h < 1920. * 1080. / 2.) {
                estimated
            } else {
                let visible = changed_span(&self.previous, commands, clip_padding);
                Some(estimated.map_or(visible, |r| intersection(r, visible)))
            }
        };
        self.history.push_front(damage);
        self.history.truncate(HISTORY);
    }

    /// Takes ownership after the renderer has finished using this scene.
    pub fn remember(&mut self, commands: Vec<Draw>) {
        self.previous = commands;
    }

    /// What to redraw into a back buffer holding the frame `age` presents ago; 0 means unknown.
    pub fn damage(&self, age: u32) -> Damage {
        let age = age as usize;
        if age == 0 || age > self.history.len() {
            return None;
        }
        self.history
            .iter()
            .take(age)
            .try_fold(Rect::default(), |area, damage| {
                Some(union(area, (*damage)?))
            })
    }

    /// Call after anything drew into the window outside this tracker (e.g. resize or video).
    pub fn reset(&mut self) {
        self.previous.clear();
        self.history.clear();
    }
}

#[derive(Default, Clone, Copy)]
struct PaintState {
    clip: Option<Rect>,
    round: Option<(Rect, f32)>,
    fade: Option<[f32; 4]>,
}

impl PaintState {
    fn advance(&mut self, command: &Draw) {
        match command {
            Draw::Clip(clip) => self.clip = *clip,
            Draw::RoundClip(round) => self.round = *round,
            Draw::EdgeFade(fade) => self.fade = *fade,
            _ => {}
        }
    }

    fn accumulate(&mut self, area: &mut Rect, command: &Draw, padding: f32) {
        self.advance(command);
        if let Some(command_bounds) = bounds(command) {
            *area = union(
                *area,
                self.clip.map_or(command_bounds, |clip| {
                    intersection(command_bounds, clip.inset(-padding))
                }),
            );
        }
    }

    fn matches(&self, other: &Self) -> bool {
        same(&Draw::Clip(self.clip), &Draw::Clip(other.clip))
            && same(&Draw::RoundClip(self.round), &Draw::RoundClip(other.round))
            && self.fade == other.fade
    }
}

fn intersection(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    Rect::new(
        x,
        y,
        ((a.x + a.w).min(b.x + b.w) - x).max(0.),
        ((a.y + a.h).min(b.y + b.h) - y).max(0.),
    )
}

fn changed_span(old: &[Draw], new: &[Draw], padding: f32) -> Rect {
    let prefix = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    let mut before = PaintState::default();
    for command in &old[..prefix] {
        before.advance(command);
    }
    let (old, new) = (&old[prefix..], &new[prefix..]);
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| same(a, b))
        .count();
    let (old, tail) = old.split_at(old.len() - suffix);
    let mut after = before;
    let mut area = Rect::default();
    for command in old {
        before.accumulate(&mut area, command, padding);
    }
    for command in &new[..new.len() - suffix] {
        after.accumulate(&mut area, command, padding);
    }
    for command in tail {
        if before.matches(&after) {
            break;
        }
        before.accumulate(&mut area, command, padding);
        after.accumulate(&mut area, command, padding);
    }
    area
}

fn diff(old: &[Draw], new: &[Draw]) -> Damage {
    let mut area = Rect::default();
    let mut j = 0;
    for (index, command) in new.iter().enumerate() {
        if j < old.len() && same(&old[j], command) {
            j += 1;
            continue;
        }
        let found = (j..old.len().min(j + LOOKAHEAD)).find(|&k| same(&old[k], command));
        if let Some(k) = found {
            for removed in &old[j..k] {
                area = union(area, bounds(removed)?);
            }
            j = k + 1;
        } else {
            area = union(area, bounds(command)?);
            if let Some(previous) = old.get(j)
                && !new[index + 1..new.len().min(index + 1 + LOOKAHEAD)]
                    .iter()
                    .any(|upcoming| same(previous, upcoming))
            {
                area = union(area, bounds(previous)?);
                j += 1;
            }
        }
    }
    for removed in &old[j.min(old.len())..] {
        area = union(area, bounds(removed)?);
    }
    Some(area)
}

/// Logical area a draw command can affect. `None` for clip/mask state commands.
pub fn bounds(command: &Draw) -> Option<Rect> {
    match command {
        Draw::Shape(rect, ..)
        | Draw::RoundedGradient(rect, ..)
        | Draw::DiagonalGradient(rect, ..)
        | Draw::HGradient(rect, ..)
        | Draw::Sheen(rect, ..)
        | Draw::Image(_, rect, ..)
        | Draw::TintedImage(_, rect, ..)
        | Draw::MonoVector(_, rect, ..)
        | Draw::AppImage(_, rect, ..)
        | Draw::MonoAppImage(_, rect, ..) => Some(rect.inset(-1.)),
        Draw::DiagonalGradientBorder(rect, _, width, ..) => Some(rect.inset(-width - 1.)),
        Draw::Shadow(rect, _, blur, _) => Some(rect.inset(-blur - 1.)),
        // Glyphs can extend past their layout box: redraw the full width of the line.
        Draw::Text(_, rect, style, ..) => Some(Rect::new(
            0.,
            rect.y - style.size,
            1920.,
            rect.h + 2. * style.size,
        )),
        Draw::Clip(_) | Draw::RoundClip(_) | Draw::EdgeFade(_) => None,
    }
}

fn rect_eq(a: &Rect, b: &Rect) -> bool {
    a.x == b.x && a.y == b.y && a.w == b.w && a.h == b.h
}

fn same(a: &Draw, b: &Draw) -> bool {
    match (a, b) {
        (Draw::Shape(r1, a1, b1, c1), Draw::Shape(r2, a2, b2, c2)) => {
            rect_eq(r1, r2) && a1 == a2 && b1 == b2 && c1 == c2
        }
        (Draw::RoundedGradient(r1, a1, t1, b1), Draw::RoundedGradient(r2, a2, t2, b2))
        | (Draw::DiagonalGradient(r1, a1, t1, b1), Draw::DiagonalGradient(r2, a2, t2, b2))
        | (Draw::HGradient(r1, a1, t1, b1), Draw::HGradient(r2, a2, t2, b2)) => {
            rect_eq(r1, r2) && a1 == a2 && t1 == t2 && b1 == b2
        }
        (
            Draw::DiagonalGradientBorder(r1, a1, w1, t1, b1),
            Draw::DiagonalGradientBorder(r2, a2, w2, t2, b2),
        ) => rect_eq(r1, r2) && a1 == a2 && w1 == w2 && t1 == t2 && b1 == b2,
        (Draw::Shadow(r1, a1, b1, c1), Draw::Shadow(r2, a2, b2, c2)) => {
            rect_eq(r1, r2) && a1 == a2 && b1 == b2 && c1 == c2
        }
        (Draw::Sheen(r1, a1, p1, c1), Draw::Sheen(r2, a2, p2, c2)) => {
            rect_eq(r1, r2) && a1 == a2 && p1 == p2 && c1 == c2
        }
        (Draw::Text(t1, r1, s1, c1, x1), Draw::Text(t2, r2, s2, c2, x2)) => {
            t1 == t2 && rect_eq(r1, r2) && s1 == s2 && c1 == c2 && x1 == x2
        }
        (Draw::Image(p1, r1, a1, c1), Draw::Image(p2, r2, a2, c2)) => {
            p1 == p2 && rect_eq(r1, r2) && a1 == a2 && c1 == c2
        }
        (Draw::TintedImage(p1, r1, a1, c1, t1), Draw::TintedImage(p2, r2, a2, c2, t2)) => {
            p1 == p2 && rect_eq(r1, r2) && a1 == a2 && c1 == c2 && t1 == t2
        }
        (Draw::MonoVector(p1, r1, c1, t1, m1), Draw::MonoVector(p2, r2, c2, t2, m2)) => {
            p1 == p2 && rect_eq(r1, r2) && c1 == c2 && t1 == t2 && m1 == m2
        }
        (Draw::AppImage(i1, r1, t1), Draw::AppImage(i2, r2, t2)) => {
            Arc::ptr_eq(i1, i2) && rect_eq(r1, r2) && t1 == t2
        }
        (Draw::MonoAppImage(i1, r1, t1, rad1, m1), Draw::MonoAppImage(i2, r2, t2, rad2, m2)) => {
            Arc::ptr_eq(i1, i2) && rect_eq(r1, r2) && t1 == t2 && rad1 == rad2 && m1 == m2
        }
        (Draw::Clip(c1), Draw::Clip(c2)) => match (c1, c2) {
            (Some(r1), Some(r2)) => rect_eq(r1, r2),
            (None, None) => true,
            _ => false,
        },
        (Draw::RoundClip(c1), Draw::RoundClip(c2)) => match (c1, c2) {
            (Some((r1, rad1)), Some((r2, rad2))) => rect_eq(r1, r2) && rad1 == rad2,
            (None, None) => true,
            _ => false,
        },
        (Draw::EdgeFade(f1), Draw::EdgeFade(f2)) => f1 == f2,
        _ => false,
    }
}

fn union(a: Rect, b: Rect) -> Rect {
    if a.w <= 0. || a.h <= 0. {
        return b;
    }
    if b.w <= 0. || b.h <= 0. {
        return a;
    }
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(
        x,
        y,
        (a.x + a.w).max(b.x + b.w) - x,
        (a.y + a.h).max(b.y + b.h) - y,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_scene_reports_empty_damage() {
        let scene = vec![Draw::Shape(
            Rect::new(100., 100., 200., 80.),
            12.,
            0.,
            [1., 1., 1., 1.],
        )];
        let mut tracker = Tracker::default();
        tracker.compare(&scene, 2.);
        tracker.remember(scene.clone());
        assert_eq!(tracker.damage(1), None);

        tracker.compare(&scene, 2.);
        tracker.remember(scene);
        let dmg = tracker.damage(1).expect("expected rect damage");
        assert_eq!(dmg.w, 0.);
        assert_eq!(dmg.h, 0.);
    }

    #[test]
    fn moved_shape_unions_old_and_new_positions() {
        let first = vec![Draw::Shape(
            Rect::new(100., 100., 200., 80.),
            12.,
            0.,
            [1., 0., 0., 1.],
        )];
        let second = vec![Draw::Shape(
            Rect::new(150., 100., 200., 80.),
            12.,
            0.,
            [1., 0., 0., 1.],
        )];
        let mut tracker = Tracker::default();
        tracker.compare(&first, 2.);
        tracker.remember(first);
        tracker.compare(&second, 2.);
        tracker.remember(second);
        let dmg = tracker.damage(1).expect("expected rect damage");
        assert!(dmg.x <= 99. && dmg.x + dmg.w >= 351.);
        assert!(dmg.y <= 99. && dmg.y + dmg.h >= 181.);
    }
}
