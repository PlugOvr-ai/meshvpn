//! Sound of a shared screen (`--screen`) for the browser: what the machine plays (the default
//! output's monitor, PulseAudio or PipeWire's pulse server), as Opus packets through the system's
//! ffmpeg, or as plain PCM (ffmpeg without libopus, or only `parec` there). The browser plays
//! them as they come (WebCodecs' AudioDecoder for Opus).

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

/// Records the machine's sound: Opus if `opus` and it can, else PCM.
pub fn start(opus: bool) -> Result<Capture> {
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
            "@DEFAULT_MONITOR@",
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
            "@DEFAULT_MONITOR@",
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
            "@DEFAULT_MONITOR@",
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
