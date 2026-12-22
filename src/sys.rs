//! What differs between Unix and Windows, each thing once: private files and file modes, a disk's
//! free space, this user, processes that outlive or replace this one, and the terminal. The rest
//! of the code calls these and has no `std::os::unix` of its own, so `flow` builds for Windows
//! too (the owner, 2026-12-22: "we will need the agentflow cli for windows as well now"). What
//! only a server on Unix has (its sockets, its setup) stays in modules that Windows leaves out.
//!
//! On Windows a file has no mode: one made in the user's folder is readable by that user, the
//! system and administrators, which is what 0600 means elsewhere.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus};

/// Creates a file only this user can read. Fails if it exists.
pub fn create_private(path: &Path) -> io::Result<File> {
    create_with_mode(path, 0o600)
}

/// Creates a file with a mode (Windows: with its folder's permissions). Fails if it exists.
pub fn create_with_mode(path: &Path, mode: u32) -> io::Result<File> {
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, mode);
    #[cfg(not(unix))]
    let _ = mode;
    open.open(path)
}

/// Gives a file or folder a mode. Nothing to do on Windows.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// A file's permission bits; none on Windows.
pub fn mode(m: &Metadata) -> Option<u32> {
    #[cfg(unix)]
    return Some(std::os::unix::fs::MetadataExt::mode(m) & 0o777);
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

/// When a file last changed, in nanoseconds since 1970 (0 when that can't be told).
pub fn mtime_ns(m: &Metadata) -> i128 {
    match m.modified().map(|t| t.duration_since(std::time::UNIX_EPOCH)) {
        Ok(Ok(d)) => d.as_nanos() as i128,
        Ok(Err(before)) => -(before.duration().as_nanos() as i128),
        Err(_) => 0,
    }
}

/// Tells a file from another one put in its place (its inode; on Windows, when it was made).
pub fn file_id(m: &Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::ino(m);
    #[cfg(windows)]
    return std::os::windows::fs::MetadataExt::creation_time(m);
}

/// Free and total bytes of the disk that holds a path.
pub fn disk(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let s = rustix::fs::statvfs(path)?;
        Ok((s.f_bavail.saturating_mul(s.f_frsize), s.f_blocks.saturating_mul(s.f_frsize)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: a null-terminated path and two places to write to, all alive during the call.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                &mut total,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok((free, total)) }
    }
}

/// Makes a link. On Windows that needs developer mode or an administrator.
pub fn symlink(target: &str, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    {
        let target = target.replace('/', "\\");
        let to = link.parent().unwrap_or(Path::new(".")).join(&target);
        if to.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

/// This user's name.
pub fn user_name() -> String {
    let named = |v: &str| std::env::var(v).ok().filter(|u| !u.is_empty());
    #[cfg(unix)]
    return named("USER").unwrap_or_else(|| uid().to_string());
    #[cfg(not(unix))]
    return named("USERNAME").unwrap_or_else(|| "user".into());
}

/// This user's id. Windows has none (0): only paths of systemd and launchd are made with it.
pub fn uid() -> u32 {
    #[cfg(unix)]
    return rustix::process::getuid().as_raw();
    #[cfg(not(unix))]
    0
}

/// Whether this program may administer the machine: root, or an administrator's elevated terminal
/// on Windows.
pub fn elevated() -> bool {
    #[cfg(unix)]
    return rustix::process::geteuid().is_root();
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = std::ptr::null_mut();
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0;
        // SAFETY: the token is owned once it's there; the buffer is the type the class writes.
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let token = OwnedHandle::from_raw_handle(token);
            let (to, len) = ((&raw mut e).cast(), size_of_val(&e) as u32);
            GetTokenInformation(token.as_raw_handle(), TokenElevation, to, len, &mut size) != 0
                && e.TokenIsElevated != 0
        }
    }
}

/// Removes a link: on Windows one to a folder is removed as a folder.
pub fn remove_link(link: &Path) -> io::Result<()> {
    let r = std::fs::remove_file(link);
    #[cfg(windows)]
    let r = r.or_else(|_| std::fs::remove_dir(link));
    r
}

/// Makes a command go on by itself: whatever ends this process's session or group leaves it alone.
pub fn detach(cmd: &mut Command) {
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe, and nothing else happens between fork and exec.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(cmd, || {
            rustix::process::setsid().map_err(io::Error::from)?;
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        std::os::windows::process::CommandExt::creation_flags(cmd, CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Puts a command in a process group of its own, for `kill_group`.
pub fn own_group(cmd: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        cmd,
        windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
    );
}

/// Kills a command started in its `own_group`, and everything it started.
pub fn kill_group(pid: u32) {
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(windows)]
    let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).output();
}

/// Becomes the command. Returns only if it couldn't start. Windows can't replace a process, so
/// this one waits there and ends with the command's exit code.
pub fn exec(cmd: &mut Command) -> io::Error {
    #[cfg(unix)]
    return std::os::unix::process::CommandExt::exec(cmd);
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(s) => std::process::exit(exit_code(s)),
        Err(e) => e,
    }
}

/// A command's exit code as a shell gives it: 128 + the signal for one that was killed (an OOM
/// kill in a memory scope is 137), so it isn't taken for a compile error's 1 (08-8).
pub fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    status.code().or_else(|| signal.map(|s| 128 + s)).unwrap_or(1)
}

/// Puts a new program in place of one that may be running. Windows doesn't let go of a running
/// program's file but lets it be renamed: the old one stays next to it as `<name>.old.exe` until
/// the next time.
pub fn replace_program(new: &Path, program: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    return std::fs::rename(new, program);
    #[cfg(windows)]
    {
        let old = program.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(program, &old)?;
        std::fs::rename(new, program).inspect_err(|_| {
            let _ = std::fs::rename(&old, program);
        })
    }
}

/// The terminal's width in columns, if there is a terminal.
pub fn terminal_width() -> Option<usize> {
    #[cfg(unix)]
    let w = rustix::termios::tcgetwinsize(io::stdout())
        .or_else(|_| rustix::termios::tcgetwinsize(io::stderr()))
        .ok()
        .map(|s| s.ws_col as usize);
    #[cfg(not(unix))]
    let w = ratatui::crossterm::terminal::size().ok().map(|(w, _)| w as usize);
    w.filter(|&c| c > 0)
}

/// Runs `f` while the terminal doesn't show what's typed (a code, a token).
pub fn without_echo<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(unix)]
    {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let stdin = io::stdin();
        let before = tcgetattr(&stdin).ok();
        if let Some(t) = &before {
            let mut quiet = t.clone();
            quiet.local_modes.remove(LocalModes::ECHO);
            let _ = tcsetattr(&stdin, OptionalActions::Now, &quiet);
        }
        let got = f();
        if let Some(t) = &before {
            let _ = tcsetattr(&stdin, OptionalActions::Now, t);
            eprintln!();
        }
        got
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };
        let mut before = 0;
        // SAFETY: the handle is this process's own standard input; both calls only fail on one
        // that isn't a console, and then nothing is changed.
        let console = unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            (GetConsoleMode(h, &mut before) != 0 && SetConsoleMode(h, before & !ENABLE_ECHO_INPUT) != 0).then_some(h)
        };
        let got = f();
        if let Some(h) = console {
            // SAFETY: as above.
            unsafe { SetConsoleMode(h, before) };
            eprintln!();
        }
        got
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_too_a_private_file_is_new_and_a_disk_has_space() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("secret");
        create_private(&p).unwrap();
        assert_eq!(create_private(&p).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let m = std::fs::metadata(&p).unwrap();
        assert!(mode(&m).is_none_or(|m| m == 0o600));
        let age = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i128
            - mtime_ns(&m);
        assert!((-5_000_000_000..60_000_000_000).contains(&age), "{age}");
        let (free, total) = disk(d.path()).unwrap();
        assert!(total >= free && total > 0);
        assert!(disk(&d.path().join("not/there")).is_err());
        assert!(!user_name().is_empty());
    }

    /// `flow update`: the new program takes the old one's place, twice in a row, also while the
    /// old one runs (Windows keeps a running program's file).
    #[test]
    fn windows_too_a_program_is_replaced_while_it_runs() {
        let d = tempfile::tempdir().unwrap();
        let me = d.path().join(format!("app{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(std::env::current_exe().unwrap(), &me).unwrap();
        let mut running = Command::new(&me).args(["--ignored", "sleeps_for_a_test"]).spawn().unwrap();
        let replace = |text: &str| {
            let new = d.path().join("new");
            std::fs::write(&new, text)?;
            replace_program(&new, &me)?;
            std::fs::read_to_string(&me)
        };
        let first = replace("new");
        running.kill().unwrap();
        running.wait().unwrap();
        assert_eq!(first.unwrap(), "new");
        assert_eq!(replace("newer").unwrap(), "newer");
    }

    #[test]
    #[ignore = "started by the test above"]
    fn sleeps_for_a_test() {
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
}
