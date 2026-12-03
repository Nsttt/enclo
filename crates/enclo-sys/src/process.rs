//! Facts about processes and the machine that std leaves out.

use std::io;

/// Whether a process with this id exists. A process of another user that
/// this one may not signal or open still exists.
pub fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: signal 0 sends nothing. It only asks whether the process
        // exists.
        let sent = unsafe { libc::kill(pid, 0) };
        sent == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        windows::alive(pid)
    }
}

/// The machine's physical memory in bytes, when it says.
pub fn total_memory() -> Option<u64> {
    #[cfg(unix)]
    {
        // SAFETY: sysconf takes no pointers.
        let (pages, page) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        (pages > 0 && page > 0).then(|| pages as u64 * page as u64)
    }
    #[cfg(windows)]
    {
        windows::total_memory()
    }
}

/// When the machine last booted, in Unix seconds, when it says.
pub fn boot_time() -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        // SAFETY: the pointers and sizes describe `mib` and `tv`.
        let done = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut tv as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (done == 0 && tv.tv_sec > 0).then_some(tv.tv_sec)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        stat.lines()
            .find_map(|line| line.strip_prefix("btime "))
            .and_then(|secs| secs.trim().parse().ok())
    }
    #[cfg(windows)]
    {
        windows::boot_time()
    }
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub(super) fn alive(pid: u32) -> bool {
        // SAFETY: no pointers.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            // Access denied means it exists and is someone else's.
            return std::io::Error::last_os_error().raw_os_error() == Some(5);
        }
        let mut code = 0u32;
        // SAFETY: a handle this function opened, and a place for the code.
        let known = unsafe { GetExitCodeProcess(process, &mut code) } != 0;
        // SAFETY: as above, closed once.
        unsafe { CloseHandle(process) };
        known && code == STILL_ACTIVE as u32
    }

    pub(super) fn total_memory() -> Option<u64> {
        // SAFETY: an all-zero MEMORYSTATUSEX is valid once its length is set.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: a struct whose length says what it is.
        (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullTotalPhys)
    }

    pub(super) fn boot_time() -> Option<i64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs() as i64;
        // SAFETY: no arguments.
        let up = unsafe { GetTickCount64() } / 1000;
        Some(now - up as i64)
    }
}

/// A named Windows Job object: what stands in for a process group. The
/// processes a sandbox's supervisor starts join its job, and ending the job
/// ends them all. The job lasts as long as one of its processes does, and
/// anyone of this user finds it again by its name.
#[cfg(windows)]
pub mod job {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::{
        DuplicateHandle, ERROR_FILE_NOT_FOUND, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_UILIMIT_DESKTOP,
        JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
        JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
        JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
        JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_BASIC_UI_RESTRICTIONS,
        JobObjectBasicUIRestrictions, OpenJobObjectW, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// The access rights to end a job's processes and to look at it, from
    /// winnt.h.
    const JOB_OBJECT_TERMINATE: u32 = 0x0008;
    const JOB_OBJECT_QUERY: u32 = 0x0004;

    fn wide(name: &str) -> Vec<u16> {
        std::ffi::OsStr::new(name)
            .encode_wide()
            .chain([0])
            .collect()
    }

    /// Puts `process` in the job `name`, made if it is not there, and gives
    /// it a handle to the job.
    ///
    /// Made, the job lets anyone of this user open it to look at it or end
    /// its processes, and nothing else: an `OWNER RIGHTS` entry takes from
    /// its owner too the rights an owner otherwise always has. So a process
    /// in it, run by the same user, cannot open it again to lift its limits.
    ///
    /// The job keeps its processes from the desktop: no other window, no
    /// clipboard, no display or system settings. The limits are on this
    /// job, the outer one, because Windows refuses a nested job that has
    /// any, and a process of this job may make one of its own, as the VM
    /// process does.
    ///
    /// A named object loses its name once its last handle closes, even
    /// while its processes keep the job itself alive, and [`terminate`]
    /// finds the job by its name. So the process holds a handle of its own
    /// for its whole life: it never uses it and need not know it has it,
    /// and it may only query the job with it, not change its limits.
    pub fn join(name: &str, process: &impl AsRawHandle) -> io::Result<()> {
        let name = wide(name);
        // Query, terminate, read the security descriptor and wait, for the
        // owner, and nothing for anyone else.
        let sddl = wide("D:P(A;;0x12000C;;;OW)");
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: a NUL-terminated string and a place for the descriptor,
        // which LocalFree frees below.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: a NUL-terminated name and attributes that live through the
        // call. The handle it returns has every right whatever the
        // descriptor says, as a creator's does.
        let job = unsafe { CreateJobObjectW(&attributes, name.as_ptr()) };
        let made = io::Error::last_os_error();
        // SAFETY: the descriptor ConvertStringSecurityDescriptor made.
        unsafe { LocalFree(descriptor) };
        if job.is_null() {
            return Err(made);
        }
        // SAFETY: CreateJobObjectW returned a handle nothing else owns.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
                | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                | JOB_OBJECT_UILIMIT_EXITWINDOWS
                | JOB_OBJECT_UILIMIT_GLOBALATOMS
                | JOB_OBJECT_UILIMIT_HANDLES
                | JOB_OBJECT_UILIMIT_READCLIPBOARD
                | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
        };
        // SAFETY: a job handle and a struct of the size given.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicUIRestrictions,
                (&ui as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: two valid handles.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut theirs = std::ptr::null_mut();
        // SAFETY: valid handles, and a place for the value of the copy in
        // the other process, which that process owns from here on.
        let done = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                job.as_raw_handle(),
                process.as_raw_handle(),
                &mut theirs,
                JOB_OBJECT_QUERY,
                0,
                0,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process of the job `name` with `code`. `Ok(false)` when
    /// there is no such job, which is when none of its processes is left.
    pub fn terminate(name: &str, code: u32) -> io::Result<bool> {
        let name = wide(name);
        // SAFETY: a NUL-terminated name.
        let job: HANDLE = unsafe { OpenJobObjectW(JOB_OBJECT_TERMINATE, 0, name.as_ptr()) };
        if job.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                return Ok(false);
            }
            return Err(err);
        }
        // SAFETY: OpenJobObjectW returned a handle nothing else owns.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        // SAFETY: a job handle opened for termination.
        if unsafe { TerminateJobObject(job.as_raw_handle(), code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_job_can_be_opened_to_end_it_and_not_to_change_it() {
            let name = format!("enclo-sys-test-{}", std::process::id());
            let wide_name = wide(&name);
            // A child to put in the job: this test's own process would stay
            // in it for good.
            let mut child = std::process::Command::new("cmd")
                .args(["/c", "ping", "-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            join(&name, &child).unwrap();
            /// JOB_OBJECT_SET_ATTRIBUTES, from winnt.h.
            const SET_ATTRIBUTES: u32 = 0x0010;
            // SAFETY: a NUL-terminated name.
            let changing = unsafe { OpenJobObjectW(SET_ATTRIBUTES, 0, wide_name.as_ptr()) };
            assert!(
                changing.is_null(),
                "the job opened with the right to change it"
            );
            assert!(terminate(&name, 1).unwrap());
            child.wait().unwrap();
        }
    }
}

/// A process [`spawn_detached`] started.
pub struct Detached {
    #[cfg(unix)]
    child: std::process::Child,
    #[cfg(windows)]
    process: std::os::windows::io::OwnedHandle,
    #[cfg(windows)]
    pid: u32,
}

impl Detached {
    pub fn id(&self) -> u32 {
        #[cfg(unix)]
        return self.child.id();
        #[cfg(windows)]
        return self.pid;
    }

    /// How it ended, or `None` while it runs.
    pub fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        #[cfg(unix)]
        return self.child.try_wait();
        #[cfg(windows)]
        return windows_spawn::wait(&self.process, 0);
    }

    /// Waits for it to end.
    pub fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        return self.child.wait();
        #[cfg(windows)]
        return windows_spawn::wait(&self.process, u32::MAX)
            .map(|status| status.expect("an infinite wait ends with the process"));
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawHandle for Detached {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        self.process.as_raw_handle()
    }
}

/// Starts `command` apart from this process, as a daemon or a sandbox's
/// supervisor is started, with stdin from nowhere and stdout and stderr
/// appended to `log`.
///
/// On Unix it runs in a session of its own, so no signal meant for this
/// process's terminal reaches it, and it gets no descriptor but those three:
/// everything else is close-on-exec.
///
/// On Windows it runs in a process group of its own with no console
/// window, out of this process's Job object where that job allows it, so it
/// outlives, say, the SSH session that started it. And it inherits those
/// three handles and nothing else. std's `Command` hands a child every
/// inheritable handle of its parent, and a client of enclo holds some it
/// was given itself: the pipes of an SSH session, or of the harness that
/// runs `enclo mcp`. A daemon that kept them would keep their reader waiting
/// for their end until it exits. So the process is made here with
/// `CreateProcessW` and a list of the handles it may have. The program,
/// arguments, environment and directory are what `command` says.
///
/// With `job`, on Windows, it is made suspended, put in the named Job object
/// (see [`job::join`]) and only then let run, so whatever it starts is in
/// the job too. A process that cannot be put in it is ended and is an
/// error. Unix has no jobs, and ignores it.
pub fn spawn_detached(
    command: &mut std::process::Command,
    log: std::fs::File,
    job: Option<&str>,
) -> io::Result<Detached> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let _ = job;
        command.spawn().map(|child| Detached { child })
    }
    #[cfg(windows)]
    {
        windows_spawn::spawn(command, log, job)
    }
}

#[cfg(windows)]
mod windows_spawn {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::ExitStatusExt;
    use std::process::{Command, ExitStatus};
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    use super::Detached;

    /// One spawn at a time: the three handles are inheritable while it
    /// runs, and another spawn of this module must not take them.
    static SPAWNING: Mutex<()> = Mutex::new(());

    pub(super) fn wait(process: &OwnedHandle, millis: u32) -> io::Result<Option<ExitStatus>> {
        // SAFETY: a process handle the caller holds.
        match unsafe { WaitForSingleObject(process.as_raw_handle(), millis) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: as above, and a place for the code.
                if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(ExitStatus::from_raw(code)))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// A copy of `handle` that a child may inherit.
    fn inheritable(handle: HANDLE) -> io::Result<OwnedHandle> {
        let mut copy = std::ptr::null_mut();
        // SAFETY: valid handles and a place for the copy.
        let done = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                handle,
                GetCurrentProcess(),
                &mut copy,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: DuplicateHandle made it, and nothing else owns it.
        Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
    }

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    /// One argument quoted the way the C runtime and `CommandLineToArgvW`
    /// read it back.
    fn quote(arg: &OsStr, line: &mut Vec<u16>) {
        let units: Vec<u16> = arg.encode_wide().collect();
        let plain = !units.is_empty()
            && !units
                .iter()
                .any(|&u| u == b' ' as u16 || u == b'\t' as u16 || u == b'"' as u16);
        if plain {
            line.extend(units);
            return;
        }
        line.push(b'"' as u16);
        let mut backslashes = 0;
        for &unit in &units {
            if unit == b'\\' as u16 {
                backslashes += 1;
            } else {
                if unit == b'"' as u16 {
                    // Each backslash before a quote doubled, and the quote
                    // escaped.
                    line.extend(std::iter::repeat_n(b'\\' as u16, backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(unit);
        }
        // Backslashes before the closing quote doubled.
        line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
        line.push(b'"' as u16);
    }

    /// The environment block `command` asks for, or `None` for this
    /// process's own.
    fn environment(command: &Command) -> Option<Vec<u16>> {
        let changes: Vec<(OsString, Option<OsString>)> = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
            .collect();
        if changes.is_empty() {
            return None;
        }
        // Names compare without case on Windows.
        let upper = |key: &OsStr| key.to_string_lossy().to_uppercase();
        let mut vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        for (key, value) in changes {
            vars.retain(|(have, _)| upper(have) != upper(&key));
            if let Some(value) = value {
                vars.push((key, value));
            }
        }
        vars.sort_by_key(|(key, _)| upper(key));
        let mut block = Vec::new();
        for (key, value) in vars {
            block.extend(key.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        Some(block)
    }

    pub(super) fn spawn(
        command: &Command,
        log: std::fs::File,
        job: Option<&str>,
    ) -> io::Result<Detached> {
        let program = command.get_program().to_owned();
        let mut line = Vec::new();
        quote(&program, &mut line);
        for arg in command.get_args() {
            line.push(b' ' as u16);
            quote(arg, &mut line);
        }
        line.push(0);
        let program = wide(&program);
        let environment = environment(command);
        let directory = command.get_current_dir().map(|dir| wide(dir.as_os_str()));
        let null = std::fs::OpenOptions::new().read(true).open("NUL")?;

        let _spawning = SPAWNING.lock().unwrap_or_else(|p| p.into_inner());
        let stdin = inheritable(null.as_raw_handle())?;
        let stdout = inheritable(log.as_raw_handle())?;
        let stderr = inheritable(log.as_raw_handle())?;
        let handles: [HANDLE; 3] = [
            stdin.as_raw_handle(),
            stdout.as_raw_handle(),
            stderr.as_raw_handle(),
        ];

        let mut size = 0usize;
        // SAFETY: asks only for the size of a list of one attribute.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        // u64 words keep the list aligned.
        let mut list_buffer = vec![0u64; size.div_ceil(8)];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = list_buffer.as_mut_ptr().cast();
        // SAFETY: a buffer of the size asked for.
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            // SAFETY: the list was initialised above, and the handles live
            // until CreateProcessW returns.
            if unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(&handles),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: an all-zero STARTUPINFOEXW is valid once its size and
            // fields are set below.
            let mut info: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
            info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            info.StartupInfo.hStdInput = handles[0];
            info.StartupInfo.hStdOutput = handles[1];
            info.StartupInfo.hStdError = handles[2];
            info.lpAttributeList = list;
            let suspended = if job.is_some() { CREATE_SUSPENDED } else { 0 };
            let flags = EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_NEW_PROCESS_GROUP
                | CREATE_NO_WINDOW
                | suspended;
            let attempt = |flags: u32| {
                let mut line = line.clone();
                // SAFETY: an all-zero PROCESS_INFORMATION is valid for the
                // call to fill.
                let mut made: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
                // SAFETY: NUL-terminated strings, a mutable command line, an
                // environment block that ends with two NULs, and structs
                // that live through the call.
                let done = unsafe {
                    CreateProcessW(
                        program.as_ptr(),
                        line.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        flags,
                        environment
                            .as_ref()
                            .map_or(std::ptr::null(), |block| block.as_ptr().cast()),
                        directory
                            .as_ref()
                            .map_or(std::ptr::null(), |dir| dir.as_ptr()),
                        &info.StartupInfo,
                        &mut made,
                    )
                };
                if done == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: CreateProcessW made both handles, and this is
                // their one owner.
                let (process, thread) = unsafe {
                    (
                        OwnedHandle::from_raw_handle(made.hProcess),
                        OwnedHandle::from_raw_handle(made.hThread),
                    )
                };
                let made = Detached {
                    process,
                    pid: made.dwProcessId,
                };
                if let Some(job) = job {
                    // Not yet run a single instruction: in the job before it
                    // can start anything.
                    if let Err(e) = super::job::join(job, &made) {
                        // SAFETY: the process this function made.
                        unsafe { TerminateProcess(made.as_raw_handle(), 1) };
                        return Err(e);
                    }
                    // SAFETY: the process's first thread, made suspended.
                    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                        let err = io::Error::last_os_error();
                        // SAFETY: as above.
                        unsafe { TerminateProcess(made.as_raw_handle(), 1) };
                        return Err(err);
                    }
                }
                drop(thread);
                Ok(made)
            };
            match attempt(flags | CREATE_BREAKAWAY_FROM_JOB) {
                // A job that does not allow breaking away refuses the flag.
                Err(e) if e.raw_os_error() == Some(5) => attempt(flags),
                made => made,
            }
        })();
        // SAFETY: the list was initialised and is deleted once.
        unsafe { DeleteProcThreadAttributeList(list) };
        result
    }
}

/// A process held open by its handle, on Windows, so that what is checked
/// about it and what is done to it concern the same process, whatever
/// becomes of its id meanwhile.
#[cfg(windows)]
pub struct Process(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Process {
    /// Opens a process to look at it and to end it.
    pub fn open(pid: u32) -> io::Result<Process> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        };
        // SAFETY: no pointers.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a handle OpenProcess just made, which nothing else owns.
        Ok(Process(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(process)
        }))
    }

    /// Its command line, as it was started.
    pub fn command_line(&self) -> io::Result<String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;
        use windows_sys::Win32::Foundation::UNICODE_STRING;
        /// `ProcessCommandLineInformation`, from Windows 8.1 on.
        const COMMAND_LINE: i32 = 60;
        let mut size = 0u32;
        // SAFETY: asks only for the size.
        unsafe {
            NtQueryInformationProcess(
                self.0.as_raw_handle(),
                COMMAND_LINE,
                std::ptr::null_mut(),
                0,
                &mut size,
            )
        };
        if size == 0 {
            return Err(io::Error::other(
                "the process's command line could not be read",
            ));
        }
        // u64 words keep the buffer aligned for the UNICODE_STRING at its
        // start, whose buffer follows it.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: a buffer of at least `size` bytes.
        let status = unsafe {
            NtQueryInformationProcess(
                self.0.as_raw_handle(),
                COMMAND_LINE,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        };
        if status < 0 {
            return Err(io::Error::other(format!(
                "the process's command line could not be read: NTSTATUS {status:#x}"
            )));
        }
        // SAFETY: the call wrote a UNICODE_STRING at the start of the
        // buffer, whose characters are in the same buffer.
        let text = unsafe {
            let line = &*buffer.as_ptr().cast::<UNICODE_STRING>();
            std::slice::from_raw_parts(line.Buffer, usize::from(line.Length) / 2)
        };
        Ok(String::from_utf16_lossy(text))
    }

    /// Ends it at once with `code`.
    pub fn terminate(&self, code: u32) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::TerminateProcess;
        // SAFETY: a process handle this value holds.
        if unsafe { TerminateProcess(self.0.as_raw_handle(), code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Fills `buf` from the operating system's random source: `/dev/urandom`
/// on Unix, the system's preferred generator on Windows.
pub fn random(buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(buf)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
        };
        for chunk in buf.chunks_mut(u32::MAX as usize) {
            // SAFETY: a buffer of the length given, and the system's
            // generator, which needs no algorithm handle.
            let status = unsafe {
                BCryptGenRandom(
                    std::ptr::null_mut(),
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            };
            if status != 0 {
                return Err(io::Error::other(format!(
                    "the system's random source failed with status {status:#x}"
                )));
            }
        }
        Ok(())
    }
}
