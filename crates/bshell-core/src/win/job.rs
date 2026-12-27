//! Windows job object wrapper.
//!
//! `Child::kill()` only terminates the direct child. For `cmd.exe /C foo.bat`
//! that leaves grandchildren alive, which is how "cancelled" commands keep
//! writing to a pipe forever. Putting every spawned process into a job object
//! with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` means one `TerminateJobObject`
//! call reaps the whole tree, and the tree also dies automatically if the
//! server drops the handle (crash, client disconnect, ...).

#![cfg(windows)]

use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;

#[cfg(target_pointer_width = "64")]
type Handle = *mut c_void;

const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
const PROCESS_TERMINATE: u32 = 0x0001;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

// Layouts verified against the MinGW-w64 headers (see .tools/ffi-oracle).
const _: () = assert!(std::mem::size_of::<JobObjectBasicLimitInformation>() == 64);
const _: () = assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(
        job: Handle,
        info_class: i32,
        info: *mut c_void,
        info_length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn CloseHandle(object: Handle) -> i32;
    fn GetLastError() -> u32;
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}

/// Every process started for one command lives in this job.
pub struct ProcessTree {
    handle: Handle,
}

// The handle is just a kernel object handle; all the calls we make on it are
// thread safe.
unsafe impl Send for ProcessTree {}
unsafe impl Sync for ProcessTree {}

impl ProcessTree {
    /// Create a kill-on-close job and move `child` into it.
    pub fn attach(child: &Child) -> io::Result<ProcessTree> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return Err(last_error());
        }

        let mut info = JobObjectExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            let err = last_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }

        let process = child.as_raw_handle() as Handle;
        if unsafe { AssignProcessToJobObject(handle, process) } == 0 {
            let err = last_error();
            unsafe { CloseHandle(handle) };
            return Err(err);
        }

        Ok(ProcessTree { handle })
    }

    /// Kill every process in the tree.
    pub fn terminate(&self) {
        unsafe { TerminateJobObject(self.handle, 1) };
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        // Closing the last handle to a kill-on-close job reaps the tree, so a
        // dropped session can never leave orphans behind.
        unsafe { CloseHandle(self.handle) };
    }
}

/// Fallback used when job assignment fails: kill just this process.
pub fn terminate_pid(pid: u32) -> io::Result<()> {
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() {
        return Err(last_error());
    }
    let ok = unsafe { TerminateProcess(handle, 1) };
    let err = if ok == 0 { Some(last_error()) } else { None };
    unsafe { CloseHandle(handle) };
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn attached_process_tree_can_be_terminated() {
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd.exe");

        let tree = ProcessTree::attach(&child).expect("attach job object");
        tree.terminate();

        let status = child.wait().expect("wait");
        assert!(!status.success(), "killed process must not report success");
    }

    #[test]
    fn dropping_the_job_reaps_the_tree() {
        let started = std::time::Instant::now();
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd.exe");

        let tree = ProcessTree::attach(&child).expect("attach job object");
        drop(tree);

        let _status = child.wait().expect("wait");
        // Windows terminates job processes on last-handle-close with exit code
        // 0, so the exit code proves nothing: the timing does. `ping -n 30`
        // would take ~30 s if the tree had survived.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "dropping the job handle did not reap the process tree"
        );
    }

    #[test]
    fn terminate_pid_kills_a_running_process() {
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd.exe");

        terminate_pid(child.id()).expect("terminate by pid");
        let status = child.wait().expect("wait");
        assert!(!status.success());
    }
}
