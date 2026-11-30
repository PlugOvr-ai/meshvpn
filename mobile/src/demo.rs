//! Does what the iOS extension does, without iOS: joins, starts meshvpn with packets going
//! through the app interface (no TUN device, no root), looks a mesh name up through the
//! tunnel's DNS and pings it.
//!
//!     meshvpn-mobile-demo DIR [--join INVITE] [--name NAME] --ping NAME.mesh [--timeout SECS]
//!
//! Exit code 0 when the ping got an answer.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = data
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn ipv4(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, payload: &[u8]) -> Vec<u8> {
    let total = 20 + payload.len();
    let mut p = vec![0x45, 0];
    p.extend_from_slice(&(total as u16).to_be_bytes());
    p.extend_from_slice(&[0, 0, 0x40, 0, 64, proto, 0, 0]);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    let sum = checksum(&p);
    p[10..12].copy_from_slice(&sum.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

fn dns_query(name: &str) -> Vec<u8> {
    let mut q = vec![0x4d, 0x56, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for l in name.trim_end_matches('.').split('.') {
        q.push(l.len() as u8);
        q.extend_from_slice(l.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    let mut udp = vec![0x14, 0xe9, 0, 53];
    udp.extend_from_slice(&((8 + q.len()) as u16).to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(&q);
    udp
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(dir) = args.get(1).map(PathBuf::from) else {
        eprintln!("usage: meshvpn-mobile-demo DIR [--join INVITE] [--name NAME] --ping NAME.mesh");
        std::process::exit(2);
    };
    if let Some(invite) = arg(&args, "--join") {
        let name = arg(&args, "--name").unwrap_or_else(|| "phone".into());
        match meshvpn::mobile::join(&dir, &invite, &name) {
            Ok(net) => println!("joined network {net} as {name}"),
            Err(e) => {
                eprintln!("join: {e:#}");
                std::process::exit(1);
            }
        }
    }
    let timeout = Duration::from_secs(arg(&args, "--timeout").and_then(|t| t.parse().ok()).unwrap_or(90));
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let tx = Mutex::new(tx);
    let sink: meshvpn::mobile::AppSink = Arc::new(move |p: &[u8]| {
        let _ = tx.lock().unwrap().send(p.to_vec());
    });
    if let Err(e) = meshvpn::mobile::start(&dir, sink) {
        eprintln!("start: {e:#}");
        std::process::exit(1);
    }
    let settings: serde_json::Value = serde_json::from_str(&meshvpn::mobile::tunnel_settings().unwrap()).unwrap();
    println!("tunnel: {settings}");
    let me: Ipv4Addr = settings["ipv4"].as_str().unwrap().parse().unwrap();
    let dns: Ipv4Addr = settings["dns"].as_str().unwrap().parse().unwrap();
    let Some(target) = arg(&args, "--ping") else {
        println!("running - Ctrl+C ends it");
        loop {
            std::thread::sleep(Duration::from_secs(30));
            let v: serde_json::Value = meshvpn::mobile::status_json()
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let peers = v["peers"].as_array().cloned().unwrap_or_default();
            let online = peers.iter().filter(|p| p["online"] == true).count();
            println!("STATUS online {online}/{}", peers.len());
        }
    };
    let start = Instant::now();
    let mut code = 1;
    // The name, through the tunnel's DNS (retried: the node may not know it yet).
    let mut ip = None;
    while ip.is_none() && start.elapsed() < timeout {
        meshvpn::mobile::packet_in(&ipv4(me, dns, 17, &dns_query(&target)));
        while let Ok(p) = rx.recv_timeout(Duration::from_millis(500)) {
            // Our answer: from the DNS address, UDP, an A record at the end.
            if p.len() > 40 && p[9] == 17 && p[12..16] == dns.octets() && p[31] & 0x0f == 0 && p[35] == 1 {
                ip = Some(Ipv4Addr::new(
                    p[p.len() - 4],
                    p[p.len() - 3],
                    p[p.len() - 2],
                    p[p.len() - 1],
                ));
                break;
            }
        }
    }
    match ip {
        None => println!("{target}: not found through the tunnel's DNS"),
        Some(ip) => {
            println!("{target} is {ip} (tunnel DNS)");
            let mut seq: u16 = 0;
            'ping: while start.elapsed() < timeout {
                seq += 1;
                let mut icmp = vec![8, 0, 0, 0, 0x6d, 0x76];
                icmp.extend_from_slice(&seq.to_be_bytes());
                icmp.extend_from_slice(b"meshvpn-mobile-demo");
                let sum = checksum(&icmp);
                icmp[2..4].copy_from_slice(&sum.to_be_bytes());
                let sent = Instant::now();
                meshvpn::mobile::packet_in(&ipv4(me, ip, 1, &icmp));
                while sent.elapsed() < Duration::from_secs(1) {
                    let Ok(p) = rx.recv_timeout(Duration::from_millis(200)) else {
                        continue;
                    };
                    let ihl = usize::from(p[0] & 0x0f) * 4;
                    if p.len() >= ihl + 8
                        && p[9] == 1
                        && p[12..16] == ip.octets()
                        && p[ihl] == 0
                        && p[ihl + 6..ihl + 8] == seq.to_be_bytes()
                    {
                        println!(
                            "reply from {ip}: seq {seq}, {:.1} ms",
                            sent.elapsed().as_secs_f64() * 1000.0
                        );
                        code = 0;
                        break 'ping;
                    }
                }
            }
            if code != 0 {
                println!("no reply from {ip}");
            }
        }
    }
    if let Ok(s) = meshvpn::mobile::status_json() {
        let v: serde_json::Value = serde_json::from_str(&s).unwrap_or_default();
        for p in v["peers"].as_array().into_iter().flatten() {
            println!(
                "  {:<20} {:<8} {}",
                p["name"].as_str().unwrap_or(""),
                if p["online"] == true { "online" } else { "offline" },
                p["path"].as_str().unwrap_or("")
            );
        }
    }
    meshvpn::mobile::stop();
    std::process::exit(code);
}
