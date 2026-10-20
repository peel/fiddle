use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) enum Bounded {
    Finished(Output),
    TimedOut,
    CancelledAfterSpawn,
}

#[derive(Debug)]
pub(crate) struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug)]
pub(crate) enum Capped {
    Finished(Captured),
    TimedOut,
    CancelledAfterSpawn,
}

const CHUNK: usize = 8192;

pub(crate) async fn run_bounded(
    command: &mut Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<Bounded> {
    command
        .stdin(match stdin {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn()?;
    let group = child.id();
    let pipe = child.stdin.take();

    let finished = async move {
        if let (Some(mut pipe), Some(bytes)) = (pipe, stdin) {
            use tokio::io::AsyncWriteExt;
            pipe.write_all(&bytes).await?;
            pipe.shutdown().await?;
        }
        child.wait_with_output().await
    };

    tokio::select! {
        _ = cancel.cancelled() => {
            reap(group);
            Ok(Bounded::CancelledAfterSpawn)
        },
        _ = tokio::time::sleep(timeout) => {
            reap(group);
            Ok(Bounded::TimedOut)
        },
        out = finished => out.map(Bounded::Finished),
    }
}

pub(crate) async fn run_capped(
    command: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
    cap: usize,
) -> std::io::Result<Capped> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn()?;
    let group = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let finished = async move {
        let (stdout, stderr) = tokio::try_join!(kept(stdout, cap), kept(stderr, cap))?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(Captured {
            status,
            truncated: stdout.1 || stderr.1,
            stdout: stdout.0,
            stderr: stderr.0,
        })
    };

    tokio::select! {
        _ = cancel.cancelled() => {
            reap(group);
            Ok(Capped::CancelledAfterSpawn)
        },
        _ = tokio::time::sleep(timeout) => {
            reap(group);
            Ok(Capped::TimedOut)
        },
        out = finished => out.map(Capped::Finished),
    }
}

async fn kept<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let Some(mut pipe) = pipe else {
        return Ok((Vec::new(), false));
    };
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; CHUNK];
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            return Ok((kept, truncated));
        }
        let room = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&chunk[..read.min(room)]);
        truncated |= read > room;
    }
}

#[cfg(unix)]
pub(crate) fn reap(group: Option<u32>) {
    if let Some(pid) = group {
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn reap(_group: Option<u32>) {}
