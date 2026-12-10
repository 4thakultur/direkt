//! Running the external tools media processing uses (7-Zip, FFmpeg):
//! finding them on the `PATH`, and running one with its output read piece
//! by piece, bounded, and stopped on shutdown.

use std::io;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Most bytes of one piece of standard output.
const MAX_LINE: usize = 8 * 1024;
/// Error output kept by default.
pub(super) const MAX_STDERR: usize = 64 * 1024;

/// The first of `names` found as an executable file on the `PATH`.
pub(super) fn find_program(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    names.iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|p| is_executable(p))
    })
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// A command with no input, its output piped, killed when dropped.
pub(super) fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

/// How a program ended, with (the start of) what it wrote to standard
/// error.
#[derive(Debug)]
pub(super) struct Exit {
    pub code: Option<i32>,
    pub stderr: String,
}

/// Why [`run`] stopped early.
#[derive(Debug)]
pub(super) enum Stop<E> {
    /// `cancel` fired.
    Cancelled,
    Io(io::Error),
    /// `on_line` failed.
    Rejected(E),
}

/// Run `command`, calling `on_line` for each piece of what it prints,
/// split at any of `breaks` (and every [`MAX_LINE`] bytes), and keeping the
/// first `max_stderr` bytes of its error output. Stops it when `cancel`
/// fires or `on_line` fails.
pub(super) async fn run<E>(
    mut command: Command,
    cancel: &CancellationToken,
    breaks: &[u8],
    max_stderr: usize,
    mut on_line: impl FnMut(&str) -> Result<(), E>,
) -> Result<Exit, Stop<E>> {
    let mut child = command.spawn().map_err(Stop::Io)?;
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let read_stdout = async {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut emit = |line: &mut Vec<u8>| {
            let text = String::from_utf8_lossy(line);
            let result = on_line(text.trim_end_matches(['\r', '\n'])).map_err(Stop::Rejected);
            line.clear();
            result
        };
        loop {
            let buf = reader.fill_buf().await.map_err(Stop::Io)?;
            if buf.is_empty() {
                if !line.is_empty() {
                    emit(&mut line)?;
                }
                return Ok::<(), Stop<E>>(());
            }
            let window = &buf[..buf.len().min(MAX_LINE - line.len())];
            let (used, ended) = match window.iter().position(|b| breaks.contains(b)) {
                Some(at) => {
                    line.extend_from_slice(&window[..at]);
                    (at + 1, true)
                }
                None => {
                    line.extend_from_slice(window);
                    (window.len(), line.len() >= MAX_LINE)
                }
            };
            reader.consume(used);
            if ended {
                emit(&mut line)?;
            }
        }
    };
    let work = async {
        let (lines, stderr) = tokio::join!(read_stdout, read_bounded(stderr, max_stderr));
        lines?;
        let status = child.wait().await.map_err(Stop::Io)?;
        Ok::<_, Stop<E>>(Exit {
            code: status.code(),
            stderr: stderr.map_err(Stop::Io)?,
        })
    };
    tokio::select! {
        result = work => result,
        () = cancel.cancelled() => Err(Stop::Cancelled),
    }
    // Dropping the child on error or cancellation kills it (`kill_on_drop`).
}

/// Read all of `reader`, keeping the first `max` bytes.
async fn read_bounded(reader: impl AsyncRead + Unpin, max: usize) -> io::Result<String> {
    let mut kept = Vec::new();
    let mut reader = BufReader::new(reader);
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            break;
        }
        let room = max.saturating_sub(kept.len());
        kept.extend_from_slice(&buf[..buf.len().min(room)]);
        let n = buf.len();
        reader.consume(n);
    }
    Ok(String::from_utf8_lossy(&kept).into_owned())
}
