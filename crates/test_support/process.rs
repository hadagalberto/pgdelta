//! Bounded subprocess capture for integration tests.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

pub fn output(command: &mut Command) -> io::Result<Output> {
    let deadline = Instant::now() + TIMEOUT;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = capture(
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing stdout"))?,
    );
    let stderr = capture(
        child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing stderr"))?,
    );
    let status = wait_until(&mut child, deadline)?;
    Ok(Output {
        status,
        stdout: receive(&stdout, deadline)?,
        stderr: receive(&stderr, deadline)?,
    })
}

#[allow(dead_code)] // Only the CLI broken-pipe test needs a status without capture.
pub fn wait(child: &mut Child) -> io::Result<ExitStatus> {
    wait_until(child, Instant::now() + TIMEOUT)
}

fn wait_until(child: &mut Child, deadline: Instant) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.try_wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "subprocess timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn capture(stream: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let result = stream
            .take(MAX_OUTPUT_BYTES + 1)
            .read_to_end(&mut buffer)
            .and_then(|size| {
                if size as u64 > MAX_OUTPUT_BYTES {
                    Err(io::Error::other("subprocess output exceeded 4 MiB"))
                } else {
                    Ok(buffer)
                }
            });
        let _ = send.send(result);
    });
    receive
}

fn receive(capture: &Receiver<io::Result<Vec<u8>>>, deadline: Instant) -> io::Result<Vec<u8>> {
    capture
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(io::Error::other)?
}
