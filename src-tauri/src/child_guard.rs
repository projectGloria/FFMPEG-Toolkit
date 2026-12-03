//! Ties ffmpeg's lifetime to ours. If the app is killed or crashes, Windows
//! closes our job handle and ends the ffmpeg process assigned to it, instead of
//! leaving it encoding in the background with no way to cancel it.

use std::sync::OnceLock;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

/// Kept open for the life of the process (stored as `usize` because raw handles
/// aren't `Sync`). `None` when Windows refused to create the job.
static JOB: OnceLock<Option<usize>> = OnceLock::new();

fn create_job() -> Option<usize> {
    // SAFETY: null attributes and name are documented as valid; `info` is a
    // plain C struct that outlives the call and whose size is passed along.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of_val(&info) as u32,
        );
        (ok != 0).then_some(job as usize)
    }
}

/// Best effort: without the job object, encoding still works.
pub fn end_with_app(child: &tokio::process::Child) {
    let (Some(job), Some(process)) = (*JOB.get_or_init(create_job), child.raw_handle()) else {
        return;
    };
    // SAFETY: `job` is never closed, and `child` keeps `process` open for the call.
    unsafe {
        AssignProcessToJobObject(job as HANDLE, process as HANDLE);
    }
}
