//! Recover a provider via a Windows process handle, which pins the process
//! identity across the check and termination.
use std::{ffi::c_void, io};

type Handle = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn GetProcessTimes(
        process: Handle,
        born: *mut FileTime,
        exited: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
}

struct Process(Handle);
impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the handle returned by OpenProcess.
        unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn inspect(pid: u32, terminate: Option<&str>) -> Result<Option<String>, String> {
    const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const TERMINATE: u32 = 1;
    let access =
        QUERY_LIMITED_INFORMATION | SYNCHRONIZE | if terminate.is_some() { TERMINATE } else { 0 };
    // SAFETY: OpenProcess takes only values and returns a new owned handle.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    let fail = |error| format!("inspect ACP child {pid}: {error}");
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(87) => Ok(None), // ERROR_INVALID_PARAMETER: no such PID.
            _ => Err(fail(error)),
        };
    }
    let process = Process(handle);
    // SAFETY: the owned handle stays open, and all four output pointers are valid.
    let mut born = FileTime::default();
    let ok = unsafe {
        GetProcessTimes(
            process.0,
            &mut born,
            &mut FileTime::default(),
            &mut FileTime::default(),
            &mut FileTime::default(),
        )
    };
    if ok == 0 {
        return Err(fail(io::Error::last_os_error()));
    }
    let birth = ((u64::from(born.high) << 32) | u64::from(born.low)).to_string();
    // SAFETY: the owned handle is valid and has SYNCHRONIZE access.
    match unsafe { WaitForSingleObject(process.0, 0) } {
        0 => return Ok(None), // WAIT_OBJECT_0: the process exited.
        258 => {}             // WAIT_TIMEOUT: the process is still running.
        _ => return Err(fail(io::Error::last_os_error())),
    }
    if terminate == Some(birth.as_str()) {
        // SAFETY: this very handle matched the recorded birth and has TERMINATE access.
        if unsafe { TerminateProcess(process.0, 1) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: a racing natural exit also signals the owned handle.
            if unsafe { WaitForSingleObject(process.0, 0) } != 0 {
                return Err(fail(error));
            }
        }
    }
    Ok(Some(birth))
}
