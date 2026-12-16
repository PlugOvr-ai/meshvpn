//! Sound for the browser: what a desktop plays, as Opus packets through the system's ffmpeg,
//! or as plain PCM (ffmpeg without libopus, or only `parec` there). The browser plays them as
//! they come (WebCodecs' AudioDecoder for Opus). A shared screen (`--screen`): the default
//! output of the machine. A session of meshvpn's own: a speaker and a microphone of its own
//! (`Devices`) on the user's sound server (PulseAudio, or PipeWire's pulse server), or on one
//! started for the session where none runs (containers); the browser's microphone plays into
//! that microphone.

use anyhow::{Result, bail};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

pub const OPUS: u8 = 1;
pub const PCM: u8 = 2;
/// 20 ms of 48 kHz stereo s16le.
const PCM_CHUNK: usize = 3840;

pub struct Capture {
    pub codec: u8,
    pub rx: mpsc::Receiver<Vec<u8>>,
    child: Child,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

/// ffmpeg can record from pulse (and encode Opus).
fn ffmpeg_caps() -> (bool, bool) {
    if !which("ffmpeg") {
        return (false, false);
    }
    let out = |what: &str| {
        Command::new("ffmpeg")
            .args(["-hide_banner", what])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    let pulse = out("-devices")
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some("pulse"));
    let opus = out("-encoders").contains("libopus");
    (pulse, pulse && opus)
}

/// Where the user's sound server listens: their runtime directory, also when this process
/// came in through SSH without one.
fn runtime_dir() -> Option<std::ffi::OsString> {
    std::env::var_os("XDG_RUNTIME_DIR").or_else(|| {
        let d = format!("/run/user/{}", unsafe { libc::geteuid() });
        std::path::Path::new(&d).is_dir().then(|| d.into())
    })
}

/// Records `source` (`@DEFAULT_MONITOR@`: what the machine plays): Opus if `opus` and it
/// can, else PCM. `server`: a sound server of the session's own.
pub fn start(opus: bool, source: &str, server: Option<&str>) -> Result<Capture> {
    let (ff_pulse, ff_opus) = ffmpeg_caps();
    let (codec, mut cmd) = if opus && ff_opus {
        let mut c = Command::new("ffmpeg");
        c.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "pulse",
            "-fragment_size",
            "3840",
            "-i",
            source,
            "-ac",
            "2",
            "-ar",
            "48000",
            "-c:a",
            "libopus",
            "-b:a",
            "96k",
            "-application",
            "audio",
            "-frame_duration",
            "20",
            "-page_duration",
            "20000",
            "-flush_packets",
            "1",
            "-f",
            "ogg",
            "-",
        ]);
        (OPUS, c)
    } else if which("parec") {
        let mut c = Command::new("parec");
        c.args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=20",
            "-d",
            source,
        ]);
        (PCM, c)
    } else if ff_pulse {
        let mut c = Command::new("ffmpeg");
        c.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "pulse",
            "-fragment_size",
            "3840",
            "-i",
            source,
            "-ac",
            "2",
            "-ar",
            "48000",
            "-f",
            "s16le",
            "-",
        ]);
        (PCM, c)
    } else {
        bail!("no sound: this machine needs ffmpeg or parec (pulseaudio-utils) for it");
    };
    if let Some(d) = runtime_dir() {
        cmd.env("XDG_RUNTIME_DIR", d);
    }
    if let Some(s) = server {
        cmd.env("PULSE_SERVER", s);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut out = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
    std::thread::spawn(move || {
        if codec == OPUS {
            let mut ogg = Ogg::default();
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                let n = match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                // A full queue (the session busy) drops sound rather than delaying it.
                for p in ogg.push(&buf[..n]).into_iter().filter(|p| !p.is_empty()) {
                    if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(p) {
                        return;
                    }
                }
            }
        } else {
            let mut buf = vec![0u8; PCM_CHUNK];
            while out.read_exact(&mut buf).is_ok() {
                if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(buf.clone()) {
                    return;
                }
            }
        }
    });
    Ok(Capture { codec, rx, child })
}

/// A session's own speaker and microphone: a null sink whose monitor goes to the browser,
/// and a null sink the browser's microphone plays into, whose monitor the session's programs
/// see as a microphone (a remapped source: a real input, not a monitor).
pub struct Devices {
    /// PULSE_SERVER of a sound server started for the session (None: the user's own).
    pub server: Option<String>,
    pub speaker: String,
    mic_sink: String,
    pub mic: String,
    modules: Vec<String>,
    daemon: Option<Child>,
}

impl Devices {
    /// For the session's programs.
    pub fn environment(&self) -> Vec<(String, String)> {
        let mut v = vec![
            ("PULSE_SINK".to_string(), self.speaker.clone()),
            ("PULSE_SOURCE".to_string(), self.mic.clone()),
        ];
        if let Some(s) = &self.server {
            v.push(("PULSE_SERVER".into(), s.clone()));
        }
        v
    }

    /// What the speaker plays, for `start`.
    pub fn monitor(&self) -> String {
        format!("{}.monitor", self.speaker)
    }

    fn pactl(&self) -> Command {
        pactl(self.server.as_deref())
    }

    /// Plays PCM s16le 48 kHz mono into the microphone.
    pub fn mic_player(&self) -> Result<MicPlayer> {
        let mut cmd = if which("pacat") {
            let mut c = Command::new("pacat");
            c.args([
                "--playback",
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=1",
                "--latency-msec=60",
                "-d",
                &self.mic_sink,
            ]);
            c
        } else if ffmpeg_caps().0 {
            let mut c = Command::new("ffmpeg");
            c.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "s16le",
                "-ar",
                "48000",
                "-ac",
                "1",
                "-i",
                "-",
            ])
            .args(["-f", "pulse", "-device", &self.mic_sink, "meshvpn microphone"]);
            c
        } else {
            bail!("no microphone: this machine needs pacat (pulseaudio-utils) or ffmpeg for it");
        };
        if let Some(d) = runtime_dir() {
            cmd.env("XDG_RUNTIME_DIR", d);
        }
        if let Some(s) = &self.server {
            cmd.env("PULSE_SERVER", s);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped");
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
        std::thread::spawn(move || {
            use std::io::Write;
            while let Ok(b) = rx.recv() {
                if stdin.write_all(&b).is_err() {
                    break;
                }
            }
        });
        Ok(MicPlayer { tx, child })
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        for m in self.modules.iter().rev() {
            let _ = self.pactl().args(["unload-module", m]).status();
        }
        if let Some(d) = &mut self.daemon {
            let _ = d.kill();
            let _ = d.wait();
        }
    }
}

/// The browser's microphone into the session's.
pub struct MicPlayer {
    tx: mpsc::SyncSender<Vec<u8>>,
    child: Child,
}

impl MicPlayer {
    /// False: the player ended.
    pub fn play(&self, pcm: &[u8]) -> bool {
        // A full queue (the player stuck) drops sound rather than holding up the session.
        !matches!(self.tx.try_send(pcm.to_vec()), Err(mpsc::TrySendError::Disconnected(_)))
    }
}

impl Drop for MicPlayer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn pactl(server: Option<&str>) -> Command {
    let mut c = Command::new("pactl");
    if let Some(d) = runtime_dir() {
        c.env("XDG_RUNTIME_DIR", d);
    }
    if let Some(s) = server {
        c.env("PULSE_SERVER", s);
    }
    c.stdin(Stdio::null()).stderr(Stdio::null());
    c
}

fn server_answers(server: Option<&str>) -> bool {
    pactl(server)
        .arg("info")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The session's speaker and microphone (`name`: tells this session's apart, e.g. the
/// display). None, with the reason, where there is no sound server and none can be started.
pub fn devices(dir: &std::path::Path, name: &str) -> std::result::Result<Devices, String> {
    if !which("pactl") {
        return Err("no pactl (pulseaudio-utils)".into());
    }
    let (server, daemon) = if server_answers(None) {
        (None, None)
    } else if which("pulseaudio") {
        // A sound server for this session alone (containers have none).
        let sock = dir.join("pulse.sock");
        let _ = std::fs::remove_file(&sock);
        let state = dir.join("pulse");
        let _ = std::fs::create_dir_all(&state);
        let child = Command::new("pulseaudio")
            .args([
                "-n",
                "--daemonize=no",
                "--exit-idle-time=-1",
                "--use-pid-file=no",
                "--disallow-exit",
            ])
            .arg(format!(
                "--load=module-native-protocol-unix socket={} auth-anonymous=1",
                sock.display()
            ))
            .arg("--load=module-always-sink")
            .env("PULSE_RUNTIME_PATH", &state)
            .env("PULSE_STATE_PATH", &state)
            .env("HOME", &state)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("pulseaudio: {e}"))?;
        let server = format!("unix:{}", sock.display());
        let mut d = Some(child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !server_answers(Some(&server)) {
            if std::time::Instant::now() > deadline || d.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(Some(_)))) {
                if let Some(mut c) = d.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                return Err("pulseaudio did not start".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        (Some(server), d)
    } else {
        return Err("no sound server running and no pulseaudio to start one".into());
    };
    let mut dev = Devices {
        server,
        speaker: format!("meshvpn_speaker_{name}"),
        mic_sink: format!("meshvpn_mic_sink_{name}"),
        mic: format!("meshvpn_mic_{name}"),
        modules: vec![],
        daemon,
    };
    // Left over from a session of the same name that ended without cleaning up.
    if let Ok(o) = dev.pactl().args(["list", "short", "modules"]).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let mine = [&dev.speaker, &dev.mic_sink, &dev.mic]
                .iter()
                .any(|n| line.contains(&format!("_name={n} ")) || line.ends_with(&format!("_name={n}")));
            if mine && let Some(id) = line.split_whitespace().next() {
                let _ = dev.pactl().args(["unload-module", id]).status();
            }
        }
    }
    let load = |dev: &Devices, args: &[String]| -> std::result::Result<String, String> {
        let o = dev
            .pactl()
            .arg("load-module")
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if o.status.success() && !id.is_empty() {
            Ok(id)
        } else {
            Err(format!("pactl load-module {}: failed", args.join(" ")))
        }
    };
    let specs = [
        vec![
            "module-null-sink".to_string(),
            format!("sink_name={}", dev.speaker),
            "rate=48000".into(),
            "sink_properties=device.description=meshvpn-desktop-speaker".into(),
        ],
        vec![
            "module-null-sink".to_string(),
            format!("sink_name={}", dev.mic_sink),
            "rate=48000".into(),
            "channels=1".into(),
            "sink_properties=device.description=meshvpn-microphone-in".into(),
        ],
        vec![
            "module-remap-source".to_string(),
            format!("master={}.monitor", dev.mic_sink),
            format!("source_name={}", dev.mic),
            "source_properties=device.description=meshvpn-desktop-microphone".into(),
        ],
    ];
    for spec in &specs {
        let id = load(&dev, spec)?;
        dev.modules.push(id);
    }
    if dev.server.is_some() {
        // Ours alone: these are the defaults too (programs that ignore PULSE_SINK).
        let _ = dev.pactl().args(["set-default-sink", &dev.speaker]).status();
        let _ = dev.pactl().args(["set-default-source", &dev.mic]).status();
    }
    Ok(dev)
}

/// The packets of an Ogg stream, without the two Opus header packets.
#[derive(Default)]
struct Ogg {
    buf: Vec<u8>,
    packet: Vec<u8>,
    seen: usize,
}

impl Ogg {
    fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut out = vec![];
        loop {
            if self.buf.len() < 27 {
                break;
            }
            if &self.buf[..4] != b"OggS" {
                // Lost the page boundary: find the next one.
                match self.buf.windows(4).skip(1).position(|w| w == b"OggS") {
                    Some(i) => {
                        self.buf.drain(..i + 1);
                        self.packet.clear();
                        continue;
                    }
                    None => {
                        let keep = self.buf.len().saturating_sub(3);
                        self.buf.drain(..keep);
                        break;
                    }
                }
            }
            let segs = self.buf[26] as usize;
            if self.buf.len() < 27 + segs {
                break;
            }
            let table = &self.buf[27..27 + segs];
            let body: usize = table.iter().map(|&l| l as usize).sum();
            if self.buf.len() < 27 + segs + body {
                break;
            }
            let lens: Vec<u8> = table.to_vec();
            let mut at = 27 + segs;
            for l in lens {
                self.packet.extend_from_slice(&self.buf[at..at + l as usize]);
                at += l as usize;
                if l < 255 {
                    let p = std::mem::take(&mut self.packet);
                    self.seen += 1;
                    // OpusHead and OpusTags.
                    if self.seen > 2 {
                        out.push(p);
                    }
                }
            }
            self.buf.drain(..at);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(packets: &[&[u8]]) -> Vec<u8> {
        let mut table = vec![];
        let mut body = vec![];
        for p in packets {
            let mut n = p.len();
            while n >= 255 {
                table.push(255u8);
                n -= 255;
            }
            table.push(n as u8);
            body.extend_from_slice(p);
        }
        let mut pg = b"OggS".to_vec();
        pg.extend_from_slice(&[0u8; 22]);
        pg.push(table.len() as u8);
        pg.extend(table);
        pg.extend(body);
        pg
    }

    #[test]
    fn ogg_packets() {
        let big = vec![7u8; 600];
        let mut stream = page(&[b"OpusHead....", b"OpusTags"]);
        stream.extend(page(&[b"one", &big, b""]));
        stream.extend(page(&[b"two"]));
        let mut ogg = Ogg::default();
        let mut got = vec![];
        // In small pieces, as a pipe delivers it.
        for c in stream.chunks(5) {
            got.extend(ogg.push(c));
        }
        assert_eq!(got, vec![b"one".to_vec(), big, vec![], b"two".to_vec()]);
        // Garbage before a page is skipped.
        let mut ogg = Ogg {
            seen: 2,
            ..Default::default()
        };
        let mut s = b"xxOg".to_vec();
        s.extend(page(&[b"three"]));
        assert_eq!(ogg.push(&s), vec![b"three".to_vec()]);
    }
}
