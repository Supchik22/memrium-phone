//! One phone program in a virtual display of its own, spoken to over adb. The phone side is the server of scrcpy
//! (Apache-2.0, version 4.0, installed on this computer); this is a client of our own for its protocol: H.264 video
//! (decoded to NV12), and control messages for touches, keys, the clipboard and the display's size.

use chebrium::app::Waker;
use chebrium::live::{Color, Frame, Mailbox, PixelFormat};
use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use openh264::nal_units;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VERSION: &str = "4.0";
const JAR: &str = "/run/current-system/sw/share/scrcpy/scrcpy-server";
const REMOTE_JAR: &str = "/data/local/tmp/memrium-scrcpy.jar";

pub fn adb() -> PathBuf {
    if let Some(p) = std::env::var_os("ADB") {
        return p.into();
    }
    let sdk = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Android/Sdk/platform-tools/adb"));
    sdk.filter(|p| p.exists()).unwrap_or_else(|| "adb".into())
}

/// Runs an adb command; its output, or what went wrong.
pub fn run(args: &[&str]) -> Result<String, String> {
    let o = Command::new(adb()).args(args).output().map_err(|e| format!("adb: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// What the window hears from the connection.
pub enum Event {
    /// the display's size changed
    Size(u32, u32),
    Ended(String),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Touch {
    Down = 0,
    Up = 1,
    Move = 2,
    Cancel = 3,
}

/// Sends control messages; shared by the window and the threads that drop files.
#[derive(Clone)]
pub struct Control {
    socket: Arc<Mutex<TcpStream>>,
    /// the display's size now: touches are given in it
    pub size: Arc<Mutex<(u32, u32)>>,
    clipboard: Arc<Mutex<Option<Sender<String>>>>,
}

pub fn touch_message(action: Touch, x: i32, y: i32, size: (u32, u32)) -> Vec<u8> {
    let mut m = vec![2, action as u8];
    // the pointer id of a generic finger
    m.extend((-2i64).to_be_bytes());
    m.extend(x.to_be_bytes());
    m.extend(y.to_be_bytes());
    m.extend((size.0 as u16).to_be_bytes());
    m.extend((size.1 as u16).to_be_bytes());
    m.extend((if matches!(action, Touch::Up | Touch::Cancel) { 0u16 } else { 0xffff }).to_be_bytes());
    m.extend([0; 8]);
    m
}

impl Control {
    fn send(&self, message: &[u8]) {
        let _ = self.socket.lock().unwrap().write_all(message);
    }

    pub fn touch(&self, action: Touch, x: i32, y: i32) {
        self.send(&touch_message(action, x, y, *self.size.lock().unwrap()));
    }

    /// An Android key, pressed and let go.
    pub fn key(&self, code: u32, meta: u32) {
        for action in [0u8, 1] {
            let mut m = vec![0, action];
            m.extend(code.to_be_bytes());
            m.extend(0u32.to_be_bytes());
            m.extend(meta.to_be_bytes());
            self.send(&m);
        }
    }

    /// Plain ASCII typing; Android cannot make other letters from keys (see `set_clipboard` with `paste`).
    pub fn text(&self, text: &str) {
        let mut m = vec![1];
        m.extend((text.len() as u32).to_be_bytes());
        m.extend(text.as_bytes());
        self.send(&m);
    }

    pub fn set_clipboard(&self, text: &str, paste: bool) {
        let mut m = vec![9];
        m.extend(0u64.to_be_bytes());
        m.push(paste as u8);
        m.extend((text.len() as u32).to_be_bytes());
        m.extend(text.as_bytes());
        self.send(&m);
    }

    /// The text on the phone's clipboard; `None` when it holds none (a picture, or nothing). Waits briefly.
    pub fn get_clipboard(&self) -> Option<String> {
        let (tx, rx) = channel();
        *self.clipboard.lock().unwrap() = Some(tx);
        self.send(&[8, 0]);
        let got = rx.recv_timeout(Duration::from_millis(800)).ok();
        *self.clipboard.lock().unwrap() = None;
        got
    }

    pub fn start_app(&self, package: &str) {
        let mut m = vec![16, package.len().min(255) as u8];
        m.extend(&package.as_bytes()[..package.len().min(255)]);
        self.send(&m);
    }

    pub fn resize(&self, w: u32, h: u32) {
        let mut m = vec![21];
        m.extend((w as u16).to_be_bytes());
        m.extend((h as u16).to_be_bytes());
        self.send(&m);
    }

    pub fn back(&self) {
        self.send(&[4, 0]);
        self.send(&[4, 1]);
    }
}

pub struct Session {
    pub control: Control,
    pub events: Receiver<Event>,
    pub frames: Mailbox,
    server: Child,
    video: TcpStream,
    ended: Arc<AtomicBool>,
}

fn connect(port: u16) -> std::io::Result<TcpStream> {
    TcpStream::connect(("127.0.0.1", port))
}

impl Session {
    /// Starts the server for a new display of `size` pixels and connects to it.
    pub fn start(size: (u32, u32), dpi: u32, waker: Waker) -> Result<Session, String> {
        run(&["push", JAR, REMOTE_JAR])?;
        let scid = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.subsec_nanos() ^ std::process::id()) & 0x7fff_ffff;
        let port: u16 = run(&["forward", "tcp:0", &format!("localabstract:scrcpy_{scid:08x}")])?.trim().parse().map_err(|_| "adb gave no port")?;
        let mut server = Command::new(adb())
            .arg("shell")
            .arg(format!("CLASSPATH={REMOTE_JAR}"))
            .args(["app_process", "/", "com.genymobile.scrcpy.Server", VERSION])
            .arg(format!("scid={scid:08x}"))
            .args(["log_level=info", "tunnel_forward=true", "audio=false", "clipboard_autosync=false", "flex_display=true"])
            .arg(format!("new_display={}x{}/{dpi}", size.0, size.1))
            .args(["max_fps=60", "video_bit_rate=8000000"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("adb: {e}"))?;
        let said = server.stdout.take();
        std::thread::spawn(move || {
            for line in said.into_iter().flat_map(|s| BufReader::new(s).lines().map_while(Result::ok)) {
                eprintln!("phone: {line}");
            }
        });
        // adb accepts at once, whether the server listens yet or not: the first byte says it does
        let mut video = None;
        for _ in 0..80 {
            if let Ok(mut s) = connect(port) {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut dummy = [0];
                if s.read_exact(&mut dummy).is_ok() {
                    video = Some(s);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let control = video.as_ref().and_then(|_| connect(port).ok());
        let _ = run(&["forward", "--remove", &format!("tcp:{port}")]);
        let (Some(mut video), Some(control)) = (video, control) else {
            let _ = server.kill();
            return Err("the phone's server did not answer".into());
        };
        let mut meta = [0; 68];
        video.read_exact(&mut meta).map_err(|e| format!("video: {e}"))?;
        if &meta[64..] != b"h264" {
            return Err("the phone sends a video format we do not read".into());
        }
        let _ = video.set_read_timeout(None);
        let _ = control.set_nodelay(true);

        let (tx, events) = channel();
        let frames = Mailbox::new();
        let ended = Arc::new(AtomicBool::new(false));
        let control = Control { socket: Arc::new(Mutex::new(control)), size: Arc::new(Mutex::new(size)), clipboard: Arc::default() };
        read_replies(&control);
        let reader = video.try_clone().map_err(|e| e.to_string())?;
        {
            let (control, frames, ended) = (control.clone(), frames.clone(), ended.clone());
            std::thread::spawn(move || {
                let why = read_video(reader, &control, &frames, &tx, &waker).err().unwrap_or_default();
                trace(&format!("video ended: {why}"));
                if !ended.load(Ordering::SeqCst) {
                    let _ = tx.send(Event::Ended(why));
                    waker.wake();
                }
            });
        }
        Ok(Session { control, events, frames, server, video, ended })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
        // the server ends with its sockets, and takes the virtual display with it
        let _ = self.video.shutdown(Shutdown::Both);
        let _ = self.control.socket.lock().unwrap().shutdown(Shutdown::Both);
        std::thread::sleep(Duration::from_millis(200));
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// The phone's messages on the control socket: its clipboard, when asked.
fn read_replies(control: &Control) {
    let Ok(mut socket) = control.socket.lock().unwrap().try_clone() else { return };
    let waiting = control.clipboard.clone();
    std::thread::spawn(move || loop {
        let mut kind = [0];
        if socket.read_exact(&mut kind).is_err() {
            break;
        }
        let skip = |s: &mut TcpStream, n: usize| -> std::io::Result<Vec<u8>> {
            let mut b = vec![0; n];
            s.read_exact(&mut b)?;
            Ok(b)
        };
        let done: std::io::Result<()> = (|| {
            match kind[0] {
                0 => {
                    let len = u32::from_be_bytes(skip(&mut socket, 4)?.try_into().unwrap()) as usize;
                    let text = String::from_utf8_lossy(&skip(&mut socket, len.min(1 << 20))?).into_owned();
                    if let Some(tx) = waiting.lock().unwrap().take() {
                        let _ = tx.send(text);
                    }
                }
                1 => drop(skip(&mut socket, 8)?),
                2 => {
                    let head = skip(&mut socket, 4)?;
                    skip(&mut socket, u16::from_be_bytes([head[2], head[3]]) as usize)?;
                }
                _ => return Err(std::io::ErrorKind::InvalidData.into()),
            }
            Ok(())
        })();
        if done.is_err() {
            break;
        }
    });
}

/// What the last second of video cost, for the log.
#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    packets: u32,
    bytes: usize,
    frames: u32,
    decode: Duration,
    worst: Duration,
    convert: Duration,
    dropped: u64,
}

impl Stats {
    fn packet(&mut self, len: usize) {
        self.packets += 1;
        self.bytes += len;
    }

    fn frame(&mut self, decode: Duration, convert: Duration, dropped: u64) {
        self.frames += 1;
        self.decode += decode;
        self.worst = self.worst.max(decode);
        self.convert += convert;
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() >= Duration::from_secs(1) {
            let n = self.frames.max(1);
            trace(&format!(
                "{:.0} fps in, {} KB/s, decode {:.1} ms (worst {:.1}), convert {:.1} ms, not shown {}",
                self.frames as f32 / since.elapsed().as_secs_f32(),
                self.bytes / 1024,
                (self.decode / n).as_secs_f32() * 1000.0,
                self.worst.as_secs_f32() * 1000.0,
                (self.convert / n).as_secs_f32() * 1000.0,
                dropped - self.dropped,
            ));
            *self = Stats { dropped, ..Stats::default() };
        }
    }
}

/// With `MEMRIUM_PHONE_LOG` set: what crosses the connection, on stderr.
fn trace(what: &str) {
    if std::env::var_os("MEMRIUM_PHONE_LOG").is_some() {
        eprintln!("trace: {what}");
    }
}

/// Some phones' encoders (the Redmi's) name H.264 level 1.0 for a picture far beyond it, and the decoder, taking them
/// at their word, finds no room for the picture: the sequence parameter sets are rewritten to say level 5.2.
fn raise_level(stream: &mut [u8]) {
    let mut i = 0;
    while i + 6 < stream.len() {
        if stream[i..i + 3] == [0, 0, 1] {
            // header byte (type 7: sequence parameters), profile, constraints, level
            if stream[i + 3] & 0x1f == 7 && stream[i + 6] < 52 {
                stream[i + 6] = 52;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
}

/// A decoded picture as NV12, which the window's graphics card takes as it is.
fn nv12(picture: &impl YUVSource) -> Option<Frame> {
    let (w, h) = picture.dimensions();
    let (w, h) = (w & !1, h & !1);
    let (sy, su, sv) = picture.strides();
    let mut data = Vec::with_capacity(w * h * 3 / 2);
    for row in 0..h {
        data.extend_from_slice(picture.y().get(row * sy..row * sy + w)?);
    }
    for row in 0..h / 2 {
        let u = picture.u().get(row * su..row * su + w / 2)?;
        let v = picture.v().get(row * sv..row * sv + w / 2)?;
        let from = data.len();
        data.resize(from + w, 0);
        for ((pair, u), v) in data[from..].chunks_exact_mut(2).zip(u).zip(v) {
            pair[0] = *u;
            pair[1] = *v;
        }
    }
    Frame::new(w as u32, h as u32, PixelFormat::Nv12, Color { limited: true, bt709: true }, data)
}

fn read_video(mut video: TcpStream, control: &Control, frames: &Mailbox, tx: &Sender<Event>, waker: &Waker) -> Result<(), String> {
    let lost = |e: std::io::Error| format!("the phone is gone ({e})");
    let mut decoder: Option<Decoder> = None;
    // the stream's parameter sets, which go before the next picture
    let mut config = Vec::new();
    let mut stats = Stats::default();
    loop {
        let mut head = [0; 12];
        video.read_exact(&mut head).map_err(lost)?;
        // a session packet: the display's size, before the video of that size
        if head[0] & 0x80 != 0 {
            let w = u32::from_be_bytes(head[4..8].try_into().unwrap());
            let h = u32::from_be_bytes(head[8..].try_into().unwrap());
            if w == 0 || h == 0 || w > 4096 || h > 4096 || w % 2 != 0 || h % 2 != 0 {
                return Err(format!("a display of {w} x {h}?"));
            }
            *control.size.lock().unwrap() = (w, h);
            // not flushing between pictures: that throws away the references the next one is built on
            let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
            decoder = Some(Decoder::with_api_config(openh264::OpenH264API::from_source(), config).map_err(|e| format!("decoder: {e}"))?);
            let _ = tx.send(Event::Size(w, h));
            waker.wake();
            continue;
        }
        let flags = u64::from_be_bytes(head[..8].try_into().unwrap());
        let len = u32::from_be_bytes(head[8..].try_into().unwrap()) as usize;
        if len > 8 << 20 {
            return Err("a video packet too large".into());
        }
        let mut data = vec![0; len];
        video.read_exact(&mut data).map_err(lost)?;
        if flags & (1 << 62) != 0 {
            config = data;
            continue;
        }
        let d = decoder.as_mut().ok_or("video before its size")?;
        let mut unit = std::mem::take(&mut config);
        unit.extend(data);
        // a picture the decoder cannot read is skipped: the next key frame repairs it
        raise_level(&mut unit);
        // (it takes one NAL unit at a time: the first packet holds the parameter sets and the first picture)
        stats.packet(unit.len());
        for nal in nal_units(&unit) {
            let began = Instant::now();
            match d.decode(nal) {
                Ok(Some(picture)) => {
                    let decoded = Instant::now();
                    if let Some(f) = nv12(&picture) {
                        stats.frame(decoded - began, decoded.elapsed(), frames.dropped());
                        frames.put(f);
                        waker.wake();
                    }
                }
                Ok(None) => {}
                Err(e) => trace(&format!("decode: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_too_low_level_is_raised() {
        let mut s = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x0a, 0xac, 0, 0, 0, 1, 0x68, 0xea, 0x43, 0x0a];
        raise_level(&mut s);
        assert_eq!(s[7], 52);
        assert_eq!(s[16], 0x0a);
    }

    #[test]
    fn messages_have_the_sizes_the_server_reads() {
        assert_eq!(touch_message(Touch::Down, 1, 2, (100, 200)).len(), 32);
    }
}
