//! Own an installation command and its descendants until completion or handoff.
use std::{
    io,
    mem::{size_of, zeroed},
    ptr::null,
};
use tokio::process::Child;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            OpenProcess, OpenThread, ResumeThread, WaitForSingleObject,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, THREAD_SUSPEND_RESUME,
        },
    },
};

struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(crate) struct ProcessJob(Handle);
impl ProcessJob {
    pub(crate) fn new() -> io::Result<Self> {
        unsafe {
            let raw = CreateJobObjectW(null(), null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(Handle(raw));
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    /// The child was spawned suspended: assign it before any descendant can escape.
    pub(crate) fn attach_and_resume(&self, child: &Child) -> io::Result<()> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("Command already exited"))?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("Missing command handle"))?;
        unsafe {
            if AssignProcessToJobObject(self.0 .0, process as _) == 0 {
                return Err(io::Error::last_os_error());
            }
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let snapshot = Handle(snapshot);
            let mut thread: THREADENTRY32 = zeroed();
            thread.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut found = Thread32First(snapshot.0, &mut thread);
            while found != 0 {
                if thread.th32OwnerProcessID == pid {
                    let raw = OpenThread(THREAD_SUSPEND_RESUME, 0, thread.th32ThreadID);
                    if raw.is_null() {
                        return Err(io::Error::last_os_error());
                    }
                    let handle = Handle(raw);
                    if ResumeThread(handle.0) == u32::MAX {
                        return Err(io::Error::last_os_error());
                    }
                    return Ok(());
                }
                found = Thread32Next(snapshot.0, &mut thread);
            }
        }
        Err(io::Error::other("Suspended command thread was not found"))
    }

    /// Pin the actual child handle. A shell, a sibling process or a reused PID
    /// must not keep a failed application probe alive.
    pub(crate) fn member(&self, pid: u32) -> io::Result<Option<JobMember>> {
        unsafe {
            let raw = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            );
            if raw.is_null() {
                // The process may have exited since the snapshot.
                return Ok(None);
            }
            let handle = Handle(raw);
            let mut member = 0;
            if IsProcessInJob(raw, self.0 .0, &mut member) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((member != 0).then_some(JobMember(handle)))
        }
    }

    /// A verified first launch may continue after the migration worker exits.
    pub(crate) fn release(&self) -> io::Result<()> {
        unsafe {
            let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            if SetInformationJobObject(
                self.0 .0,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        if unsafe { TerminateJobObject(self.0 .0, 1) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(crate) fn is_empty(&self) -> io::Result<bool> {
        let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        if unsafe {
            QueryInformationJobObject(
                self.0 .0,
                JobObjectBasicAccountingInformation,
                &mut accounting as *mut _ as _,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(accounting.ActiveProcesses == 0)
    }

    pub(crate) async fn wait_empty(&self) -> io::Result<()> {
        while !self.is_empty()? {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(())
    }
}

pub(crate) struct JobMember(Handle);

impl JobMember {
    pub(crate) fn running(&self) -> bool {
        unsafe { WaitForSingleObject(self.0 .0, 0) == WAIT_TIMEOUT }
    }
}
