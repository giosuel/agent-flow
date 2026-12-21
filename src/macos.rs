//! What the server reads from the system on a Mac, where Linux has /proc (D-328, the owner,
//! 2026-12-21: AgentFlow fully runs on a Mac, the server included): the peer of a Unix socket,
//! the process table with each process's working folder, the load, memory and CPU time, the
//! machine's name and a user's id and home. Each is the Mac's own interface (libproc, sysctl,
//! mach host statistics, getpeereid), so the callers keep one shape on both systems.
//!
//! A process of another user shows its parent, owner and name, but not its CPU time or memory:
//! a Mac tells those only to the process's own user and root (Linux's /proc tells everyone).

use std::collections::HashMap;
use std::ffi::{CStr, OsStr};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// The uid and pid of the process at the other end of a Unix socket: getpeereid(2) and
/// LOCAL_PEERPID, a Mac's SO_PEERCRED.
pub fn peer(fd: BorrowedFd<'_>) -> std::io::Result<(u32, i32)> {
    let fd = fd.as_raw_fd();
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: both pointers are to live locals of the types getpeereid writes.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: the buffer is a pid_t and `len` says its size.
    let got = unsafe { libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &mut len) };
    if got != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((uid, pid))
}

/// proc_pidinfo(2) of one kind into a zeroed `T`; None when the process is gone or not ours to
/// read.
fn pidinfo<T>(pid: i32, flavor: libc::c_int) -> Option<T> {
    let size = std::mem::size_of::<T>() as libc::c_int;
    // SAFETY: every T used here is a plain C struct, for which all zeroes is a valid value.
    let mut info: T = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer is a T and `size` says its size.
    let n = unsafe { libc::proc_pidinfo(pid, flavor, 0, (&raw mut info).cast(), size) };
    (n == size).then_some(info)
}

/// A NUL-ended C string in a fixed buffer.
fn c_text(buf: &[libc::c_char]) -> &[u8] {
    // SAFETY: c_char and u8 have the same size and layout.
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    CStr::from_bytes_until_nul(bytes).map(CStr::to_bytes).unwrap_or(bytes)
}

/// The folder a process works in (Linux: /proc/<pid>/cwd). Only for this user's processes, as
/// on Linux.
pub fn cwd(pid: i32) -> Option<PathBuf> {
    let info: libc::proc_vnodepathinfo = pidinfo(pid, libc::PROC_PIDVNODEPATHINFO)?;
    // vip_path is MAXPATHLEN bytes, which libc gives as 32 rows of 32.
    let path = info.pvi_cdir.vip_path.as_flattened();
    let path = c_text(path);
    (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
}

/// One process, as the machine page and `flow time` need it.
#[derive(Debug, Clone)]
pub struct Proc {
    pub ppid: i32,
    pub uid: u32,
    /// Its program's name, as Linux's comm: the name it was started by (see `started_as`).
    pub comm: String,
    /// CPU time (user + system) so far, in nanoseconds; 0 for another user's process.
    pub cpu_ns: u64,
    /// Resident memory in KB; 0 for another user's process.
    pub rss_kb: u64,
}

/// Every process id on the machine.
fn pids() -> Vec<i32> {
    // SAFETY: a null buffer asks only for the count.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return Vec::new();
    }
    // Room for the ones started since.
    let mut buf: Vec<libc::pid_t> = vec![0; n as usize + 64];
    let bytes = (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: the buffer holds `bytes` bytes of pid_t.
    let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
    buf.truncate(got.max(0) as usize);
    buf.retain(|p| *p > 0);
    buf
}

/// Mach time units (a task's CPU time on Apple silicon) to nanoseconds.
#[allow(deprecated)] // libc points at the mach2 crate for these; the calls themselves are current.
fn mach_to_ns(t: u64) -> u64 {
    static TIMEBASE: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: a live struct of the type the call fills in.
        let ok = unsafe { libc::mach_timebase_info(&mut info) } == 0;
        if ok && info.denom != 0 { (info.numer as u64, info.denom as u64) } else { (1, 1) }
    });
    (t as u128 * numer as u128 / denom as u128) as u64
}

/// The name a process was started by: the last part of its argv[0], as Linux's comm is. A Mac's
/// own name for a process is its program file's, and Claude Code starts through a link called
/// claude to a file named by its version. Readable for this user's processes (all, for root).
fn started_as(pid: i32, buf: &mut [u8]) -> Option<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = buf.len();
    // SAFETY: the name has 3 parts; the buffer holds `size` bytes.
    let ok = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    if ok != 0 {
        return None;
    }
    argv0_name(buf.get(..size)?)
}

/// From KERN_PROCARGS2's answer: argc (an int), the program's path, NULs, then argv; argv[0]'s
/// last part.
fn argv0_name(data: &[u8]) -> Option<String> {
    let rest = data.get(4..)?;
    let rest = &rest[rest.iter().position(|b| *b == 0)?..];
    let rest = &rest[rest.iter().position(|b| *b != 0)?..];
    let argv0 = &rest[..rest.iter().position(|b| *b == 0).unwrap_or(rest.len())];
    let name = argv0.rsplit(|b| *b == b'/').next()?;
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

/// The process table: every process with its parent, owner and name, and for this user's (all,
/// for root) its CPU time and memory.
pub fn processes() -> HashMap<i32, Proc> {
    let mut out = HashMap::new();
    let mut args = vec![0u8; sysctl_u64(c"kern.argmax").unwrap_or(1 << 20).clamp(4096, 4 << 20) as usize];
    for pid in pids() {
        let Some(b) = pidinfo::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO) else { continue };
        let task = pidinfo::<libc::proc_taskinfo>(pid, libc::PROC_PIDTASKINFO);
        let comm = started_as(pid, &mut args).unwrap_or_else(|| {
            let name = c_text(&b.pbi_name);
            String::from_utf8_lossy(if name.is_empty() { c_text(&b.pbi_comm) } else { name }).into_owned()
        });
        out.insert(
            pid,
            Proc {
                ppid: b.pbi_ppid as i32,
                uid: b.pbi_uid,
                comm,
                cpu_ns: task.as_ref().map(|t| mach_to_ns(t.pti_total_user + t.pti_total_system)).unwrap_or(0),
                rss_kb: task.as_ref().map(|t| t.pti_resident_size / 1024).unwrap_or(0),
            },
        );
    }
    out
}

/// sysctl(3) by name, for a number.
fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: the buffer is a u64 and `len` says its size; the value may be shorter (an int).
    let ok = unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut v).cast(), &mut len, std::ptr::null_mut(), 0) };
    match (ok, len) {
        (0, 8) => Some(v),
        (0, 4) => Some(v & 0xffff_ffff),
        _ => None,
    }
}

/// The machine's memory in bytes.
pub fn memory_total() -> Option<u64> {
    sysctl_u64(c"hw.memsize")
}

/// This machine's host port, asked for once (each ask adds a reference to it).
#[allow(deprecated)] // libc points at the mach2 crate; the call itself is current.
fn host() -> libc::mach_port_t {
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // SAFETY: no arguments; returns a send right to this host.
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// Total and available memory in KB. Available is what Activity Monitor doesn't count as used:
/// all but app memory (anonymous, less what can be purged), wired memory and the compressor's.
pub fn memory_kb() -> (u64, u64) {
    let total = memory_total().unwrap_or(0);
    // SAFETY: a plain C struct, for which all zeroes is valid.
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the buffer is a vm_statistics64 and `count` says its size in integers.
    let ok = unsafe { libc::host_statistics64(host(), libc::HOST_VM_INFO64, (&raw mut vm).cast(), &mut count) };
    if ok != libc::KERN_SUCCESS {
        return (total / 1024, 0);
    }
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    // The struct is packed: copy each field out before using it.
    let (internal, purgeable, wired, compressed) =
        ({ vm.internal_page_count }, { vm.purgeable_count }, { vm.wire_count }, { vm.compressor_page_count });
    let used = (internal.saturating_sub(purgeable) as u64 + wired as u64 + compressed as u64) * page;
    (total / 1024, total.saturating_sub(used) / 1024)
}

/// The CPU time of all cores since boot, in ticks: (busy, total), as Linux's /proc/stat.
pub fn cpu_ticks() -> Option<(u64, u64)> {
    let mut load = libc::host_cpu_load_info { cpu_ticks: [0; libc::CPU_STATE_MAX as usize] };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: the buffer is a host_cpu_load_info and `count` says its size in integers.
    let ok = unsafe { libc::host_statistics(host(), libc::HOST_CPU_LOAD_INFO, (&raw mut load).cast(), &mut count) };
    if ok != libc::KERN_SUCCESS {
        return None;
    }
    let t = |state: libc::c_int| load.cpu_ticks[state as usize] as u64;
    let busy = t(libc::CPU_STATE_USER) + t(libc::CPU_STATE_SYSTEM) + t(libc::CPU_STATE_NICE);
    Some((busy, busy + t(libc::CPU_STATE_IDLE)))
}

/// Load averages over 1, 5 and 15 minutes.
pub fn loads() -> (f64, f64, f64) {
    let mut l = [0f64; 3];
    // SAFETY: room for the three asked for.
    if unsafe { libc::getloadavg(l.as_mut_ptr(), 3) } != 3 {
        return (0.0, 0.0, 0.0);
    }
    (l[0], l[1], l[2])
}

/// The machine's name, without the network's domain a Mac adds ("studio.lan" → "studio").
pub fn hostname() -> String {
    let mut buf = [0 as libc::c_char; 256];
    // SAFETY: the buffer and its length; gethostname ends the name with a NUL when it fits.
    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len() - 1) } != 0 {
        return String::new();
    }
    let name = String::from_utf8_lossy(c_text(&buf)).into_owned();
    name.split('.').next().unwrap_or("").to_owned()
}

/// The CPU time (user + system) of this process's children it waited for, in ms.
pub fn children_cpu_ms() -> Option<i64> {
    // SAFETY: a plain C struct, for which all zeroes is valid.
    let mut r: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: a live rusage to fill in.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut r) } != 0 {
        return None;
    }
    let ms = |t: libc::timeval| t.tv_sec * 1000 + i64::from(t.tv_usec) / 1000;
    Some(ms(r.ru_utime) + ms(r.ru_stime))
}

/// A user's id and home from the system's directory (a Mac's users aren't in /etc/passwd).
pub fn user(name: &str) -> Option<(u32, PathBuf)> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: a plain C struct, for which all zeroes is valid.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: the struct, its string buffer with its length, and the result pointer are live.
    let rc = unsafe { libc::getpwnam_r(name.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
    if rc != 0 || found.is_null() {
        return None;
    }
    // SAFETY: pw_dir points into `buf`, NUL-ended, while `buf` lives.
    let home = unsafe { CStr::from_ptr(pw.pw_dir) };
    Some((pw.pw_uid, PathBuf::from(OsStr::from_bytes(home.to_bytes()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_reads_this_process_and_a_child() {
        let me = std::process::id() as i32;
        let dir = tempfile::tempdir().unwrap();
        // Started through a link called claude, as Claude Code's own program is: it's found by
        // that name, which the machine page and the consultant look for.
        let link = dir.path().join("claude");
        std::os::unix::fs::symlink("/bin/sleep", &link).unwrap();
        let mut child = std::process::Command::new(&link).arg("5").current_dir(dir.path()).spawn().unwrap();
        let pid = child.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(300));
        let procs = processes();
        let uid = rustix::process::getuid().as_raw();
        let mine = &procs[&me];
        assert!(mine.uid == uid && mine.rss_kb > 1000 && mine.cpu_ns > 0, "{mine:?}");
        let c = &procs[&pid];
        assert_eq!((c.ppid, c.uid, c.comm.as_str()), (me, uid, "claude"), "{c:?}");
        let here = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(cwd(pid).map(|p| std::fs::canonicalize(p).unwrap()), Some(here));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(cwd(i32::MAX), None);
    }

    #[test]
    fn a_macs_process_name_is_its_argv0() {
        let data =
            b"\x02\0\0\0/Users/me/.local/share/claude/versions/2.1.0\0\0\0\0/Users/me/.local/bin/claude\0--resume\0";
        assert_eq!(argv0_name(data).as_deref(), Some("claude"));
        assert_eq!(argv0_name(b"\x01\0\0\0/bin/sleep\0\0sleep\0").as_deref(), Some("sleep"));
        assert_eq!(argv0_name(b"\x01\0\0\0/bin/x\0\0\0"), None);
        assert_eq!(argv0_name(b"\x01\0"), None);
    }

    #[test]
    fn macos_reads_the_machine() {
        let (total, available) = memory_kb();
        assert!(total > 1024 * 1024 && available > 0 && available < total, "{total} {available}");
        assert_eq!(memory_total(), Some(total * 1024));
        let (b0, t0) = cpu_ticks().unwrap();
        let spin = std::time::Instant::now();
        while spin.elapsed() < std::time::Duration::from_millis(300) {
            std::hint::black_box(0);
        }
        let (b1, t1) = cpu_ticks().unwrap();
        assert!(t1 > t0 && b1 > b0 && b1 - b0 <= t1 - t0, "{b0} {t0} {b1} {t1}");
        let (l1, l5, l15) = loads();
        assert!(l1 >= 0.0 && l5 >= 0.0 && l15 >= 0.0);
        let host = hostname();
        assert!(!host.is_empty() && !host.contains('.'), "{host:?}");
        let me = std::env::var("USER").unwrap_or_default();
        if !me.is_empty() {
            let (uid, home) = user(&me).unwrap();
            assert_eq!(uid, rustix::process::getuid().as_raw());
            assert!(home.is_absolute(), "{home:?}");
        }
        assert_eq!(user("root").map(|u| u.0), Some(0));
        assert!(user("no-such-user-here").is_none());
    }

    #[test]
    fn macos_the_peer_of_a_socket() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (uid, pid) = peer(std::os::fd::AsFd::as_fd(&a)).unwrap();
        assert_eq!((uid, pid), (rustix::process::getuid().as_raw(), std::process::id() as i32));
        drop(b);
    }

    #[test]
    fn macos_childrens_cpu_time() {
        let before = children_cpu_ms().unwrap();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done"])
            .status()
            .unwrap();
        assert!(status.success());
        assert!(children_cpu_ms().unwrap() > before);
    }
}
