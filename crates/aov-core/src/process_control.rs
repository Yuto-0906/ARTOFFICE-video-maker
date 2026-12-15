use anyhow::Result;

#[cfg(windows)]
fn set_process_suspended(pid: u32, suspend: bool) -> Result<()> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD,
                THREADENTRY32,
            },
            Threading::{OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME},
        },
    };

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            anyhow::bail!(
                "スレッド一覧を取得できませんでした: {}",
                std::io::Error::last_os_error()
            );
        }
        let mut entry: THREADENTRY32 = zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        if suspend {
                            let _ = SuspendThread(thread);
                        } else {
                            let _ = ResumeThread(thread);
                        }
                        let _ = CloseHandle(thread);
                    }
                }
                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    Ok(())
}

#[cfg(unix)]
fn set_process_suspended(pid: u32, suspend: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    const SIGSTOP: i32 = 17;
    #[cfg(target_os = "macos")]
    const SIGCONT: i32 = 19;
    #[cfg(not(target_os = "macos"))]
    const SIGSTOP: i32 = 19;
    #[cfg(not(target_os = "macos"))]
    const SIGCONT: i32 = 18;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    let signal = if suspend { SIGSTOP } else { SIGCONT };
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Ok(());
    };
    let rc = unsafe { kill(pid_i32, signal) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        // Process already exited (ESRCH = 3).
        if err.raw_os_error() != Some(3) {
            anyhow::bail!("プロセスの状態変更に失敗しました: {err}");
        }
    }
    Ok(())
}

pub fn suspend_process(pid: u32) -> Result<()> {
    set_process_suspended(pid, true)
}

pub fn resume_process(pid: u32) -> Result<()> {
    set_process_suspended(pid, false)
}
