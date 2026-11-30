//! The C interface of meshvpn for apps (`include/meshvpn.h`), around `meshvpn::mobile`.
//! Nothing here panics across the boundary: a panic becomes an error string.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::Arc;

/// Called with every IP packet for the system.
pub type PacketCb = extern "C" fn(ctx: *mut c_void, packet: *const u8, len: usize);

struct Callback {
    cb: PacketCb,
    ctx: *mut c_void,
}

// The app's context pointer: the app makes sure it lives while meshvpn runs and that the
// callback may be called from any thread (as packetFlow.writePackets may).
unsafe impl Send for Callback {}
unsafe impl Sync for Callback {}

fn text(p: *const c_char) -> Result<String, String> {
    if p.is_null() {
        return Err("missing argument".into());
    }
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map(str::to_string)
        .map_err(|_| "not UTF-8".into())
}

fn out(s: String) -> *mut c_char {
    CString::new(s.replace('\0', " ")).unwrap_or_default().into_raw()
}

/// NULL on success, else the error (to free with `meshvpn_free`).
fn result(f: impl FnOnce() -> Result<(), String> + std::panic::UnwindSafe) -> *mut c_char {
    match std::panic::catch_unwind(f) {
        Ok(Ok(())) => std::ptr::null_mut(),
        Ok(Err(e)) => out(e),
        Err(_) => out("internal error".into()),
    }
}

/// # Safety
/// The arguments are NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn meshvpn_join(dir: *const c_char, invite: *const c_char, name: *const c_char) -> *mut c_char {
    result(|| {
        let (dir, invite, name) = (text(dir)?, text(invite)?, text(name)?);
        meshvpn::mobile::join(Path::new(&dir), &invite, &name)
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    })
}

/// # Safety
/// `dir` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn meshvpn_joined(dir: *const c_char) -> i32 {
    text(dir).is_ok_and(|d| meshvpn::mobile::joined(Path::new(&d))) as i32
}

/// # Safety
/// `dir` is a NUL-terminated string; `cb` may be called with `ctx` from any thread until
/// `meshvpn_stop` returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn meshvpn_start(dir: *const c_char, cb: PacketCb, ctx: *mut c_void) -> *mut c_char {
    let callback = Callback { cb, ctx };
    let callback = std::panic::AssertUnwindSafe(callback);
    result(move || {
        let dir = text(dir)?;
        let c = Arc::new(callback.0);
        let sink: meshvpn::mobile::AppSink = Arc::new(move |p: &[u8]| (c.cb)(c.ctx, p.as_ptr(), p.len()));
        meshvpn::mobile::start(Path::new(&dir), sink).map_err(|e| format!("{e:#}"))
    })
}

/// # Safety
/// `packet` points to `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn meshvpn_packet_in(packet: *const u8, len: usize) {
    if packet.is_null() || len == 0 {
        return;
    }
    let p = unsafe { std::slice::from_raw_parts(packet, len) };
    let _ = std::panic::catch_unwind(|| meshvpn::mobile::packet_in(p));
}

fn json(f: impl FnOnce() -> Option<String> + std::panic::UnwindSafe) -> *mut c_char {
    match std::panic::catch_unwind(f) {
        Ok(Some(s)) => out(s),
        _ => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn meshvpn_tunnel_settings() -> *mut c_char {
    json(|| meshvpn::mobile::tunnel_settings().ok())
}

#[unsafe(no_mangle)]
pub extern "C" fn meshvpn_status() -> *mut c_char {
    json(|| meshvpn::mobile::status_json().ok())
}

#[unsafe(no_mangle)]
pub extern "C" fn meshvpn_last_error() -> *mut c_char {
    json(meshvpn::mobile::last_error)
}

#[unsafe(no_mangle)]
pub extern "C" fn meshvpn_stop() {
    let _ = std::panic::catch_unwind(meshvpn::mobile::stop);
}

/// # Safety
/// `s` came from this library (or is NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn meshvpn_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}
