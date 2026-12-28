//! `meshvpn desktop do <node> <actions>`: a node's desktop driven by a program (test harnesses,
//! coding agents) without a browser - screenshots, mouse, keyboard, windows, sound - over the
//! same SSH connection and protocol as the viewer (`meshvpn desktop attach` on the node).

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::client::Target;
use super::proto::*;

const NO_SOUND: &str = "this desktop has no sound: the node needs PulseAudio or PipeWire (e.g. the pulseaudio package)";

/// How long a screen must be still before a screenshot (animations aside, the app has drawn).
const SETTLE_MS: u16 = 300;

pub struct Driver {
    child: Child,
    to: ChildStdin,
    rx: mpsc::Receiver<Vec<u8>>,
    pub w: u16,
    pub h: u16,
    windows: Value,
    buttons: u8,
    ping: u32,
    /// Sound being recorded (`listen`): PCM s16le 48 kHz stereo.
    sound: Option<Vec<u8>>,
    /// The desktop has sound (S_STATE).
    has_sound: bool,
}

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Driver {
    /// Connects to the user's desktop session on the node (started if it isn't running).
    pub fn connect(target: &Target) -> Result<Driver> {
        if !target.node.is_self {
            target.remote.log_in(std::slice::from_ref(&target.node));
        }
        let mut child = target
            .std_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting ssh")?;
        let mut to = child.stdin.take().expect("piped");
        let mut from = child.stdout.take().expect("piped");
        let mut errors = child.stderr.take().expect("piped");
        // Before the session's first picture: a program, no picture stream.
        to.write_all(&frame(C_AGENT, b""))?;
        to.flush()?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![];
            let mut chunk = vec![0u8; 256 * 1024];
            loop {
                match from.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        let Ok(msgs) = split(&mut buf) else { break };
                        for m in msgs {
                            if tx.send(m).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            // The connection ended: why, as the last message.
            let mut err = String::new();
            let _ = errors.read_to_string(&mut err);
            let _ = tx.send(frame(0, err.trim().as_bytes()));
        });
        let mut d = Driver {
            child,
            to,
            rx,
            w: 0,
            h: 0,
            windows: json!([]),
            buttons: 0,
            ping: 0,
            sound: None,
            has_sound: false,
        };
        // Starting a desktop can take a while (GNOME: half a minute on a slow machine).
        d.until(S_INIT, Duration::from_secs(120))?;
        Ok(d)
    }

    fn send(&mut self, kind: u8, payload: &[u8]) -> Result<()> {
        self.to
            .write_all(&frame(kind, payload))
            .and_then(|_| self.to.flush())
            .context("the connection to the desktop ended")
    }

    /// Messages until one of `kind` (its payload); the others update what we know.
    fn until(&mut self, kind: u8, timeout: Duration) -> Result<Vec<u8>> {
        let end = Instant::now() + timeout;
        loop {
            match self.next(end)? {
                Some((k, p)) if k == kind => return Ok(p),
                Some(_) => {}
                None => bail!(
                    "no answer from the desktop in {}s (is meshvpn on the node up to date?)",
                    timeout.as_secs()
                ),
            }
        }
    }

    /// Takes in what comes until `end` (sound being recorded, windows...).
    fn pump(&mut self, end: Instant) -> Result<()> {
        while self.next(end)?.is_some() {}
        Ok(())
    }

    /// The next message (None: nothing until `end`), after noting what it says.
    fn next(&mut self, end: Instant) -> Result<Option<(u8, Vec<u8>)>> {
        let m = match self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the connection to the desktop ended"),
        };
        let (k, p) = (m[0], m[5..].to_vec());
        match k {
            0 => bail!(
                "the connection to the desktop ended{}",
                if p.is_empty() {
                    String::new()
                } else {
                    format!(": {}", clean(&String::from_utf8_lossy(&p)))
                }
            ),
            S_INIT => {
                self.w = u16_at(&p, 0);
                self.h = u16_at(&p, 2);
            }
            S_WINDOWS => self.windows = serde_json::from_slice(&p).unwrap_or(json!([])),
            S_STATE => {
                let v: Value = serde_json::from_slice(&p).unwrap_or_default();
                self.has_sound = v["audio"].as_bool().unwrap_or(false);
            }
            S_NOTICE => eprintln!("desktop: {}", clean(&String::from_utf8_lossy(&p))),
            S_AUDIO => {
                if let Some(s) = &mut self.sound
                    && p.first() == Some(&2)
                {
                    s.extend_from_slice(&p[1..]);
                }
            }
            S_FRAME_END => self.send(C_ACK, b"")?, // an older node sent a picture anyway
            _ => {}
        }
        Ok(Some((k, p)))
    }

    /// Everything sent so far has reached the desktop.
    fn sync(&mut self) -> Result<()> {
        self.ping = self.ping.wrapping_add(1);
        let id = self.ping;
        self.send(C_PING, &id.to_le_bytes())?;
        loop {
            let p = self.until(S_PONG, Duration::from_secs(30))?;
            if u32_at(&p, 0) == id {
                return Ok(());
            }
        }
    }

    pub fn screenshot(&mut self) -> Result<Vec<u8>> {
        self.send(C_SHOT, &SETTLE_MS.to_le_bytes())?;
        let png = self.until(S_SHOT, Duration::from_secs(30))?;
        if png.is_empty() {
            bail!("the desktop could not take the screenshot (see the session log on the node)");
        }
        Ok(png)
    }

    fn pointer(&mut self, x: u16, y: u16, buttons: u8) -> Result<()> {
        if x >= self.w || y >= self.h {
            bail!("{x},{y} is outside the screen ({}x{})", self.w, self.h);
        }
        self.buttons = buttons;
        let mut p = Vec::with_capacity(5);
        p.extend_from_slice(&x.to_le_bytes());
        p.extend_from_slice(&y.to_le_bytes());
        p.push(buttons);
        self.send(C_POINTER, &p)
    }

    fn click(&mut self, x: u16, y: u16, button: u8, times: u8) -> Result<()> {
        self.pointer(x, y, self.buttons & !button)?;
        for _ in 0..times {
            self.pointer(x, y, self.buttons | button)?;
            self.pointer(x, y, self.buttons & !button)?;
        }
        Ok(())
    }

    fn key(&mut self, down: bool, keysym: u32, is_char: bool) -> Result<()> {
        let mut p = vec![down as u8, is_char as u8];
        p.extend_from_slice(&keysym.to_le_bytes());
        self.send(C_KEY, &p)
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        for c in text.chars() {
            let (ks, is_char) = match c {
                '\n' => (0xff0d, false),
                '\t' => (0xff09, false),
                c => (char_keysym(c), true),
            };
            self.key(true, ks, is_char)?;
            self.key(false, ks, is_char)?;
        }
        Ok(())
    }

    fn combo(&mut self, combo: &str) -> Result<()> {
        let keys = parse_combo(combo)?;
        for &k in &keys {
            self.key(true, k, false)?;
        }
        for &k in keys.iter().rev() {
            self.key(false, k, false)?;
        }
        Ok(())
    }

    /// A window by id or by (a part of) its title.
    fn window(&self, which: &str) -> Result<u32> {
        let list = self.windows.as_array().cloned().unwrap_or_default();
        if let Ok(id) = which.parse::<u32>()
            && list.iter().any(|w| w["id"] == id)
        {
            return Ok(id);
        }
        let low = which.to_lowercase();
        let found: Vec<&Value> = list
            .iter()
            .filter(|w| w["title"].as_str().is_some_and(|t| t.to_lowercase().contains(&low)))
            .collect();
        match found.as_slice() {
            [w] => Ok(w["id"].as_u64().unwrap_or(0) as u32),
            [] => bail!("no window {which:?} (windows: {})", titles(&list)),
            _ => bail!(
                "{which:?} matches several windows: {}",
                titles(&found.into_iter().cloned().collect::<Vec<_>>())
            ),
        }
    }

    /// The session's sound for `secs` seconds (PCM s16le 48 kHz stereo).
    fn listen(&mut self, secs: f64) -> Result<Vec<u8>> {
        self.sync()?;
        if !self.has_sound {
            bail!(NO_SOUND);
        }
        self.sound = Some(vec![]);
        self.send(C_AUDIO, json!({"on": true, "codecs": ["pcm"]}).to_string().as_bytes())?;
        // The recorder on the node takes a moment to start: the time counts from its first sound.
        let start_by = Instant::now() + Duration::from_secs(10);
        while self.sound.as_ref().is_some_and(|s| s.is_empty()) {
            if self.next(start_by)?.is_none() {
                bail!("no sound came from the desktop (see its session log on the node)");
            }
        }
        self.pump(Instant::now() + Duration::from_secs_f64(secs))?;
        self.send(C_AUDIO, json!({"on": false}).to_string().as_bytes())?;
        let pcm = self.sound.take().unwrap_or_default();
        self.sync()?;
        Ok(pcm)
    }

    /// Plays `pcm` (s16le 48 kHz mono) into the session's microphone, in real time.
    fn mic(&mut self, pcm: &[u8]) -> Result<()> {
        self.sync()?;
        if !self.has_sound {
            bail!(NO_SOUND);
        }
        let start = Instant::now();
        // 20 ms per message.
        for (i, chunk) in pcm.chunks(1920).enumerate() {
            self.pump(start + Duration::from_millis(20 * i as u64))?;
            let mut p = vec![2u8];
            p.extend_from_slice(chunk);
            self.send(C_MIC, &p)?;
        }
        // A moment for the last of it to play, then off.
        self.pump(Instant::now() + Duration::from_millis(300))?;
        self.send(C_MIC, b"")?;
        self.sync()
    }
}

fn titles(list: &[Value]) -> String {
    let t: Vec<String> = list
        .iter()
        .map(|w| format!("{} {:?}", w["id"], w["title"].as_str().unwrap_or("")))
        .collect();
    if t.is_empty() { "none".into() } else { t.join(", ") }
}

/// The X keysym of a typed character (as the viewer sends it).
fn char_keysym(c: char) -> u32 {
    let cp = c as u32;
    if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
        cp
    } else {
        0x0100_0000 + cp
    }
}

/// Keysyms of names like Return, F5, ctrl, a.
fn named_keysym(name: &str) -> Option<u32> {
    let low = name.to_lowercase();
    let ks = match low.as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" => 0xffe9,
        "super" | "meta" | "win" | "cmd" => 0xffeb,
        "altgr" => 0xfe03,
        "return" | "enter" => 0xff0d,
        "tab" => 0xff09,
        "escape" | "esc" => 0xff1b,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "insert" | "ins" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" | "pgup" => 0xff55,
        "pagedown" | "pgdn" => 0xff56,
        "space" => 0x20,
        "menu" => 0xff67,
        "print" => 0xff61,
        "plus" => 0x2b,
        _ => {
            if let Some(n) = low.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())
                && (1..=24).contains(&n)
            {
                return Some(0xffbd + n);
            }
            let mut cs = name.chars();
            return match (cs.next(), cs.next()) {
                // Letters as their key (lower case); Shift is a key of the combination.
                (Some(c), None) => Some(char_keysym(c.to_ascii_lowercase())),
                _ => None,
            };
        }
    };
    Some(ks)
}

fn parse_combo(combo: &str) -> Result<Vec<u32>> {
    // "ctrl++" is Ctrl and Plus.
    let parts: Vec<&str> = if combo.len() > 1 && combo.ends_with("++") {
        let mut p: Vec<&str> = combo[..combo.len() - 2].split('+').collect();
        p.push("+");
        p
    } else {
        combo.split('+').collect()
    };
    parts
        .iter()
        .map(|k| named_keysym(k.trim()).ok_or_else(|| anyhow!("unknown key {k:?} in {combo:?}")))
        .collect()
}

/// Reads a WAV file as PCM s16le 48 kHz mono (16-bit, 32-bit float; any rate and channels).
fn wav_to_mic(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        bail!("not a WAV file");
    }
    let (mut fmt, mut body) = (None, None);
    let mut at = 12;
    while at + 8 <= data.len() {
        let id = &data[at..at + 4];
        let len = u32_at(data, at + 4) as usize;
        let chunk = &data[at + 8..(at + 8 + len).min(data.len())];
        match id {
            b"fmt " => fmt = Some(chunk),
            b"data" => body = Some(chunk),
            _ => {}
        }
        at += 8 + len + (len & 1);
    }
    let (fmt, body) = (
        fmt.ok_or_else(|| anyhow!("WAV without format"))?,
        body.ok_or_else(|| anyhow!("WAV without data"))?,
    );
    let (format, channels, rate, bits) = (u16_at(fmt, 0), u16_at(fmt, 2) as usize, u32_at(fmt, 4), u16_at(fmt, 14));
    if channels == 0 || rate == 0 {
        bail!("broken WAV format");
    }
    let samples: Vec<f32> = match (format, bits) {
        (1, 16) => body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect(),
        (3, 32) => body
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect(),
        (0xfffe, 16) => body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect(),
        _ => bail!("WAV with {bits}-bit samples (format {format}): use 16-bit PCM or 32-bit float"),
    };
    let mono: Vec<f32> = samples
        .chunks_exact(channels)
        .map(|f| f.iter().sum::<f32>() / channels as f32)
        .collect();
    // Linear resampling to 48 kHz (good enough for speech).
    let n = (mono.len() as u64 * 48000 / rate as u64) as usize;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let pos = i as f64 * rate as f64 / 48000.0;
        let (j, f) = (pos as usize, (pos.fract()) as f32);
        let a = mono.get(j).copied().unwrap_or(0.0);
        let b = mono.get(j + 1).copied().unwrap_or(a);
        let v = ((a + (b - a) * f).clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    Ok(out)
}

fn wav(pcm: &[u8], channels: u16) -> Vec<u8> {
    let mut w = Vec::with_capacity(44 + pcm.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&channels.to_le_bytes());
    w.extend_from_slice(&48000u32.to_le_bytes());
    w.extend_from_slice(&(48000 * 2 * channels as u32).to_le_bytes());
    w.extend_from_slice(&(2 * channels).to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    w.extend_from_slice(pcm);
    w
}

/// Loudness of PCM s16le (any channels): the peak, 0..1.
fn peak(pcm: &[u8]) -> f64 {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|b| (i16::from_le_bytes([b[0], b[1]]) as i32).unsigned_abs())
        .max()
        .unwrap_or(0) as f64
        / 32768.0
}

/// What each action takes: (name, number of arguments, help).
pub const ACTIONS: &[(&str, &str)] = &[
    (
        "shot [FILE]",
        "screenshot as PNG (default: <node>.png), once the screen is still",
    ),
    ("windows", "the windows: id, title, active"),
    ("click X Y [left|right|middle]", "click at X,Y"),
    ("double X Y", "double click"),
    ("move X Y", "move the pointer"),
    ("drag X1 Y1 X2 Y2", "drag with the left button"),
    ("scroll X Y N", "N wheel steps at X,Y (negative: up)"),
    ("type TEXT", "type text (any characters; \\n is Enter)"),
    ("key COMBO", "keys together, e.g. ctrl+s, alt+F4, Return, ctrl+shift+t"),
    (
        "activate WINDOW",
        "bring a window to the front (id or part of its title)",
    ),
    ("close WINDOW", "close a window"),
    ("launch COMMAND", "start a program in the session"),
    ("clipboard TEXT", "put text on the session's clipboard"),
    ("size W H", "resize the screen"),
    ("wait SECONDS", "pause"),
    (
        "listen SECONDS [FILE]",
        "record the session's sound (WAV; default: <node>.wav)",
    ),
    ("mic FILE", "play a WAV file into the session's microphone"),
];

fn num<T: std::str::FromStr>(args: &[String], i: usize, what: &str) -> Result<T> {
    args.get(i)
        .ok_or_else(|| anyhow!("{what} missing"))?
        .parse()
        .map_err(|_| anyhow!("{what}: not a number: {:?}", args[i]))
}

/// Runs `actions` (words as given on the command line) in order; one result per action.
pub fn run(target: &Target, actions: &[String], json_out: bool) -> Result<()> {
    let steps = parse(actions)?;
    let mut d = Driver::connect(target)?;
    let node = target.node.name.clone();
    let mut results = vec![];
    for step in &steps {
        let a = &step[..];
        let r = (|| -> Result<Value> {
            Ok(match a[0].as_str() {
                "shot" => {
                    let file = a.get(1).cloned().unwrap_or_else(|| format!("{node}.png"));
                    d.sync()?;
                    let png = d.screenshot()?;
                    std::fs::write(&file, &png).with_context(|| format!("writing {file}"))?;
                    json!({"file": file, "width": d.w, "height": d.h, "bytes": png.len()})
                }
                "windows" => {
                    d.sync()?;
                    json!({"windows": d.windows.clone()})
                }
                "click" | "double" => {
                    let (x, y) = (num(a, 1, "X")?, num(a, 2, "Y")?);
                    let button = match a.get(3).map(String::as_str) {
                        None | Some("left") => 1,
                        Some("right") => 2,
                        Some("middle") => 4,
                        Some(b) => bail!("button {b:?}: left, right or middle"),
                    };
                    d.click(x, y, button, if a[0] == "double" { 2 } else { 1 })?;
                    json!({})
                }
                "move" => {
                    d.pointer(num(a, 1, "X")?, num(a, 2, "Y")?, d.buttons)?;
                    json!({})
                }
                "drag" => {
                    let (x1, y1, x2, y2) = (num(a, 1, "X1")?, num(a, 2, "Y1")?, num(a, 3, "X2")?, num(a, 4, "Y2")?);
                    d.pointer(x1, y1, 0)?;
                    d.pointer(x1, y1, 1)?;
                    // In steps: programs follow a drag by its motion.
                    for i in 1..=10i32 {
                        let x = x1 as i32 + (x2 as i32 - x1 as i32) * i / 10;
                        let y = y1 as i32 + (y2 as i32 - y1 as i32) * i / 10;
                        d.pointer(x as u16, y as u16, 1)?;
                        d.sync()?;
                    }
                    d.pointer(x2, y2, 0)?;
                    json!({})
                }
                "scroll" => {
                    let (x, y, n): (u16, u16, i32) = (num(a, 1, "X")?, num(a, 2, "Y")?, num(a, 3, "N")?);
                    d.pointer(x, y, d.buttons)?;
                    let n = n.clamp(-20, 20) as i8;
                    d.send(C_WHEEL, &[0, n as u8])?;
                    json!({})
                }
                "type" => {
                    d.type_text(&a[1..].join(" ").replace("\\n", "\n"))?;
                    json!({})
                }
                "key" => {
                    for c in &a[1..] {
                        d.combo(c)?;
                    }
                    json!({})
                }
                "activate" | "close" => {
                    d.sync()?;
                    let w = d.window(&a[1..].join(" "))?;
                    d.send(if a[0] == "activate" { C_ACTIVATE } else { C_CLOSE }, &w.to_le_bytes())?;
                    json!({"window": w})
                }
                "launch" => {
                    d.send(C_LAUNCH, a[1..].join(" ").as_bytes())?;
                    json!({})
                }
                "clipboard" => {
                    d.send(C_CLIPBOARD, a[1..].join(" ").as_bytes())?;
                    json!({})
                }
                "size" => {
                    let (w, h): (u16, u16) = (num(a, 1, "W")?, num(a, 2, "H")?);
                    let mut p = w.to_le_bytes().to_vec();
                    p.extend_from_slice(&h.to_le_bytes());
                    d.send(C_RESIZE, &p)?;
                    d.until(S_INIT, Duration::from_secs(10))?;
                    json!({"width": d.w, "height": d.h})
                }
                "wait" => {
                    let s: f64 = num(a, 1, "SECONDS")?;
                    d.sync()?;
                    d.pump(Instant::now() + Duration::from_secs_f64(s.clamp(0.0, 3600.0)))?;
                    json!({})
                }
                "listen" => {
                    let s: f64 = num(a, 1, "SECONDS")?;
                    let file = a.get(2).cloned().unwrap_or_else(|| format!("{node}.wav"));
                    let pcm = d.listen(s.clamp(0.0, 3600.0))?;
                    std::fs::write(&file, wav(&pcm, 2)).with_context(|| format!("writing {file}"))?;
                    json!({"file": file, "seconds": pcm.len() as f64 / 192000.0, "peak": (peak(&pcm) * 1000.0).round() / 1000.0})
                }
                "mic" => {
                    let file = &a[1];
                    let data = std::fs::read(file).with_context(|| format!("reading {file}"))?;
                    let pcm = wav_to_mic(&data).with_context(|| file.clone())?;
                    d.mic(&pcm)?;
                    json!({"seconds": pcm.len() as f64 / 96000.0})
                }
                other => bail!("unknown action {other:?}"),
            })
        })();
        match r {
            Ok(mut v) => {
                v["action"] = json!(a[0]);
                if !json_out {
                    print_result(&v);
                }
                results.push(v);
            }
            Err(e) => {
                if json_out {
                    results.push(json!({"action": a[0], "error": format!("{e:#}")}));
                    println!("{}", serde_json::to_string_pretty(&results)?);
                    std::process::exit(1);
                }
                bail!("{}: {e:#}", a.join(" "));
            }
        }
    }
    // Input of the last action has arrived before the connection ends.
    d.sync()?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&results)?);
    }
    Ok(())
}

/// The node's text on our terminal: no control characters.
use crate::portmap::clean;

fn print_result(v: &Value) {
    match v["action"].as_str().unwrap_or("") {
        "shot" => println!("{} ({}x{})", v["file"].as_str().unwrap_or(""), v["width"], v["height"]),
        "windows" => {
            for w in v["windows"].as_array().into_iter().flatten() {
                println!(
                    "{:>10}  {}{}",
                    w["id"],
                    clean(w["title"].as_str().unwrap_or("")),
                    if w["active"] == true { "  (active)" } else { "" }
                );
            }
        }
        "size" => println!("{}x{}", v["width"], v["height"]),
        "listen" => println!(
            "{} ({:.1}s, peak {})",
            v["file"].as_str().unwrap_or(""),
            v["seconds"].as_f64().unwrap_or(0.0),
            v["peak"]
        ),
        _ => {}
    }
}

/// Splits the words into actions (each name starts one); checks them before connecting.
fn parse(words: &[String]) -> Result<Vec<Vec<String>>> {
    let takes = |name: &str| -> Option<(usize, usize)> {
        // (minimum, maximum) arguments; text is one word (quote it).
        Some(match name {
            "shot" => (0, 1),
            "windows" => (0, 0),
            "click" => (2, 3),
            "double" | "move" => (2, 2),
            "drag" => (4, 4),
            "scroll" => (3, 3),
            "type" | "clipboard" | "launch" | "activate" | "close" | "mic" => (1, 1),
            "key" => (1, 1),
            "size" => (2, 2),
            "wait" => (1, 1),
            "listen" => (1, 2),
            _ => return None,
        })
    };
    let mut out: Vec<Vec<String>> = vec![];
    let mut i = 0;
    while i < words.len() {
        let name = &words[i];
        let Some((min, max)) = takes(name) else {
            bail!(
                "unknown action {name:?} - actions:\n{}",
                ACTIONS
                    .iter()
                    .map(|(a, h)| format!("  {a:<30} {h}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        };
        let mut step = vec![name.clone()];
        let mut j = i + 1;
        while j < words.len() && step.len() <= max && (step.len() <= min || takes(&words[j]).is_none()) {
            step.push(words[j].clone());
            j += 1;
        }
        if step.len() - 1 < min {
            bail!("{name}: needs {min} argument(s)");
        }
        out.push(step);
        i = j;
    }
    if out.is_empty() {
        bail!("no actions given");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn actions_split() {
        let p = parse(&w(&[
            "click",
            "10",
            "20",
            "type",
            "hello world",
            "key",
            "ctrl+s",
            "shot",
            "windows",
        ]))
        .unwrap();
        assert_eq!(
            p,
            vec![
                w(&["click", "10", "20"]),
                w(&["type", "hello world"]),
                w(&["key", "ctrl+s"]),
                w(&["shot"]),
                w(&["windows"])
            ]
        );
        let p = parse(&w(&["click", "1", "2", "right", "shot", "a.png"])).unwrap();
        assert_eq!(p, vec![w(&["click", "1", "2", "right"]), w(&["shot", "a.png"])]);
        // Typed text that is an action's name is text.
        let p = parse(&w(&["type", "windows", "wait", "1"])).unwrap();
        assert_eq!(p, vec![w(&["type", "windows"]), w(&["wait", "1"])]);
        assert!(parse(&w(&["click", "1"])).is_err());
        assert!(parse(&w(&["dance"])).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn combos() {
        assert_eq!(parse_combo("ctrl+s").unwrap(), vec![0xffe3, 's' as u32]);
        assert_eq!(parse_combo("ctrl+shift+T").unwrap(), vec![0xffe3, 0xffe1, 't' as u32]);
        assert_eq!(parse_combo("alt+F4").unwrap(), vec![0xffe9, 0xffc1]);
        assert_eq!(parse_combo("Return").unwrap(), vec![0xff0d]);
        assert_eq!(parse_combo("ctrl++").unwrap(), vec![0xffe3, '+' as u32]);
        assert!(parse_combo("ctrl+nope").is_err());
        assert_eq!(char_keysym('ä'), 0xe4);
        assert_eq!(char_keysym('€'), 0x0100_20ac);
    }

    #[test]
    fn wav_roundtrip() {
        // 24 kHz stereo 16-bit -> 48 kHz mono, twice as many frames.
        let pcm: Vec<u8> = (0..480i16)
            .flat_map(|i| [i * 10, i * 10])
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let mut file = wav(&pcm, 2);
        file[24..28].copy_from_slice(&24000u32.to_le_bytes());
        let mono = wav_to_mic(&file).unwrap();
        assert_eq!(mono.len(), 960 * 2);
        assert!((peak(&mono) - 4790.0 / 32768.0).abs() < 0.01);
        assert!(wav_to_mic(b"nope").is_err());
    }
}
