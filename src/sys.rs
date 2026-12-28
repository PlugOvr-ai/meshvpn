//! What differs between the operating systems meshvpn runs on.

/// In a `pre_exec` hook: the child gets SIGTERM when meshvpn dies, however it dies (Linux; other
/// systems have no such thing - there children are stopped explicitly).
#[cfg(unix)]
pub fn die_with_parent() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
}

/// This machine's host name.
#[cfg(unix)]
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).into_owned();
    // macOS: "MacBook-Pro.local"
    name.strip_suffix(".local").map(str::to_string).unwrap_or(name)
}

/// Running processes with their arguments.
#[cfg(target_os = "linux")]
pub fn processes() -> Vec<(i32, Vec<String>)> {
    let mut out = vec![];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|p| p.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let args = raw
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        out.push((pid, args));
    }
    out
}

/// Running processes with their arguments (split at spaces: good enough to find meshvpn's).
#[cfg(all(unix, not(target_os = "linux")))]
pub fn processes() -> Vec<(i32, Vec<String>)> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output()
    else {
        return vec![];
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            Some((pid, it.map(str::to_string).collect()))
        })
        .collect()
}

/// Is process `pid` still there?
#[cfg(unix)]
pub fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// The kernel release (`uname -r`).
#[cfg(unix)]
pub fn kernel_release() -> String {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return String::new();
    }
    let r: Vec<u8> = u.release.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
    String::from_utf8_lossy(&r).into_owned()
}

/// The 1-minute load average.
#[cfg(unix)]
pub fn load1() -> f32 {
    let mut l = [0f64; 3];
    if unsafe { libc::getloadavg(l.as_mut_ptr(), 3) } < 1 {
        return 0.0;
    }
    l[0] as f32
}

/// A string or number from sysctl (macOS).
#[cfg(target_os = "macos")]
pub fn sysctl(name: &str) -> Option<Vec<u8>> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut len = 0usize;
    unsafe {
        if libc::sysctlbyname(cname.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        if libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }
}

#[cfg(target_os = "macos")]
pub fn sysctl_string(name: &str) -> String {
    sysctl(name)
        .map(|b| String::from_utf8_lossy(b.split(|c| *c == 0).next().unwrap_or(&[])).into_owned())
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
pub fn sysctl_u64(name: &str) -> u64 {
    match sysctl(name) {
        Some(b) if b.len() == 8 => u64::from_ne_bytes(b[..8].try_into().unwrap()),
        Some(b) if b.len() == 4 => u32::from_ne_bytes(b[..4].try_into().unwrap()) as u64,
        _ => 0,
    }
}

/// Root (Unix) or an elevated administrator (Windows).
/// This process's user id (0 on Windows).
pub fn uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getuid() }
    }
    #[cfg(windows)]
    {
        0
    }
}

pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(windows)]
    {
        win::elevated()
    }
}

/// The account this process runs as; its number if it has no name (containers often run so).
pub fn user_name() -> Option<String> {
    #[cfg(unix)]
    {
        let me = unsafe { libc::geteuid() };
        Some(user_name_of(me).unwrap_or_else(|| me.to_string()))
    }
    #[cfg(windows)]
    {
        std::env::var("USERNAME").ok().filter(|u| !u.is_empty())
    }
}

/// Unix permission bits; nothing on Windows (files inherit the folder's access list).
#[cfg_attr(windows, allow(unused_variables))]
pub fn set_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        Ok(())
    }
}

/// Windows: a system folder a user made before meshvpn was installed: whatever is in it isn't
/// ours. Kept aside, not deleted.
#[cfg(windows)]
pub fn set_aside_planted(dir: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    if win::file_of_admins(dir) == Some(false) {
        let aside = dir.with_file_name(format!("meshvpn.not-ours-{:x}", rand::random::<u32>()));
        std::fs::rename(dir, &aside).with_context(|| format!("moving {} aside", dir.display()))?;
        std::fs::create_dir(dir)?;
        eprintln!("{} was another user's - moved to {}", dir.display(), aside.display());
    }
    Ok(())
}

/// Windows: `dir` and everything in it belong to the administrators, and only they and SYSTEM
/// may open it. C:\\ProgramData is readable by all users and lets them create folders, so a
/// folder made there (or planted before meshvpn was installed) would otherwise expose the
/// node's keys, or be the planter's to change.
#[cfg(windows)]
pub fn secure_system_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Well-known SIDs, so it works in every language: SYSTEM and BUILTIN\Administrators.
    const SYSTEM: &str = "*S-1-5-18";
    const ADMINS: &str = "*S-1-5-32-544";
    let run = |args: &[&str]| -> anyhow::Result<()> {
        let out = std::process::Command::new("icacls")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("running icacls")?;
        if !out.status.success() {
            anyhow::bail!(
                "icacls {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stdout).trim()
            );
        }
        Ok(())
    };
    set_aside_planted(dir)?;
    let d = dir.to_string_lossy().into_owned();
    // The owner may always change the access list: first take that away from whoever made it.
    run(&[&d, "/setowner", ADMINS, "/T", "/C", "/Q"])?;
    // Then a new list for the folder: no inherited entries, nothing explicit but these two.
    run(&[&d, "/reset", "/Q"])?;
    run(&[
        &d,
        "/inheritance:r",
        "/grant:r",
        &format!("{SYSTEM}:(OI)(CI)F"),
        &format!("{ADMINS}:(OI)(CI)F"),
        "/Q",
    ])?;
    // Users' default entries, should any be explicit.
    let _ = run(&[
        &d,
        "/remove:g",
        "*S-1-5-32-545",
        "*S-1-5-11",
        "*S-1-1-0",
        "*S-1-3-0",
        "/Q",
    ]);
    // Everything inside: only what the folder passes down.
    let inner = dir.join("*").to_string_lossy().into_owned();
    if std::fs::read_dir(dir).is_ok_and(|mut r| r.next().is_some()) {
        run(&[&inner, "/reset", "/T", "/C", "/Q"])?;
    }
    Ok(())
}

/// Creates new files readable by the owner only (Unix).
#[cfg_attr(windows, allow(unused_variables))]
pub fn private(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Asks process `pid` to stop (SIGTERM; Windows: ends it).
pub fn terminate(pid: i32) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid, libc::SIGTERM) == 0
    }
    #[cfg(windows)]
    {
        win::end_process(pid as u32)
    }
}

/// Ends process `pid` (SIGKILL).
pub fn kill(pid: i32) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid, libc::SIGKILL) == 0
    }
    #[cfg(windows)]
    {
        win::end_process(pid as u32)
    }
}

#[cfg(windows)]
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default().to_lowercase()
}

/// Windows: meshvpn daemons run as a scheduled task and are managed through it.
#[cfg(windows)]
pub fn processes() -> Vec<(i32, Vec<String>)> {
    vec![]
}

#[cfg(windows)]
pub fn alive(pid: i32) -> bool {
    win::running(pid as u32)
}

#[cfg(windows)]
pub fn kernel_release() -> String {
    // "Microsoft Windows [Version 10.0.22631.4317]"
    std::process::Command::new("cmd")
        .args(["/c", "ver"])
        .output()
        .ok()
        .and_then(|o| {
            let t = String::from_utf8_lossy(&o.stdout).into_owned();
            let v = t.split("Version ").nth(1)?;
            Some(v.trim().trim_end_matches(']').to_string())
        })
        .unwrap_or_default()
}

#[cfg(windows)]
pub fn load1() -> f32 {
    0.0
}

#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_BUFFER_OVERFLOW, HANDLE, LocalFree, STILL_ACTIVE};
    use windows_sys::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACL, GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE, TerminateProcess,
    };

    /// Temporary ("privacy") global IPv6 addresses that are still preferred: those whose
    /// interface identifier Windows made up at random (SuffixOrigin Random), not the stable one.
    pub fn temporary_ipv6() -> Vec<std::net::Ipv6Addr> {
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
            IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_UNICAST_ADDRESS_LH,
        };
        use windows_sys::Win32::Networking::WinSock::{
            AF_INET6, IpDadStatePreferred, IpSuffixOriginRandom, SOCKADDR_IN6,
        };
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        // The size it needs can grow between two calls (an adapter coming up): a few tries.
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64> = vec![];
        let mut ok = false;
        for _ in 0..3 {
            // u64s: the structures need 8-byte alignment.
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let r = unsafe {
                GetAdaptersAddresses(
                    AF_INET6 as u32,
                    flags,
                    std::ptr::null(),
                    buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                    &mut size,
                )
            };
            if r == 0 {
                ok = true;
                break;
            }
            if r != ERROR_BUFFER_OVERFLOW {
                return vec![];
            }
        }
        if !ok {
            return vec![];
        }
        let mut out = vec![];
        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = unsafe { &*adapter };
            let mut uni: *const IP_ADAPTER_UNICAST_ADDRESS_LH = a.FirstUnicastAddress;
            while !uni.is_null() {
                let u = unsafe { &*uni };
                let sa = u.Address.lpSockaddr;
                if !sa.is_null()
                    && unsafe { (*sa).sa_family } == AF_INET6
                    && u.SuffixOrigin == IpSuffixOriginRandom
                    && u.DadState == IpDadStatePreferred
                {
                    let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                    let ip = std::net::Ipv6Addr::from(unsafe { sin6.sin6_addr.u.Byte });
                    if super::global_unicast6(&ip) && !out.contains(&ip) {
                        out.push(ip);
                    }
                }
                uni = u.Next;
            }
            adapter = a.Next;
        }
        out
    }

    pub fn token_elevated(process: HANDLE) -> bool {
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                &mut e as *mut _ as *mut _,
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            );
            CloseHandle(token);
            ok != 0 && e.TokenIsElevated != 0
        }
    }

    pub fn elevated() -> bool {
        token_elevated(unsafe { GetCurrentProcess() })
    }

    /// Does the object belong to SYSTEM or the administrators? (What an elevated process makes
    /// is the administrators'.) None: can't tell.
    fn of_admins(ask: impl FnOnce(*mut PSID, *mut PSECURITY_DESCRIPTOR) -> u32) -> Option<bool> {
        let (mut owner, mut sd): (PSID, PSECURITY_DESCRIPTOR) = (std::ptr::null_mut(), std::ptr::null_mut());
        if ask(&mut owner, &mut sd) != 0 || owner.is_null() {
            return None;
        }
        // SAFETY: `owner` points into `sd`, which is freed after.
        unsafe {
            let yes = IsWellKnownSid(owner, WinLocalSystemSid) != 0
                || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0;
            LocalFree(sd as _);
            Some(yes)
        }
    }

    pub fn pipe_of_admins(h: std::os::windows::io::RawHandle) -> bool {
        let null = std::ptr::null_mut::<*mut ACL>;
        of_admins(|owner, sd| unsafe {
            GetSecurityInfo(
                h as _,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                owner,
                std::ptr::null_mut(),
                null(),
                null(),
                sd,
            )
        }) == Some(true)
    }

    pub fn file_of_admins(path: &std::path::Path) -> Option<bool> {
        use std::os::windows::ffi::OsStrExt;
        let null = std::ptr::null_mut::<*mut ACL>;
        let p: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        of_admins(|owner, sd| unsafe {
            GetNamedSecurityInfoW(
                p.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                owner,
                std::ptr::null_mut(),
                null(),
                null(),
                sd,
            )
        })
    }

    /// Process `pid` runs elevated (an administrator's).
    pub fn pid_elevated(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let e = token_elevated(h);
            CloseHandle(h);
            e
        }
    }

    pub fn end_process(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = TerminateProcess(h, 1) != 0;
            CloseHandle(h);
            ok
        }
    }

    pub fn running(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == STILL_ACTIVE as u32
        }
    }
}

#[cfg(windows)]
pub use win::{pid_elevated, pipe_of_admins};

/// IPv4 addresses of this machine's interfaces: (interface, address, prefix length).
#[cfg(unix)]
pub fn ipv4_interfaces() -> Vec<(String, std::net::Ipv4Addr, u8)> {
    let mut out = vec![];
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
        return out;
    }
    let mut cur = addrs;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null()
            || ifa.ifa_netmask.is_null()
            || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET
        {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let ip = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let nm = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
        let ip = std::net::Ipv4Addr::from(u32::from_be(ip.sin_addr.s_addr));
        let prefix = u32::from_be(nm.sin_addr.s_addr).count_ones() as u8;
        out.push((name, ip, prefix));
    }
    unsafe { libc::freeifaddrs(addrs) };
    out
}

/// Running in WSL (Linux inside Windows).
#[cfg(target_os = "linux")]
pub fn wsl() -> bool {
    std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || std::fs::read_to_string("/proc/version").is_ok_and(|v| v.to_lowercase().contains("microsoft"))
}

/// Running in WSL2 with its default NAT networking (not mirrored): the interface of the default
/// route is Hyper-V's virtual one (MAC 00:15:5d:..). In mirrored mode it has the real adapter's.
#[cfg(target_os = "linux")]
pub fn wsl_nat() -> bool {
    if !wsl() {
        return false;
    }
    let Ok(routes) = std::fs::read_to_string("/proc/net/route") else {
        return false;
    };
    routes
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 2 && f[1] == "00000000").then(|| f[0].to_string())
        })
        .next()
        .and_then(|iface| std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok())
        .is_some_and(|mac| mac.trim().to_lowercase().starts_with("00:15:5d"))
}

#[cfg(not(target_os = "linux"))]
pub fn wsl_nat() -> bool {
    false
}

#[cfg(windows)]
pub fn ipv4_interfaces() -> Vec<(String, std::net::Ipv4Addr, u8)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => Some((i.name, a.ip, u32::from(a.netmask).count_ones() as u8)),
            _ => None,
        })
        .collect()
}

/// Runs `cmd` independent of the terminal (and console window) that started it.
pub fn detach(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// People's accounts on this machine (and root): (name, home directory).
#[cfg(target_os = "linux")]
pub fn login_users() -> Vec<(String, std::path::PathBuf)> {
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let mut out: Vec<(String, std::path::PathBuf)> = passwd
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(':').collect();
            let uid: u32 = f.get(2)?.parse().ok()?;
            let home = f.get(5)?;
            (uid == 0 || person_uid(uid)).then(|| (f[0].to_string(), home.into()))
        })
        .collect();
    // This process's own account, also where it isn't in /etc/passwd (LDAP, SSSD).
    if let (Some(me), Some(home)) = (user_name(), std::env::var_os("HOME"))
        && !out.iter().any(|(n, _)| *n == me)
        && person_uid(unsafe { libc::geteuid() })
    {
        out.push((me, home.into()));
    }
    out
}

/// An account of a person: from 1000, without nobody (65534) and the "no account" numbers at
/// the top. Large numbers are people too (LDAP, SSSD and clusters hand out uids in the millions).
#[cfg(target_os = "linux")]
pub fn person_uid(uid: u32) -> bool {
    uid >= 1000 && !matches!(uid, 65534 | 65535 | 4294967294 | 4294967295)
}

/// macOS keeps accounts in Directory Services, not /etc/passwd; people's homes are in /Users
/// (uids from 501).
#[cfg(target_os = "macos")]
pub fn login_users() -> Vec<(String, std::path::PathBuf)> {
    let mut out = vec![("root".to_string(), std::path::PathBuf::from("/var/root"))];
    for e in std::fs::read_dir("/Users").into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(cname) = std::ffi::CString::new(name.clone()) else {
            continue;
        };
        // SAFETY: getpwnam_r with buffers of the given sizes (getpwnam's answer is shared by all
        // threads); the results are checked.
        let home = unsafe {
            let mut pw: libc::passwd = std::mem::zeroed();
            let mut buf = vec![0 as libc::c_char; 16 * 1024];
            let mut found: *mut libc::passwd = std::ptr::null_mut();
            let r = libc::getpwnam_r(cname.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found);
            if r != 0 || found.is_null() || pw.pw_uid < 500 {
                continue;
            }
            std::ffi::CStr::from_ptr(pw.pw_dir).to_string_lossy().into_owned()
        };
        out.push((name, home.into()));
    }
    out
}

/// iOS: no login accounts (an app's sandbox).
#[cfg(target_os = "ios")]
pub fn login_users() -> Vec<(String, std::path::PathBuf)> {
    vec![]
}

/// Windows: the profiles in C:\\Users (names in lower case, as on the other systems).
#[cfg(windows)]
pub fn login_users() -> Vec<(String, std::path::PathBuf)> {
    let base = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into()) + "\\Users";
    std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join(".ssh").is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_lowercase(), e.path()))
        .collect()
}

/// Global IPv6 addresses of this machine (2000::/3: not link-local, not ULA).
pub fn global_ipv6() -> Vec<std::net::Ipv6Addr> {
    let global = |ip: &std::net::Ipv6Addr| ip.segments()[0] & 0xe000 == 0x2000;
    #[cfg(unix)]
    {
        let mut out = vec![];
        let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
            return out;
        }
        let mut cur = addrs;
        while !cur.is_null() {
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET6 {
                continue;
            }
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            if global(&ip) && !out.contains(&ip) {
                out.push(ip);
            }
        }
        unsafe { libc::freeifaddrs(addrs) };
        out
    }
    #[cfg(windows)]
    {
        if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V6(a) if global(&a.ip) => Some(a.ip),
                _ => None,
            })
            .collect()
    }
}

/// Temporary ("privacy", RFC 8981) global IPv6 addresses that are still preferred. They
/// change every day or so, so they don't identify the machine over time: only these go into
/// the rendezvous entry. None where the system has no such addresses (or isn't Linux/macOS).
pub fn temporary_ipv6() -> Vec<std::net::Ipv6Addr> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/net/if_inet6")
            .map(|t| temporary_from_proc(&t))
            .unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("ifconfig")
            .arg("-a")
            .output()
            .map(|o| temporary_from_ifconfig(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    }
    #[cfg(windows)]
    {
        win::temporary_ipv6()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        vec![]
    }
}

fn global_unicast6(ip: &std::net::Ipv6Addr) -> bool {
    ip.segments()[0] & 0xe000 == 0x2000
}

/// /proc/net/if_inet6: address, index, prefix length, scope, flags (IFA_F_*), interface.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn temporary_from_proc(text: &str) -> Vec<std::net::Ipv6Addr> {
    const TEMPORARY: u32 = 0x01;
    const UNUSABLE: u32 = 0x08 | 0x20 | 0x40; // DAD failed, deprecated, tentative
    let mut out = vec![];
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 5 || f[0].len() != 32 {
            continue;
        }
        let (Ok(bits), Ok(scope), Ok(flags)) = (
            u128::from_str_radix(f[0], 16),
            u32::from_str_radix(f[3], 16),
            u32::from_str_radix(f[4], 16),
        ) else {
            continue;
        };
        let ip = std::net::Ipv6Addr::from(bits);
        if scope == 0 && flags & TEMPORARY != 0 && flags & UNUSABLE == 0 && global_unicast6(&ip) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// macOS `ifconfig -a`: `inet6 2a02:...:97a prefixlen 64 autoconf temporary`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn temporary_from_ifconfig(text: &str) -> Vec<std::net::Ipv6Addr> {
    let mut out = vec![];
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.first() != Some(&"inet6")
            || !words.contains(&"temporary")
            || words
                .iter()
                .any(|w| matches!(*w, "deprecated" | "tentative" | "detached" | "duplicated"))
        {
            continue;
        }
        let Some(addr) = words.get(1).map(|a| a.split('%').next().unwrap_or(a)) else {
            continue;
        };
        if let Ok(ip) = addr.parse::<std::net::Ipv6Addr>()
            && global_unicast6(&ip)
            && !out.contains(&ip)
        {
            out.push(ip);
        }
    }
    out
}

/// The name of account `uid`.
#[cfg(unix)]
/// The account name of `uid` (getpwuid_r: safe from several threads at once, getpwuid is not).
#[cfg(unix)]
pub fn user_name_of(uid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    (rc == 0 && !out.is_null()).then(|| {
        unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }
            .to_string_lossy()
            .into_owned()
    })
}

/// Variables the daemon took from root's proxy.env (proxy credentials): not passed on to the
/// sessions of the built-in SSH server.
pub static FROM_PROXY_FILE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
mod temp6_tests {
    use super::*;

    #[test]
    fn temporary_ipv6_addresses() {
        let proc = "fe80000000000000f86edffffe202598 2fd 40 20 80 vethffb442f\n\
                    2a02310038427b0097ed4db8d8a1dd30 02 40 00 00   enp5s0\n\
                    2a02310038427b00cbda5758194181c9 02 40 00 01   enp5s0\n\
                    2a02310038427b001111222233334444 02 40 00 21   enp5s0\n\
                    fddbb39163a90000793232e2a023b220 02 40 00 01   enp5s0\n";
        assert_eq!(
            temporary_from_proc(proc),
            vec![
                "2a02:3100:3842:7b00:cbda:5758:1941:81c9"
                    .parse::<std::net::Ipv6Addr>()
                    .unwrap()
            ],
            "temporary and global only: not the stable one, a deprecated one or a unique local one"
        );
        let ifconfig = "en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\
            \tinet6 fe80::1c68:d4c0:7058:55c8%en0 prefixlen 64 secured scopeid 0xe\n\
            \tinet6 2a02:3035:b1c:74a9:1c68:d4c0:7058:55c8 prefixlen 64 autoconf secured\n\
            \tinet6 2a02:3035:b1c:74a9:f4bf:5079:be21:97a prefixlen 64 autoconf temporary\n\
            \tinet6 2a02:3035:b1c:74a9::99 prefixlen 64 autoconf temporary deprecated\n";
        assert_eq!(
            temporary_from_ifconfig(ifconfig),
            vec![
                "2a02:3035:b1c:74a9:f4bf:5079:be21:97a"
                    .parse::<std::net::Ipv6Addr>()
                    .unwrap()
            ]
        );
    }
}
