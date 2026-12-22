//! What `flow` and `agentflow-builder` ask Windows for directly: job objects, which count the CPU
//! time and memory of a command and everything it starts, limit it, and stop it as a whole (Linux
//! has cgroups and /proc for it, a Mac src/macos.rs), and the machine's own load and memory.

use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, FILETIME};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    OpenJobObjectW, QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SUSPEND_RESUME,
};

// Windows documents no call that pauses a whole process; these two of ntdll's have been what
// debuggers and Task Manager use for it since Windows XP.
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(process: RawHandle) -> i32;
    fn NtResumeProcess(process: RawHandle) -> i32;
}

/// A text as Windows' calls take it.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Every right to a job object (JOB_OBJECT_ALL_ACCESS).
const JOB_ALL: u32 = 0x1F003F;

/// A job object: the processes put in it, and all they start from then on.
pub struct Job(OwnedHandle);

impl Job {
    /// A new job, with a name others of this session can open it by, or without one.
    pub fn new(name: Option<&str>) -> io::Result<Job> {
        let name = name.map(wide);
        // SAFETY: no attributes and no name are both allowed; the name ends in a null and lives
        // through the call; the handle is checked, then owned.
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()));
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Job(OwnedHandle::from_raw_handle(h)))
        }
    }

    /// The job of that name, if there is one: it's gone once its processes ended and nobody holds
    /// it any more.
    pub fn open(name: &str) -> io::Result<Option<Job>> {
        let name = wide(name);
        // SAFETY: as in `new`.
        unsafe {
            let h = OpenJobObjectW(JOB_ALL, 0, name.as_ptr());
            if h.is_null() {
                let e = io::Error::last_os_error();
                return if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) { Ok(None) } else { Err(e) };
            }
            Ok(Some(Job(OwnedHandle::from_raw_handle(h))))
        }
    }

    /// A new job that holds `child`.
    pub fn of(child: &std::process::Child) -> io::Result<Job> {
        let job = Job::new(None)?;
        job.add(child.as_handle())?;
        Ok(job)
    }

    /// Puts a process in it.
    pub fn add(&self, process: BorrowedHandle<'_>) -> io::Result<()> {
        // SAFETY: both handles are open during the call.
        checked(unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process.as_raw_handle()) })
    }

    /// Puts this process in it.
    pub fn add_self(&self) -> io::Result<()> {
        // SAFETY: it gives a constant that stands for this process, never to be closed.
        self.add(unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) })
    }

    /// Ends everything in it when the last handle to it closes: so when its holder ends, however
    /// it ends. With `memory` (bytes) that's the most it can have committed, and it runs at a
    /// lower priority than the machine's other programs.
    pub fn limit(&self, memory: Option<u64>) -> io::Result<()> {
        // SAFETY: plain numbers, for which zero is a value.
        let mut l = unsafe { std::mem::zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() };
        l.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(bytes) = memory {
            l.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_PRIORITY_CLASS;
            l.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS;
            l.JobMemoryLimit = bytes as usize;
        }
        // SAFETY: the buffer is of the type the information class reads, with its size.
        checked(unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const l).cast(),
                size_of_val(&l) as u32,
            )
        })
    }

    /// Ends every process in it.
    pub fn terminate(&self, code: u32) -> io::Result<()> {
        // SAFETY: the handle is open during the call.
        checked(unsafe { TerminateJobObject(self.0.as_raw_handle(), code) })
    }

    /// The ids of the processes in it now.
    pub fn processes(&self) -> io::Result<Vec<u32>> {
        // Two counts of 32 bits, then the ids, each as wide as a pointer.
        let mut buf = vec![0usize; 1 + 4096];
        // SAFETY: the buffer is aligned for the list it takes, and its size is given.
        checked(unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf[..]) as u32,
                std::ptr::null_mut(),
            )
        })?;
        let n = (buf[0] >> 32).min(4096);
        Ok(buf[1..=n].iter().map(|p| *p as u32).collect())
    }

    /// Pauses every process in it, those they start meanwhile too, or lets them go on.
    pub fn freeze(&self, on: bool) -> io::Result<()> {
        let mut done = std::collections::HashSet::new();
        loop {
            let new: Vec<u32> = self.processes()?.into_iter().filter(|p| done.insert(*p)).collect();
            if new.is_empty() {
                return Ok(());
            }
            for pid in new {
                // One that ended meanwhile needs nothing.
                let Some(p) = process(pid, PROCESS_SUSPEND_RESUME) else { continue };
                // SAFETY: the handle is open, with the right the calls need.
                unsafe {
                    if on {
                        NtSuspendProcess(p.as_raw_handle())
                    } else {
                        NtResumeProcess(p.as_raw_handle())
                    };
                }
            }
        }
    }

    /// The memory its processes have in RAM now, in bytes.
    pub fn resident(&self) -> io::Result<u64> {
        let of = |pid: u32| {
            let p = process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
            // SAFETY: plain numbers, for which zero is a value; the size given is the buffer's.
            unsafe {
                let mut m = std::mem::zeroed::<PROCESS_MEMORY_COUNTERS>();
                let size = size_of_val(&m) as u32;
                (K32GetProcessMemoryInfo(p.as_raw_handle(), &mut m, size) != 0).then_some(m.WorkingSetSize as u64)
            }
        };
        Ok(self.processes()?.into_iter().filter_map(of).sum())
    }

    /// CPU time (user + system) in ms of everything that ran in it, and the most memory it had
    /// committed at once, in KB.
    pub fn usage(&self) -> io::Result<(i64, u64)> {
        // SAFETY: both are plain numbers, for which zero is a value.
        let (mut cpu, mut mem) = unsafe {
            (
                std::mem::zeroed::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>(),
                std::mem::zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
            )
        };
        let h = self.0.as_raw_handle();
        // SAFETY: each buffer is of the type its information class writes, with its size.
        let ok = unsafe {
            QueryInformationJobObject(
                h,
                JobObjectBasicAccountingInformation,
                (&raw mut cpu).cast(),
                size_of_val(&cpu) as u32,
                std::ptr::null_mut(),
            ) != 0
                && QueryInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    (&raw mut mem).cast(),
                    size_of_val(&mem) as u32,
                    std::ptr::null_mut(),
                ) != 0
        };
        if !ok {
            return Err(io::Error::last_os_error());
        }
        // In units of 100 ns.
        Ok(((cpu.TotalUserTime + cpu.TotalKernelTime) / 10_000, mem.PeakJobMemoryUsed as u64 / 1024))
    }
}

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// A process by its id, if it still runs.
fn process(pid: u32, rights: u32) -> Option<OwnedHandle> {
    // SAFETY: the handle is checked, then owned.
    unsafe {
        let h = OpenProcess(rights, 0, pid);
        (!h.is_null()).then(|| OwnedHandle::from_raw_handle(h))
    }
}

/// The machine's memory in bytes: all of it, and what's free.
pub fn memory() -> io::Result<(u64, u64)> {
    // SAFETY: plain numbers, for which zero is a value; the call wants its size in it.
    unsafe {
        let mut m = std::mem::zeroed::<MEMORYSTATUSEX>();
        m.dwLength = size_of_val(&m) as u32;
        checked(GlobalMemoryStatusEx(&mut m))?;
        Ok((m.ullTotalPhys, m.ullAvailPhys))
    }
}

/// CPU time of all threads together since the start, in units of 100 ns: (busy, idle).
pub fn cpu_times() -> io::Result<(u64, u64)> {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three places to write to, alive during the call.
    checked(unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) })?;
    let n = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    // The kernel's time has the idle time in it.
    Ok(((n(kernel) + n(user)).saturating_sub(n(idle)), n(idle)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_counts_a_commands_cpu_and_memory() {
        let mut c = std::process::Command::new("cmd")
            .args(["/c", "for /l %i in (1,1,20000) do @rem"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let job = super::Job::of(&c).unwrap();
        c.wait().unwrap();
        let (cpu_ms, peak_kb) = job.usage().unwrap();
        assert!((0..60_000).contains(&cpu_ms) && peak_kb > 100, "{cpu_ms} ms, {peak_kb} KB");
    }
}
