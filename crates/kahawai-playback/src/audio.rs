//! One whole-file audio render, supervised (HUB-19).
//!
//! The pipeline is `kahawai_media::audio_file`; this is the process around it.
//! It shares the remux worker's isolation (a GStreamer crash costs one track)
//! and its byte protocol, and nothing else: there is no playlist to wait for
//! and no viewer to pace against. The caller follows the output directory,
//! whose contract is `audio_file::LAYOUT` then `audio_file::AUDIO`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use kahawai_media::audio_file;

use crate::executor::{BlockingSource, ByteSource, serve_reads, short_socket_dir};

/// The hidden `audio-worker` subcommand.
#[derive(clap::Args, Debug)]
pub struct AudioWorkerArgs {
    pub socket: PathBuf,
    pub out_dir: PathBuf,
    pub size: u64,
    pub kbps: u32,
    /// See the guard in the runtime's `run_audio_worker`.
    #[arg(long)]
    pub supervisor_pid: Option<u32>,
}

/// Render `source` into `dir`, which must exist. Without a worker binary the
/// pipeline runs in this process, which is for tests. Dropping the future
/// kills the worker.
pub async fn render(
    worker_exe: Option<&Path>,
    dir: &Path,
    source: Arc<dyn ByteSource>,
    kbps: u32,
) -> Result<()> {
    let Some(exe) = worker_exe else {
        let source = BlockingSource::new(source, tokio::runtime::Handle::current());
        let dir = dir.to_path_buf();
        return tokio::task::spawn_blocking(move || {
            audio_file::render(Box::new(source), &dir, kbps)
        })
        .await
        .context("the audio render panicked")?;
    };
    let sockets = short_socket_dir()?;
    let socket = sockets.path().join("audio.sock");
    let listener = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("binding {}", socket.display()))?;
    let size = source.size();
    let log_path = dir.join("worker.log");
    let log = std::fs::File::create(&log_path)?;
    let mut child = tokio::process::Command::new(exe)
        .arg("audio-worker")
        .arg(&socket)
        .arg(dir)
        .arg(size.to_string())
        .arg(kbps.to_string())
        .arg("--supervisor-pid")
        .arg(std::process::id().to_string())
        .stdout(std::process::Stdio::from(log.try_clone()?))
        .stderr(std::process::Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning worker {}", exe.display()))?;
    let serving = async {
        let (conn, _) = listener.accept().await?;
        serve_reads(conn, source).await
    };
    tokio::pin!(serving);
    let mut read_error = None;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            served = &mut serving, if read_error.is_none() => {
                // The worker hung up (it has read enough), or the source did.
                // Either way its exit status is the verdict.
                read_error = Some(served.err());
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    if let Some(Some(error)) = read_error {
        return Err(error.context("reading the source for an audio render"));
    }
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    let tail: Vec<&str> = log.lines().rev().take(4).collect();
    anyhow::bail!(
        "audio worker {status}: {}",
        tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
    )
}
