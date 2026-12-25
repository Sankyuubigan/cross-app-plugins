//! Windows-часть демона: изолированный спавн и Job Object для aether/pt.

#[cfg(windows)]
pub mod win {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub const CREATE_NO_WINDOW: u32 = 0x08000000;

    /// Спавн без окна и без наследования лишних хендлов (демон non-elevated).
    pub fn spawn_isolated(cmd: &mut Command) -> Result<Child, String> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().map_err(|e| format!("spawn {:?}: {}", cmd.get_program(), e))
    }

    /// Дерево процессов aether: kill-on-close job (сироты pt/ не выживают).
    pub struct TreeChild {
        child: Child,
        job: HANDLE,
    }

    impl TreeChild {
        pub fn spawn(cmd: &mut Command) -> Result<Self, String> {
            let child = spawn_isolated(cmd)?;
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job == 0 {
                    return Err("CreateJobObjectW failed".into());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) == 0
                {
                    CloseHandle(job);
                    return Err("SetInformationJobObject failed".into());
                }
                if AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
                    CloseHandle(job);
                    return Err("AssignProcessToJobObject failed".into());
                }
                Ok(Self { child, job })
            }
        }

        pub fn id(&self) -> u32 {
            self.child.id()
        }

        pub fn is_alive(&mut self) -> bool {
            matches!(self.child.try_wait(), Ok(None))
        }

        pub fn kill_tree(&mut self) {
            if self.job == 0 {
                return;
            }
            unsafe {
                TerminateJobObject(self.job, 0);
            }
            let _ = self.child.wait();
            unsafe {
                CloseHandle(self.job);
            }
            self.job = 0;
        }
    }

    impl Drop for TreeChild {
        fn drop(&mut self) {
            self.kill_tree();
        }
    }
}

#[cfg(not(windows))]
pub mod win {
    use std::process::{Child, Command};

    pub fn spawn_isolated(cmd: &mut Command) -> Result<Child, String> {
        cmd.spawn().map_err(|e| format!("spawn {:?}: {}", cmd.get_program(), e))
    }

    /// Не-Windows: просто дочерний процесс (демон целевой платформы — Windows).
    pub struct TreeChild {
        child: Child,
    }

    impl TreeChild {
        pub fn spawn(cmd: &mut Command) -> Result<Self, String> {
            Ok(Self { child: spawn_isolated(cmd)? })
        }
        pub fn id(&self) -> u32 {
            self.child.id()
        }
        pub fn is_alive(&mut self) -> bool {
            matches!(self.child.try_wait(), Ok(None))
        }
        pub fn kill_tree(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Drop for TreeChild {
        fn drop(&mut self) {
            self.kill_tree();
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::win::TreeChild;
    use std::process::Command;
    use std::time::Duration;

    #[test]
    fn tree_child_kills_spawned_tree() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >NUL"]);
        let mut t = TreeChild::spawn(&mut cmd).expect("spawn cmd");
        std::thread::sleep(Duration::from_millis(500));
        t.kill_tree();
        let out = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq ping.exe"])
            .output()
            .expect("tasklist");
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(!s.contains("ping.exe"), "ping.exe пережил kill_tree: {}", s);
    }
}
