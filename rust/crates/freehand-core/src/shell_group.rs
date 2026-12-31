//! Keep a shell invocation and its descendants tied to the lifetime of the caller.
use std::io;
use tokio::process::{Child, Command};

pub(crate) struct ShellGroup {
    #[cfg(unix)]
    owner: Child,
}

impl ShellGroup {
    pub(crate) fn prepare(cmd: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::process::Stdio;

            // Establish the group *before* starting user code. The only writer is held by
            // Freehand, not the command. EOF works even on task abort, panic or SIGKILL.
            // Signal our own group, never a saved PID which could have been recycled.
            let owner = Command::new("/bin/sh")
                .env_clear()
                .args(["-c", "read -r finished || kill -KILL 0"])
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            cmd.process_group(owner.id().expect("new group leader") as i32);
            Ok(Self { owner })
        }
        #[cfg(not(unix))]
        {
            cmd.kill_on_drop(true);
            Ok(Self {})
        }
    }

    // Only successful completion of wait(), including a nonzero shell exit, releases
    // intentional background jobs. The control pipe is independent of their output.
    pub(crate) async fn finish(mut self) {
        #[cfg(unix)]
        {
            use tokio::io::AsyncWriteExt;
            if let Some(mut pipe) = self.owner.stdin.take() {
                let _ = pipe.write_all(b"done\n").await;
            }
            let _ = self.owner.wait().await;
        }
    }

    pub(crate) async fn terminate(mut self, child: &mut Child) {
        #[cfg(unix)]
        {
            // Explicit cancellation must also work if the whole group is suspended.
            // We still own the unreaped group leader, so its PID cannot have been reused.
            if let Some(pid) = self.owner.id() {
                unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            }
            let _ = self.owner.wait().await;
        }
        let _ = child.kill().await;
    }
}
