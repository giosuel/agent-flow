//! What `agentflow-builder` does on Windows beyond what it does everywhere: it runs as a service,
//! and it is the tool the server's scripts call for what systemd, ps and /proc do on Linux
//! (`remote::job_script_windows` and its neighbours; Git for Windows' sh runs them):
//!
//! - `probe`: the machine's load and memory, and the builds' share;
//! - `job run <id>`: a job's command in a job object of its own, with a memory limit;
//! - `job pause | resume | stop | state <id>`.
//!
//! All a builder starts is in one job object that ends with it, so no job outlives its builder:
//! a job that's there is one this builder still streams.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Context, bail};
use base64::Engine;
use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR};
use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, SetStdHandle};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_HANDLE,
    SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};

use crate::windows::{Job, wide};
use crate::winservice::{NEEDS_GIT, SERVICE, data_dir, git_root};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Run as the Windows service (Windows starts it; flow builder add sets it up).
    Service,
    /// Say what this machine has and what's in use (the server's scripts ask).
    #[command(hide = true)]
    Probe,
    /// Run a job's command, or pause, resume, stop or look for one (the server's scripts do).
    #[command(hide = true, subcommand)]
    Job(JobCommand),
}

#[derive(clap::Subcommand)]
pub enum JobCommand {
    /// Run a command (for sh, in URL-safe Base64, which no shell on the way changes).
    Run {
        id: i64,
        /// The most memory it may take, in GB.
        #[arg(long)]
        memory: f64,
        command: String,
    },
    Pause {
        id: i64,
    },
    Resume {
        id: i64,
    },
    Stop {
        id: i64,
    },
    State {
        id: i64,
    },
}

/// The variable with the name of the job object that holds everything this builder starts.
pub const BUILDS: &str = "AGENTFLOW_BUILDS";
/// The variable with this program's path, for the server's scripts.
pub const PROGRAM: &str = "AGENTFLOW_BUILDER";
/// The variable a job's command is handed to sh in.
const COMMAND: &str = "AGENTFLOW_COMMAND";

fn job_name(id: i64) -> String {
    format!("af-job-{id}")
}

/// Git's sh, with its programs before Windows' own (whose `find` and `sort` are others).
pub fn shell() -> anyhow::Result<std::process::Command> {
    let git = git_root().context(NEEDS_GIT)?;
    let mut c = std::process::Command::new(git.join(r"usr\bin\sh.exe"));
    // git.exe itself: mingw64 on x86-64, clangarm64 on ARM.
    let mut path: Vec<PathBuf> = [r"mingw64\bin", r"clangarm64\bin", r"usr\bin"].iter().map(|d| git.join(d)).collect();
    path.retain(|d| d.is_dir());
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    c.env("PATH", std::env::join_paths(path)?);
    Ok(c)
}

/// Runs one of the commands above and gives its exit code.
pub fn run(command: Command, config: Option<PathBuf>) -> anyhow::Result<i32> {
    match command {
        Command::Service => serve(config).map(|()| 0),
        Command::Probe => probe().map(|()| 0),
        Command::Job(JobCommand::Run { id, memory, command }) => run_job(id, memory, &command),
        Command::Job(JobCommand::Pause { id }) => freeze(id, true).map(|()| 0),
        Command::Job(JobCommand::Resume { id }) => freeze(id, false).map(|()| 0),
        Command::Job(JobCommand::Stop { id }) => stop(id).map(|()| 0),
        Command::Job(JobCommand::State { id }) => {
            println!("{}", if Job::open(&job_name(id))?.is_some() { "streaming" } else { "gone" });
            Ok(0)
        }
    }
}

fn run_job(id: i64, memory_gb: f64, command: &str) -> anyhow::Result<i32> {
    let command = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(command).context("the job's command")?;
    let command = String::from_utf8(command)?;
    // This process goes in first, so whatever it starts is in there from its first moment. Should
    // it be killed, the job object closes and takes the rest along.
    let job = Job::new(Some(&job_name(id)))?;
    job.limit(Some((memory_gb * 1073741824.0) as u64)).context("limiting the job")?;
    job.add_self().context("starting the job")?;
    let git = git_root().context(NEEDS_GIT)?;
    let mut sh = std::process::Command::new(git.join(r"usr\bin\sh.exe"));
    sh.arg("-c").arg(format!("c=${COMMAND}; unset {COMMAND}; eval \"$c\"")).env(COMMAND, command);
    for own in [BUILDS, PROGRAM, "AGENTFLOW_BUILDER_TOKEN_FILE"] {
        sh.env_remove(own);
    }
    let code = sh.status().context("starting sh")?.code().unwrap_or(1);
    // The sh this runs under passes on 8 bits only: 0x100 would be a success.
    let code = if (0..=255).contains(&code) {
        code
    } else {
        eprintln!("the command ended with {code:#x}");
        1
    };
    // Ends what the command left running, and this process with it, with the command's code:
    // closing the job object would do the same but say 0.
    job.terminate(code as u32)?;
    Ok(code)
}

fn freeze(id: i64, on: bool) -> anyhow::Result<()> {
    let Some(job) = Job::open(&job_name(id))? else { bail!("job {id} doesn't run here") };
    Ok(job.freeze(on)?)
}

/// Ends a job, and returns once nothing of it runs. (Windows has no gentle way: a program
/// without a window can't be asked.)
fn stop(id: i64) -> anyhow::Result<()> {
    let Some(job) = Job::open(&job_name(id))? else { return Ok(()) };
    job.terminate(143)?;
    for _ in 0..100 {
        if job.processes()?.is_empty() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    bail!("job {id} still runs")
}

/// The lines `remote::parse_probe` reads, as the Linux probe says them.
fn probe() -> anyhow::Result<()> {
    let (busy, idle) = crate::windows::cpu_times()?;
    let (total, free) = crate::windows::memory()?;
    println!("os Windows");
    println!("stat cpu {busy} 0 0 {idle}");
    println!("nproc {}", std::thread::available_parallelism()?);
    println!("mem MemTotal: {} kB", total / 1024);
    println!("mem MemAvailable: {} kB", free / 1024);
    if let Some(builds) = std::env::var(BUILDS).ok().and_then(|n| Job::open(&n).ok()?) {
        println!("slice {} {}", builds.usage()?.0 * 1000, builds.resident()?);
    }
    println!("model {}", cpu_model().unwrap_or_default().trim());
    let (free, total) = crate::sys::disk(&crate::util::home_dir())?;
    println!("disk home {} {} {}", total / 1024, (total - free) / 1024, free / 1024);
    Ok(())
}

fn cpu_model() -> Option<String> {
    let (key, value) = (wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"), wide("ProcessorNameString"));
    let mut buf = [0u16; 256];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: two null-terminated names, and a buffer with its size in bytes, alive during the call.
    let e = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (e == NO_ERROR).then(|| String::from_utf16_lossy(buf.split(|c| *c == 0).next().unwrap_or_default()))
}

// ---------------------------------------------------------------------------------------------
// The service

static CONFIG: OnceLock<PathBuf> = OnceLock::new();
static STOP: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn serve(config: Option<PathBuf>) -> anyhow::Result<()> {
    let _ = CONFIG.set(config.unwrap_or_else(|| data_dir().join("builder.toml")));
    let mut name = wide(SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry, and it and the name live until the service ends.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error()).context("Windows starts this as a service (sc start)");
    }
    Ok(())
}

unsafe extern "system" fn service_main(_: u32, _: *mut windows_sys::core::PWSTR) {
    let name = wide(SERVICE);
    // SAFETY: the name is null-terminated; the handler is a function, which lives as long as the
    // program, and takes no context.
    let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(on_control), std::ptr::null()) };
    if handle.is_null() {
        return;
    }
    say(handle, SERVICE_RUNNING, 0);
    log_to_file();
    let ended = std::panic::catch_unwind(work).unwrap_or_else(|_| Err(anyhow::anyhow!("it panicked")));
    if let Err(e) = &ended {
        eprintln!("{e:#}");
    }
    say(handle, SERVICE_STOPPED, u32::from(ended.is_err()));
}

/// The builder's work, until Windows says stop.
fn work() -> anyhow::Result<()> {
    let cfg = crate::builder::Config::load(CONFIG.get().context("no config")?)?;
    // Gone when a builder was removed with its folder and added again.
    std::fs::create_dir_all(std::env::temp_dir()).context("the folder for temporary files")?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let ended = rt.block_on(async {
        tokio::select! {
            r = crate::builder::run(cfg) => r,
            () = STOP.notified() => Ok(()),
        }
    });
    // Without waiting for a copy under way.
    rt.shutdown_background();
    ended
}

unsafe extern "system" fn on_control(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.notify_one();
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

/// Tells Windows the service's state.
fn say(handle: SERVICE_STATUS_HANDLE, state: u32, exit_code: u32) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    // SAFETY: the handle is this service's, and the status lives through the call.
    unsafe { SetServiceStatus(handle, &status) };
}

/// A service has no output of its own: what the builder says goes to builder.log next to its
/// config. A log over 5 MB makes room for a new one at the start.
fn log_to_file() {
    use std::os::windows::io::IntoRawHandle;
    let Some(dir) = CONFIG.get().and_then(|c| c.parent()) else { return };
    let log = dir.join("builder.log");
    if log.metadata().is_ok_and(|m| m.len() > 5 << 20) {
        let _ = std::fs::rename(&log, dir.join("builder.old.log"));
    }
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
        // SAFETY: the handle is given up here and stays open as long as the program runs.
        unsafe { SetStdHandle(STD_ERROR_HANDLE, f.into_raw_handle()) };
    }
}
