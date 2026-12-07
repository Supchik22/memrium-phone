//! A phone program in a window of its own: `memrium_phone [package] [title]`.
//!
//! The phone opens the program on a virtual display (its own screen stays free). Clicks are touches, the wheel drags like a finger,
//! the right button goes back, typing types. Resizing the window resizes the display. A picture dropped on the window is
//! pasted into the field that has the cursor (see `dropping.rs`); other files go to the phone's Download.

mod dropping;
mod finger;
mod session;

use chebrium::app::{self, App, Config, Decorations, Host, KeyEvent, Keysym, Modifiers, PointerEvt, PointerKind, Waker};
use chebrium::draw::Align;
use chebrium::live::{Frame, LiveLayer};
use chebrium::picture::Pic;
use chebrium::ui::Ui;
use finger::Finger;
use session::{Event, Session, Touch};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Display pixels per window pixel, and the density that makes the program's text a phone's size in the window.
const SHARP: f32 = 2.0;
const DPI: u32 = 320;
/// How far one notch of the wheel drags, in window pixels.
const NOTCH: f32 = 70.0;
const GROUND: [f32; 3] = [0.02, 0.02, 0.025];
/// Typing in other alphabets borrows the clipboard; it is given back after this much quiet.
const TYPING_PAUSE: Duration = Duration::from_millis(1500);

/// The display for a window: even, a multiple of 8, within what the encoder takes.
fn display_size(window: [f32; 2]) -> (u32, u32) {
    let k = SHARP.min(2400.0 / window[0].max(window[1]).max(1.0));
    let fit = |v: f32| ((v * k / 8.0).round() as u32).clamp(40, 300) * 8;
    (fit(window[0]), fit(window[1]))
}

enum Note {
    Connected(Result<Box<Session>, String>),
    Dropped(Result<String, String>),
}

struct Phone {
    package: String,
    session: Option<Box<Session>>,
    notes: (Sender<Note>, Receiver<Note>),
    waker: Option<Waker>,
    starting: bool,
    status: String,
    /// a short message at the bottom, and when it came
    toast: Option<(String, Instant)>,
    frame: Option<Arc<Frame>>,
    fallback: Option<(u64, Arc<Pic>)>,
    /// where the picture is in the window
    picture: [f32; 4],
    finger: Option<Finger>,
    /// the left button is down on the phone
    held: bool,
    /// the window's size, and since when it differs from the display's
    wanted: (u32, u32),
    asked: (u32, u32),
    changed: Instant,
    /// the clipboard before we borrowed it for typing, and the last borrowed use
    borrowed: Option<(Option<String>, Instant)>,
}

impl Phone {
    fn say(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now()));
    }

    /// The display's pixel under a point of the window.
    fn display_point(&self, p: [f32; 2]) -> Option<(i32, i32)> {
        let f = self.frame.as_ref()?;
        let r = self.picture;
        if r[2] <= 0.0 || r[3] <= 0.0 {
            return None;
        }
        let x = ((p[0] - r[0]) / r[2]).clamp(0.0, 0.999) * f.w as f32;
        let y = ((p[1] - r[1]) / r[3]).clamp(0.0, 0.999) * f.h as f32;
        Some((x as i32, y as i32))
    }

    fn connect(&mut self, size: (u32, u32)) {
        let Some(waker) = self.waker.clone() else { return };
        self.starting = true;
        self.asked = size;
        let (tx, package) = (self.notes.0.clone(), self.package.clone());
        std::thread::spawn(move || {
            let made = Session::start(size, DPI, waker.clone()).inspect(|s| s.control.start_app(&package));
            let _ = tx.send(Note::Connected(made.map(Box::new)));
            waker.wake();
        });
    }

    fn type_text(&mut self, text: &str) {
        let Some(s) = &self.session else { return };
        if text.is_ascii() {
            s.control.text(text);
            return;
        }
        if self.borrowed.is_none() {
            self.borrowed = Some((s.control.get_clipboard(), Instant::now()));
        }
        s.control.set_clipboard(text, true);
        if let Some(b) = &mut self.borrowed {
            b.1 = Instant::now();
        }
    }
}

impl App for Phone {
    fn start(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn tick(&mut self, host: &mut Host) {
        while let Ok(note) = self.notes.1.try_recv() {
            match note {
                Note::Connected(Ok(s)) => {
                    self.finger = Some(Finger::new(s.control.clone()));
                    self.session = Some(s);
                    self.starting = false;
                }
                Note::Connected(Err(e)) => self.status = format!("No connection: {e}"),
                Note::Dropped(r) => {
                    let text = r.unwrap_or_else(|e| format!("Not sent: {e}"));
                    self.say(text);
                }
            }
            host.redraw = true;
        }
        let mut ended = None;
        if let Some(s) = &self.session {
            while let Ok(e) = s.events.try_recv() {
                match e {
                    Event::Ended(why) => ended = Some(why),
                    Event::Size(..) => {}
                }
                host.redraw = true;
            }
        }
        if let Some(why) = ended {
            self.status = format!("Disconnected: {why}");
            self.session = None;
            self.finger = None;
            self.held = false;
            self.frame = None;
        }
    }

    fn draw(&mut self, ui: &mut Ui<'_>, size: [f32; 2], host: &mut Host) {
        let wanted = display_size(size);
        if wanted != self.wanted {
            self.wanted = wanted;
            self.changed = Instant::now();
        }
        if !self.starting && self.session.is_none() && self.status.is_empty() {
            self.connect(wanted);
        }
        if let Some(s) = &self.session {
            // the display follows the window once it rests
            if self.wanted != self.asked {
                if self.changed.elapsed() > Duration::from_millis(400) {
                    s.control.resize(self.wanted.0, self.wanted.1);
                    self.asked = self.wanted;
                } else {
                    host.redraw = true;
                }
            }
            if let Some(f) = s.frames.take() {
                self.frame = Some(f);
            }
        }
        match &self.frame {
            Some(f) => {
                let layer = LiveLayer::fitted(f.clone(), [0.0, 0.0, size[0], size[1]], GROUND);
                self.picture = layer.dest;
                if host.gpu_layer {
                    host.live = Some(layer);
                } else {
                    ui.fill([0.0, 0.0, size[0], size[1]], 0.0, GROUND, 1.0);
                    if self.fallback.as_ref().map(|p| p.0) != Some(f.id) {
                        self.fallback = Some((f.id, Arc::new(f.to_pic())));
                    }
                    if let Some((_, pic)) = &self.fallback {
                        ui.picture(self.picture, pic, [0.0, 0.0, f.w as f32, f.h as f32], 1.0);
                    }
                }
            }
            None => {
                host.live = None;
                ui.fill([0.0, 0.0, size[0], size[1]], 0.0, GROUND, 1.0);
                let text = if self.status.is_empty() { "Opening on the phone…" } else { &self.status };
                ui.text(size[0] / 2.0, size[1] / 2.0, text, 14.0, false, [1.0; 3], 0.8, Align::Center);
            }
        }

        if let Some(s) = &self.session {
            if let Some((before, last)) = &self.borrowed {
                if last.elapsed() > TYPING_PAUSE {
                    s.control.set_clipboard(before.as_deref().unwrap_or(""), false);
                    self.borrowed = None;
                } else {
                    host.redraw = true;
                }
            }
        }

        // files held over the window: say what letting go will do
        if host.drag_over.is_some() {
            let r = [12.0, 12.0, size[0] - 24.0, size[1] - 24.0];
            ui.fill(r, 18.0, ui.accent, 0.18);
            ui.fill([size[0] / 2.0 - 150.0, 24.0, 300.0, 34.0], 17.0, [0.0; 3], 0.75);
            ui.text(size[0] / 2.0, 46.0, "Drop to paste where the cursor is", 13.0, true, [1.0; 3], 1.0, Align::Center);
        }
        if let Some((text, at)) = &self.toast {
            if at.elapsed() < Duration::from_secs(4) {
                let w = ui.measure_raw(text, 13.0, true) + 32.0;
                ui.fill([(size[0] - w) / 2.0, size[1] - 58.0, w, 34.0], 17.0, [0.0; 3], 0.8);
                ui.text_raw(size[0] / 2.0, size[1] - 36.0, text, 13.0, true, [1.0; 3], 1.0, Align::Center);
                host.redraw = true;
            } else {
                self.toast = None;
            }
        }
    }

    fn dropped(&mut self, files: Vec<PathBuf>, text: String, host: &mut Host) {
        let Some(s) = &self.session else { return };
        if files.is_empty() {
            // dropped text: pasted where the cursor is
            if !text.is_empty() {
                let control = s.control.clone();
                std::thread::spawn(move || {
                    let before = control.get_clipboard();
                    control.set_clipboard(&text, true);
                    std::thread::sleep(Duration::from_millis(1500));
                    control.set_clipboard(before.as_deref().unwrap_or(""), false);
                });
            }
            return;
        }
        let (control, tx, waker) = (s.control.clone(), self.notes.0.clone(), self.waker.clone());
        self.say("Sending to the phone…");
        host.redraw = true;
        std::thread::spawn(move || {
            // one after another: they share the clipboard
            for f in files {
                let _ = tx.send(Note::Dropped(dropping::drop_file(&control, &f)));
                if let Some(w) = &waker {
                    w.wake();
                }
            }
        });
    }

    /// The pointer goes to the phone from here, event by event, not once a drawn frame.
    fn raw_pointer(&mut self, event: &PointerEvt, _mods: &Modifiers, host: &mut Host) -> bool {
        let at = self.display_point(event.pos);
        let (Some(s), Some(finger), Some(at)) = (&self.session, &self.finger, at) else { return false };
        match event.kind {
            PointerKind::Press { button: 0x110, .. } => {
                finger.touch(Touch::Down, at);
                self.held = true;
            }
            PointerKind::Motion if self.held => finger.touch(Touch::Move, at),
            PointerKind::Release { button: 0x110 } if self.held => {
                finger.touch(Touch::Up, at);
                self.held = false;
            }
            PointerKind::Press { button: 0x111, .. } => s.control.back(),
            PointerKind::Axis { dx, dy, discrete_x, discrete_y } => {
                // a wheel's notch is a good swipe; a touchpad's own distance is followed as it is
                let turn = |smooth: f32, notches: i32| if notches != 0 { notches as f32 * NOTCH } else { smooth };
                let k = self.frame.as_ref().map_or(SHARP, |f| f.w as f32 / self.picture[2].max(1.0));
                let by = (-turn(dx, discrete_x) * k, -turn(dy, discrete_y) * k);
                if by != (0.0, 0.0) {
                    finger.scroll(at, by);
                }
            }
            _ => return false,
        }
        host.redraw = true;
        true
    }

    fn raw_key(&mut self, event: &KeyEvent, mods: &Modifiers, _serial: u32, host: &mut Host) -> bool {
        // Ctrl+V: this computer's clipboard, pasted into the phone (evdev 47, whatever the layout)
        if mods.ctrl && event.raw_code == 47 {
            host.paste = true;
            return true;
        }
        let Some(s) = &self.session else { return false };
        let code = match event.keysym {
            Keysym::BackSpace => 67,
            Keysym::Return | Keysym::KP_Enter => 66,
            Keysym::Delete => 112,
            Keysym::Left => 21,
            Keysym::Right => 22,
            Keysym::Up => 19,
            Keysym::Down => 20,
            Keysym::Tab => 61,
            Keysym::Home => 122,
            Keysym::End => 123,
            Keysym::Escape => 4,
            _ => {
                let typed = event.utf8.clone().filter(|t| !mods.ctrl && !mods.alt && !t.chars().any(char::is_control) && !t.is_empty());
                return match typed {
                    Some(t) => {
                        self.type_text(&t);
                        host.redraw = true;
                        true
                    }
                    None => false,
                };
            }
        };
        s.control.key(code, 0);
        true
    }

    fn clipboard(&mut self, text: String, _host: &mut Host) {
        if let Some(s) = &self.session {
            s.control.set_clipboard(&text, true);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let package = args.next().unwrap_or_else(|| "org.telegram.messenger".into());
    if !package.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') {
        eprintln!("usage: memrium_phone [package] [title]");
        std::process::exit(2);
    }
    let title = args.next().unwrap_or_else(|| format!("Phone · {}", package.rsplit('.').next().unwrap_or(&package)));
    let phone = Phone {
        package: package.clone(),
        session: None,
        notes: channel(),
        waker: None,
        starting: false,
        status: String::new(),
        toast: None,
        frame: None,
        fallback: None,
        picture: [0.0; 4],
        finger: None,
        held: false,
        wanted: (0, 0),
        asked: (0, 0),
        changed: Instant::now(),
        borrowed: None,
    };
    // each phone program is a window of its own to the dock and the task switcher
    app::run(Config::new(&title, &format!("memrium_phone.{package}")).size(420, 780).decorations(Decorations::Server), phone);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_are_even_and_bounded() {
        assert_eq!(display_size([430.0, 860.0]), (864, 1720));
        let (w, h) = display_size([3000.0, 1000.0]);
        assert!(w <= 2400 && h <= 2400 && w % 8 == 0 && h % 8 == 0);
    }
}
