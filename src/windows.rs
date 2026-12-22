//! What `flow` asks Windows for directly: a job object, which counts the CPU time and memory of a
//! command and everything it starts (Linux has /proc for it, a Mac src/macos.rs).

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject,
};

/// A job object: a process put in it, and all it starts from then on.
pub struct Job(OwnedHandle);

impl Job {
    /// A new job that holds `child`.
    pub fn of(child: &std::process::Child) -> io::Result<Job> {
        // SAFETY: no attributes and no name are both allowed; the handle is checked, then owned.
        let job = unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            Job(OwnedHandle::from_raw_handle(h))
        };
        // SAFETY: both handles are open during the call.
        if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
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
