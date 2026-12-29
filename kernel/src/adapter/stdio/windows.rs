//! The device can start helpers before hello. Own that exact process tree
//! from launch and observe device exit independently of inherited pipes.
use crate::isolation::Job;
use std::io::{self, Error};
use std::os::windows::{
    io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    process::CommandExt,
};
use std::process::{Child, Command};
use std::sync::{Mutex, PoisonError};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
};

pub(super) struct DeviceTree {
    job: Mutex<Option<Job>>,
    process: OwnedHandle,
    closing: OwnedHandle,
}

impl DeviceTree {
    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        let job = Job::new(None, false)?;
        // SAFETY: an unnamed, non-inheritable manual-reset event. This
        // handle is owned once and remains valid until the reaper exits.
        let closing = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if closing.is_null() {
            return Err(Error::last_os_error());
        }
        let closing = unsafe { OwnedHandle::from_raw_handle(closing) };
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        let start = (|| -> io::Result<OwnedHandle> {
            job.assign(child.as_raw_handle())?;
            let process = child.as_handle().try_clone_to_owned()?;
            start_device_thread(&child)?;
            Ok(process)
        })();
        match start {
            Ok(process) => Ok((
                child,
                Self {
                    job: Mutex::new(Some(job)),
                    process,
                    closing,
                },
            )),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    pub(super) fn notify_close(&self) {
        // SAFETY: the event belongs to this session and outlives the call.
        if unsafe { SetEvent(self.closing.as_raw_handle()) } == 0 {
            self.finish_helpers();
        }
    }

    pub(super) fn wait_for_exit_or_close(&self) -> io::Result<()> {
        let handles = [self.process.as_raw_handle(), self.closing.as_raw_handle()];
        // SAFETY: both handles are owned for the entire wait. In particular,
        // neither handle can be dropped by teardown closing the job.
        match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) } {
            0 | 1 => Ok(()),
            _ => Err(Error::last_os_error()),
        }
    }

    pub(super) fn finish_helpers(&self) {
        drop(
            self.job
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

// Stable std::process::Child exposes the process but not its initial thread.
// A newly created suspended device must have exactly one thread. Verify its
// owner again on the opened handle and never select a process by name.
fn start_device_thread(child: &Child) -> std::io::Result<()> {
    use windows_sys::Win32::{
        Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            Threading::{
                GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
                THREAD_SUSPEND_RESUME,
            },
        },
    };

    // SAFETY: every successful handle is owned once. The suspended child's
    // process handle stays live and the entry buffer has the declared size.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = THREADENTRY32::default();
        entry.dwSize = size_of_val(&entry) as u32;
        let mut thread_id = None;
        let mut more = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == child.id()
                && thread_id.replace(entry.th32ThreadID).is_some()
            {
                return Err(Error::other("ambiguous initial device thread"));
            }
            entry.dwSize = size_of_val(&entry) as u32;
            more = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        let end = Error::last_os_error();
        if end.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return Err(end);
        }
        let id = thread_id.ok_or_else(|| Error::other("missing initial device thread"))?;
        let thread = OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
            0,
            id,
        );
        if thread.is_null() {
            return Err(Error::last_os_error());
        }
        let thread = OwnedHandle::from_raw_handle(thread);
        if GetProcessIdOfThread(thread.as_raw_handle()) != child.id() {
            return Err(Error::other("device thread owner changed"));
        }
        match ResumeThread(thread.as_raw_handle()) {
            1 => Ok(()),
            u32::MAX => Err(Error::last_os_error()),
            _ => Err(Error::other("unexpected device startup state")),
        }
    }
}
