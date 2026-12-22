//! Subprocesses with explicit shutdown policies.
use std::{
    env,
    ffi::OsStr,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{Instant, sleep, timeout},
};

use crate::options::executable;

pub fn sibling(name: &str) -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let file_name = format!("{name}{}", env::consts::EXE_SUFFIX);
    let path = exe.with_file_name(&file_name);
    if path.is_file() {
        return Ok(path);
    }
    executable(name)
        .with_context(|| format!("Missing {file_name}. Build with cargo build --release --bins"))
}

#[cfg(windows)]
fn console_flags() -> u32 {
    use windows_sys::Win32::System::{Console::GetConsoleWindow, Threading::CREATE_NO_WINDOW};

    // A detached desktop bar must not create a console for every helper.
    if unsafe { GetConsoleWindow() }.is_null() {
        CREATE_NO_WINDOW
    } else {
        0
    }
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stderr(crate::output::child_stderr())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(console_flags());
    cmd
}

pub fn isolate_process_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        // CREATE_NEW_PROCESS_GROUP so Ctrl+C in the parent console does not
        // tear down workers before graceful cleanup runs.
        use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | console_flags());
    }
    cmd
}

#[cfg(unix)]
fn process_group_alive(pgid: rustix::process::Pid) -> bool {
    match rustix::process::test_kill_process_group(pgid) {
        Ok(()) => true,
        Err(rustix::io::Errno::SRCH) => false,
        Err(_) => true,
    }
}

#[cfg(windows)]
struct KillOnCloseJob {
    handle: usize,
}

#[cfg(windows)]
impl KillOnCloseJob {
    fn attach(child: &Child) -> Option<Self> {
        use std::mem::size_of;
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
        };

        let process = child.raw_handle()?;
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
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            if AssignProcessToJobObject(job, process) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self {
                handle: job as usize,
            })
        }
    }

    fn terminate(&self) {
        unsafe {
            let _ = windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle as _, 1);
        }
    }

    fn has_active_processes(&self) -> bool {
        use std::mem::size_of;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };

        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let ok = QueryInformationJobObject(
                self.handle as _,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut _,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            ok != 0 && info.ActiveProcesses > 0
        }
    }
}

#[cfg(windows)]
impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle as _);
        }
    }
}

/// Child process isolated into its own process group (Unix) or kill-on-close
/// Job Object (Windows) so descendant processes are reaped cleanly.
pub struct ProcessTree {
    child: Child,
    exited: bool,
    #[cfg(unix)]
    pgid: Option<rustix::process::Pid>,
    #[cfg(windows)]
    job: Option<KillOnCloseJob>,
}

impl ProcessTree {
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        isolate_process_group(cmd);
        let child = cmd.spawn()?;
        #[cfg(unix)]
        let pgid = child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id as i32));
        #[cfg(windows)]
        let job = KillOnCloseJob::attach(&child);
        Ok(Self {
            child,
            exited: false,
            #[cfg(unix)]
            pgid,
            #[cfg(windows)]
            job,
        })
    }

    pub fn has_exited(&self) -> bool {
        self.exited
    }

    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await;
        if status.is_ok() {
            self.exited = true;
            #[cfg(unix)]
            if let Some(pgid) = self.pgid
                && !process_group_alive(pgid)
            {
                self.pgid = None;
            }
        }
        status
    }

    async fn reap_child(&mut self, limit: Duration) {
        if !self.exited && timeout(limit, self.child.wait()).await.is_ok() {
            self.exited = true;
        }
    }

    pub async fn terminate(&mut self, grace: Duration) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            use rustix::process::{Signal, kill_process_group};
            let _ = kill_process_group(pgid, Signal::TERM);
            let deadline = Instant::now() + grace;
            if !self.exited
                && tokio::time::timeout_at(deadline, self.child.wait())
                    .await
                    .is_ok()
            {
                self.exited = true;
            }
            while Instant::now() < deadline && process_group_alive(pgid) {
                sleep(Duration::from_millis(25)).await;
            }
            if self.exited && !process_group_alive(pgid) {
                self.pgid = None;
                return;
            }
        }
        #[cfg(windows)]
        let (child_wait, group_wait) = (grace, grace.min(Duration::from_secs(2)));
        #[cfg(not(windows))]
        let (child_wait, group_wait) = (Duration::from_secs(1), Duration::from_millis(500));
        self.force_kill(child_wait, group_wait).await;
    }

    pub async fn kill(&mut self) {
        self.force_kill(Duration::from_secs(1), Duration::from_millis(500))
            .await;
    }

    async fn force_kill(&mut self, child_wait: Duration, group_wait: Duration) {
        #[cfg(unix)]
        {
            use rustix::process::{Signal, kill_process_group};
            let pgid = self.pgid.take();
            if let Some(pgid) = pgid {
                let _ = kill_process_group(pgid, Signal::KILL);
            }
            if !self.exited {
                let _ = self.child.start_kill();
                self.reap_child(child_wait).await;
            }
            if let Some(pgid) = pgid {
                let deadline = Instant::now() + group_wait;
                while Instant::now() < deadline && process_group_alive(pgid) {
                    sleep(Duration::from_millis(25)).await;
                }
            }
        }
        #[cfg(windows)]
        {
            let job = self.job.take();
            if let Some(job) = &job {
                job.terminate();
            } else if !self.exited {
                let _ = self.child.start_kill();
            }
            self.reap_child(child_wait).await;
            if let Some(job) = job {
                let deadline = Instant::now() + group_wait;
                while Instant::now() < deadline && job.has_active_processes() {
                    sleep(Duration::from_millis(25)).await;
                }
                drop(job);
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (child_wait, group_wait);
            if !self.exited {
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
                self.exited = true;
            }
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        drop(self.job.take());
        if !self.exited {
            let _ = self.child.start_kill();
        }
    }
}

pub async fn output(cmd: &mut Command, limit: Duration) -> Result<Vec<u8>> {
    let name = cmd.as_std().get_program().to_string_lossy().into_owned();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut tree = ProcessTree::spawn(cmd).with_context(|| format!("Starting {name}"))?;
    let mut stdout = tree
        .child
        .stdout
        .take()
        .with_context(|| format!("Missing {name} stdout"))?;
    let mut stderr = tree
        .child
        .stderr
        .take()
        .with_context(|| format!("Missing {name} stderr"))?;

    let read_out = async move {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).await?;
        Ok::<Vec<u8>, std::io::Error>(buf)
    };
    let drain_err = async move {
        let mut sink = tokio::io::sink();
        tokio::io::copy(&mut stderr, &mut sink).await?;
        Ok::<(), std::io::Error>(())
    };

    let result = timeout(limit, async {
        tokio::try_join!(read_out, drain_err, tree.wait())
    })
    .await;

    let (bytes, (), status) = match result {
        Ok(res) => res.with_context(|| format!("Running {name}"))?,
        Err(elapsed) => {
            tree.kill().await;
            return Err(anyhow::Error::from(elapsed).context(format!("{name} timed out")));
        }
    };
    ensure!(status.success(), "{name} exited with {status}");
    Ok(bytes)
}

pub async fn run(program: &str, args: &[&str]) -> Result<String> {
    let bytes = output(command(program).args(args), Duration::from_secs(3)).await?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

pub struct Worker {
    pub child: Child,
    pub writer: Option<ChildStdin>,
    pub reader: Lines<BufReader<ChildStdout>>,
}

impl Worker {
    pub fn start<'a>(name: &str, args: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        Self::spawn(name, args, true)
    }

    pub fn start_graceful<'a>(name: &str, args: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        Self::spawn(name, args, false)
    }

    fn spawn<'a>(
        name: &str,
        args: impl IntoIterator<Item = &'a str>,
        kill_on_drop: bool,
    ) -> Result<Self> {
        let mut cmd = command(sibling(name)?);
        cmd.args(args)
            .kill_on_drop(kill_on_drop)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        isolate_process_group(&mut cmd);
        let mut child = cmd.spawn().with_context(|| format!("Starting {name}"))?;
        let writer = child.stdin.take();
        let reader = BufReader::new(child.stdout.take().context("Missing worker output")?).lines();
        Ok(Self {
            child,
            writer,
            reader,
        })
    }

    pub fn stdin(&mut self) -> Result<&mut ChildStdin> {
        self.writer.as_mut().context("Worker stdin closed")
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub async fn expect(&mut self, expected: &str) -> Result<()> {
        let line = timeout(Duration::from_secs(2), self.reader.next_line())
            .await
            .context("Wayland input timed out")??;
        ensure!(
            line.as_deref() == Some(expected),
            "Wayland input worker closed"
        );
        Ok(())
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub async fn input(&mut self, event: serde_json::Value) -> Result<()> {
        timeout(
            Duration::from_secs(2),
            self.stdin()?.write_all(format!("{event}\n").as_bytes()),
        )
        .await??;
        self.expect("ok").await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn output_kills_and_reaps_timed_out_process_group() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("child.pid");
        let mut cmd = command("sh");
        cmd.args([
            "-c",
            "sleep 30 & echo $! > \"$1\"; wait",
            "sh",
            pid_file.to_str().context("pid file path")?,
        ]);

        let err = output(&mut cmd, Duration::from_millis(250))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(
            err.chain()
                .any(|cause| cause.is::<tokio::time::error::Elapsed>()),
            "expected Elapsed in error chain: {err:#}"
        );

        let raw_pid: i32 = fs::read_to_string(&pid_file)?.trim().parse()?;
        let child_pid = rustix::process::Pid::from_raw(raw_pid).context("valid pid")?;
        let alive = rustix::process::test_kill_process(child_pid).is_ok();
        if alive {
            let _ = rustix::process::kill_process(child_pid, rustix::process::Signal::KILL);
        }
        assert!(
            !alive,
            "grandchild process {raw_pid} survived process::output timeout"
        );
        Ok(())
    }
}
