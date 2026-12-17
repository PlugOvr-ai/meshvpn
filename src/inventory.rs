//! What this machine has: CPU, memory, disk, GPUs - gossiped so agents can pick nodes.

use std::process::{Command, Stdio};
use std::time::Duration;

use crate::proto::{Gpu, Inventory};

#[cfg(target_os = "linux")]
fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(target_os = "linux")]
fn meminfo_mb(text: &str, key: &str) -> u64 {
    text.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

/// Runs a command with a deadline (a hanging nvidia-smi must not stall the node).
fn run(cmd: &str, args: &[&str]) -> Option<String> {
    run_within(cmd, args, Duration::from_secs(5))
}

/// Commands started by [`run_within`] that haven't been reaped yet.
static RUNNING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The program's output if it succeeded within `limit`. A thread of its own waits for
/// the program, also after the deadline: it is killed then and reaped as soon as it ends, so no
/// zombies are left behind. A program stuck in its driver (a hung GPU) can't even be killed until
/// the driver lets go: while it hangs, the same program isn't started again, so they don't pile up.
fn run_within(cmd: &str, args: &[&str], limit: Duration) -> Option<String> {
    {
        let mut running = RUNNING.lock().unwrap();
        if running.iter().any(|c| c == cmd) {
            return None;
        }
        running.push(cmd.to_string());
    }
    let done = |cmd: &str| RUNNING.lock().unwrap().retain(|c| c != cmd);
    let mut child = match Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            done(cmd);
            return None;
        }
    };
    // Read the output alongside, so a full pipe can't block the program.
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = vec![];
        if let Some(out) = stdout {
            use std::io::Read;
            let _ = out.take(1 << 20).read_to_end(&mut buf);
        }
        buf
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let name = cmd.to_string();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                _ => break None,
            }
        };
        if status.is_some() {
            // Already reaped by try_wait.
            RUNNING.lock().unwrap().retain(|c| c != &name);
            let _ = tx.send(status);
            return;
        }
        let _ = child.kill();
        let _ = tx.send(None);
        // Reaps it; blocks for as long as the kernel keeps it (a hung driver).
        let _ = child.wait();
        RUNNING.lock().unwrap().retain(|c| c != &name);
    });
    let status = rx.recv().ok().flatten()?;
    let out = reader.join().ok()?;
    status.success().then(|| String::from_utf8_lossy(&out).into_owned())
}

fn nvidia() -> (Vec<Gpu>, String, String) {
    let Some(csv) = run(
        "nvidia-smi",
        &[
            "--query-gpu=index,name,memory.total,memory.used,utilization.gpu,driver_version",
            "--format=csv,noheader,nounits",
        ],
    ) else {
        return (vec![], String::new(), String::new());
    };
    let mut gpus = vec![];
    let mut driver = String::new();
    for line in csv.lines() {
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        if f.len() < 6 {
            continue;
        }
        gpus.push(Gpu {
            index: f[0].parse().unwrap_or(0),
            name: clean(f[1]),
            mem_total_mb: f[2].parse().unwrap_or(0),
            mem_used_mb: f[3].parse().unwrap_or(0),
            util_pct: f[4].parse().unwrap_or(0),
        });
        driver = clean(f[5]);
    }
    let cuda = run("nvidia-smi", &[])
        .and_then(|t| {
            t.split("CUDA Version:")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .map(clean)
        })
        .unwrap_or_default();
    gpus.truncate(32);
    (gpus, driver, cuda)
}

/// OS name, CPU model, total and available memory (MB).
#[cfg(target_os = "linux")]
fn platform() -> (String, String, u64, u64) {
    let os = read("/etc/os-release")
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| clean(v.trim_matches('"')))
        .unwrap_or_default();
    let cpuinfo = read("/proc/cpuinfo");
    let cpu_model = cpuinfo
        .lines()
        .find(|l| l.starts_with("model name") || l.starts_with("Model") || l.starts_with("Hardware"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| clean(v))
        .unwrap_or_default();
    let meminfo = read("/proc/meminfo");
    (
        os,
        cpu_model,
        meminfo_mb(&meminfo, "MemTotal:"),
        meminfo_mb(&meminfo, "MemAvailable:"),
    )
}

#[cfg(target_os = "macos")]
fn platform() -> (String, String, u64, u64) {
    use crate::sys::{sysctl_string, sysctl_u64};
    let version = run("sw_vers", &["-productVersion"]).unwrap_or_default();
    let os = clean(&format!("macOS {}", version.trim()));
    let cpu_model = clean(&sysctl_string("machdep.cpu.brand_string"));
    let total = sysctl_u64("hw.memsize") / 1_048_576;
    // Free + inactive + purgeable pages are available, as Activity Monitor counts them.
    let page = sysctl_u64("hw.pagesize").max(4096);
    let vm = run("vm_stat", &[]).unwrap_or_default();
    let pages = |key: &str| -> u64 {
        vm.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.trim_end_matches('.').parse().ok())
            .unwrap_or(0)
    };
    let avail = (pages("Pages free:") + pages("Pages inactive:") + pages("Pages purgeable:")) * page / 1_048_576;
    (os, cpu_model, total, avail.min(total))
}

/// iOS: an app may not run programs; the OS name is enough.
#[cfg(target_os = "ios")]
fn platform() -> (String, String, u64, u64) {
    ("iOS".into(), String::new(), 0, 0)
}

#[cfg(windows)]
fn platform() -> (String, String, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let os = clean(&format!("Windows {}", crate::sys::kernel_release()));
    let cpu_model = clean(&std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default());
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (os, cpu_model, 0, 0);
    }
    (os, cpu_model, m.ullTotalPhys / 1_048_576, m.ullAvailPhys / 1_048_576)
}

/// Size and free space of the system disk in GB.
#[cfg(unix)]
fn disk() -> (u64, u64) {
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c"/".as_ptr(), &mut vfs) } == 0 {
        // The field types differ between 32 and 64 bit platforms.
        #[allow(clippy::useless_conversion)]
        let gb = |blocks| u64::from(blocks) * u64::from(vfs.f_frsize) / 1_000_000_000;
        (gb(vfs.f_blocks), gb(vfs.f_bavail))
    } else {
        (0, 0)
    }
}

#[cfg(windows)]
fn disk() -> (u64, u64) {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let drive: Vec<u16> = format!("{drive}\\\0").encode_utf16().collect();
    let (mut avail, mut total) = (0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(drive.as_ptr(), &mut avail, &mut total, std::ptr::null_mut()) } == 0 {
        return (0, 0);
    }
    (total / 1_000_000_000, avail / 1_000_000_000)
}

/// Collects the inventory (blocking; call from a background thread).
pub fn collect(userspace: bool) -> Inventory {
    let (os, cpu_model, mem_total_mb, mem_avail_mb) = platform();
    let (disk_total_gb, disk_free_gb) = disk();
    let (gpus, gpu_driver, cuda) = nvidia();
    Inventory {
        os,
        arch: std::env::consts::ARCH.into(),
        kernel: clean(&crate::sys::kernel_release()),
        cpu_model,
        cpu_cores: std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1),
        load1: crate::sys::load1(),
        mem_total_mb,
        mem_avail_mb,
        disk_total_gb,
        disk_free_gb,
        gpus,
        gpu_driver,
        cuda,
        userspace,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A program past its deadline is killed and reaped: no zombie stays behind.
    #[test]
    fn deadline_leaves_no_zombie() {
        assert_eq!(run_within("true", &[], Duration::from_secs(5)), Some(String::new()));
        // `sleep` overruns its deadline; find its PID through /proc while it runs.
        let t = std::time::Instant::now();
        assert!(run_within("sleep", &["30"], Duration::from_millis(200)).is_none());
        assert!(t.elapsed() < Duration::from_secs(3));
        let mine = std::process::id().to_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let left: Vec<String> = std::fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
                .filter(|st| {
                    let f: Vec<&str> = st
                        .rsplit_once(") ")
                        .map(|(_, r)| r.split(' ').collect())
                        .unwrap_or_default();
                    st.contains("(sleep)") && f.get(1) == Some(&mine.as_str())
                })
                .collect();
            if left.is_empty() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "not reaped: {left:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// While one call of a program still runs, the next one isn't started.
    #[test]
    fn one_at_a_time() {
        let first = std::thread::spawn(|| run_within("sh", &["-c", "sleep 1; echo x"], Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(200));
        assert!(run_within("sh", &["-c", "echo y"], Duration::from_secs(5)).is_none());
        assert_eq!(first.join().unwrap(), Some("x\n".into()));
        assert_eq!(
            run_within("sh", &["-c", "echo y"], Duration::from_secs(5)),
            Some("y\n".into())
        );
    }
}
