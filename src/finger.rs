//! The pointer as one finger on the phone, in a thread of its own so that nothing waits for the window to draw.
//! A click is a touch, sent the moment it happens. The wheel and the touchpad are a finger too: Android's own wheel
//! events move lists in hard jumps, while a dragged finger scrolls them the way the phone does.

use crate::session::{Control, Touch};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Between two moves of a scrolling finger.
const STEP: Duration = Duration::from_millis(8);
/// The part of the distance still to go that one step covers.
const EASE: f32 = 0.3;
/// The finger is taken away after this long without the wheel.
const REST: Duration = Duration::from_millis(140);
/// Android ignores this much of a drag before it scrolls (display pixels at our density); it is added on the first
/// turn so a single notch is not swallowed.
const SLOP: f32 = 18.0;

enum Msg {
    Touch(Touch, (i32, i32)),
    /// the wheel turned with the pointer at `at`: move the content under it by `by` display pixels
    Scroll { at: (i32, i32), by: (f32, f32) },
}

pub struct Finger(Sender<Msg>);

impl Finger {
    pub fn new(control: Control) -> Finger {
        let (tx, rx) = channel();
        std::thread::spawn(move || run(control, rx));
        Finger(tx)
    }

    pub fn touch(&self, action: Touch, at: (i32, i32)) {
        let _ = self.0.send(Msg::Touch(action, at));
    }

    pub fn scroll(&self, at: (i32, i32), by: (f32, f32)) {
        let _ = self.0.send(Msg::Scroll { at, by });
    }
}

struct Drag {
    from: (i32, i32),
    at: (f32, f32),
    left: (f32, f32),
    turned: Instant,
}

/// One step of the way left: eased, but never so small that the end is never reached.
fn step(left: f32) -> f32 {
    let s = left * EASE;
    if s.abs() >= 1.0 {
        s
    } else {
        left.clamp(-1.0, 1.0)
    }
}

fn start(control: &Control, from: (i32, i32), by: (f32, f32)) -> Drag {
    control.touch(Touch::Down, from.0, from.1);
    let over = |v: f32| if v == 0.0 { 0.0 } else { v + SLOP.copysign(v) };
    // only the stronger direction pays for the slop: a straight scroll stays straight
    let left = if by.1.abs() >= by.0.abs() { (by.0, over(by.1)) } else { (over(by.0), by.1) };
    Drag { from, at: (from.0 as f32, from.1 as f32), left, turned: Instant::now() }
}

fn run(control: Control, rx: Receiver<Msg>) {
    let mut drag: Option<Drag> = None;
    // the finger is taken away as cancelled: a scroll must neither click nor fling
    let lift = |d: Drag| control.touch(Touch::Cancel, d.at.0 as i32, d.at.1 as i32);
    loop {
        let msg = if drag.is_some() {
            match rx.recv_timeout(STEP) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };
        match msg {
            Some(Msg::Touch(action, p)) => {
                if let Some(d) = drag.take() {
                    lift(d);
                }
                control.touch(action, p.0, p.1);
            }
            Some(Msg::Scroll { at, by }) => {
                match &mut drag {
                    Some(d) => {
                        d.left.0 += by.0;
                        d.left.1 += by.1;
                        d.turned = Instant::now();
                    }
                    None => drag = Some(start(&control, at, by)),
                }
                // more turns may be waiting: they are all taken before the finger moves
                continue;
            }
            None => {}
        }
        let Some(d) = &mut drag else { continue };
        if d.left == (0.0, 0.0) {
            if d.turned.elapsed() >= REST {
                if let Some(d) = drag.take() {
                    lift(d);
                }
            }
            continue;
        }
        let s = (step(d.left.0), step(d.left.1));
        d.at = (d.at.0 + s.0, d.at.1 + s.1);
        d.left = (d.left.0 - s.0, d.left.1 - s.1);
        let (w, h) = *control.size.lock().unwrap();
        if d.at.0 < 4.0 || d.at.1 < 4.0 || d.at.0 > w as f32 - 4.0 || d.at.1 > h as f32 - 4.0 {
            // out of room: lift, and go on from where the pointer is
            let (from, left) = (d.from, d.left);
            if let Some(d) = drag.take() {
                lift(d);
            }
            if left != (0.0, 0.0) {
                drag = Some(start(&control, from, left));
            }
        } else {
            control.touch(Touch::Move, d.at.0 as i32, d.at.1 as i32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_way_is_covered_exactly_and_ends() {
        for whole in [1.0f32, -7.3, 600.0] {
            let (mut left, mut gone, mut n) = (whole, 0.0, 0);
            while left != 0.0 {
                let s = step(left);
                left -= s;
                gone += s;
                n += 1;
                assert!(n < 100);
            }
            assert!((gone - whole).abs() < 0.01);
        }
    }
}
