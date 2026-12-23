//! The everything binary: all modules, every subcommand, all-in-one —
//! the dev-box workhorse and the compatibility surface for existing
//! scripts. Deployments that want lean per-module binaries build
//! `kahawai-hub` / `kahawai-mediahost` / `kahawai-transcoder` instead.

use std::path::PathBuf;

use anyhow::{Context, Result};

/// What this binary can run, and the doctor rows only it can produce:
/// the OCR tier lives behind the hub crate, so a build without the hub
/// has no way to ask whether Tesseract is usable.
const ROLES: Roles = Roles::all();
const HUB_ROLES: Roles = Roles {
    hub: true,
    mediahost: false,
    transcoder: false,
    local_encode: false,
};
const MEDIAHOST_ROLES: Roles = Roles {
    hub: false,
    mediahost: true,
    transcoder: false,
    local_encode: false,
};
const TRANSCODER_ROLES: Roles = Roles {
    hub: false,
    mediahost: false,
    transcoder: true,
    local_encode: false,
};

fn ocr_rows() -> Vec<kahawai_media::doctor::Check> {
    #[cfg(feature = "ocr")]
    {
        vec![kahawai_hub::ocr::doctor_check()]
    }
    #[cfg(not(feature = "ocr"))]
    {
        Vec::new()
    }
}
use clap::{Parser, Subcommand};
use kahawai_runtime::{Roles, WorkerArgs};

#[derive(Parser)]
#[command(
    name = "kahawai",
    version,
    about = "Self-hosted media streaming server"
)]
struct Cli {
    /// Path to the TOML config file. Default: ./kahawai.toml, else
    /// $XDG_CONFIG_HOME/kahawai/kahawai.toml for non-system users.
    /// Env overrides: KAHAWAI_<SECTION>__<KEY>.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // one value per process; size is noise
enum Cmd {
    /// Run hub, mediahost, and transcoder in a single process.
    AllInOne {
        /// As `hub --web-dir`.
        #[arg(long, value_name = "DIR")]
        web_dir: Option<PathBuf>,
    },
    /// Run the hub (the module clients talk to).
    Hub {
        /// Serve /app/ from this directory instead of the bundle embedded at
        /// build time — a web UI can then be rebuilt without rebuilding
        /// Kahawai. Point it at a Vite `dist`; live editing is Vite's own dev
        /// server with `/api` proxied here.
        #[arg(long, value_name = "DIR")]
        web_dir: Option<PathBuf>,
        #[command(subcommand)]
        cmd: Option<HubCmd>,
    },
    /// Run a mediahost (announces collections from local disks).
    Mediahost,
    /// Run a transcoder.
    Transcoder,
    /// Check the environment: GStreamer inventory, directories, clock (OPS-3).
    Doctor {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
        /// OPS-9: also TIME this box's decoders against the reference
        /// clip, which the other checks are too cheap to do. Seconds,
        /// not milliseconds — hence opt-in.
        #[arg(long)]
        calibrate: bool,
        /// Write the demotions this box needs into its own config
        /// (implies --calibrate). Additive and idempotent: it never
        /// removes an entry a human put there.
        #[arg(long)]
        fix: bool,
    },
    /// Find the intro and end credits of a season's episodes.
    Intro {
        /// A season directory, or the episode files themselves.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
        /// Anime ordering: match credits by fingerprint before falling back to
        /// black frames, as intro-skipper does for anime.
        #[arg(long)]
        anime: bool,
        /// Skip the silence and keyframe refinement of a segment's end.
        #[arg(long)]
        no_refine: bool,
        /// Print one file's raw Chromaprint points instead of analyzing:
        /// the comparison rig's input, and what `fpcalc -raw` prints.
        #[arg(long)]
        fingerprint: bool,
        /// Window for --fingerprint, in seconds ("START:END").
        #[arg(long, value_name = "START:END", default_value = "0:60")]
        window: String,
    },
    /// Internal: per-session pipeline worker, spawned by the hub (§1.1
    /// crash isolation). Reads source bytes from the parent's socket.
    #[command(hide = true)]
    RemuxWorker(WorkerArgs),
    /// Internal: one whole-file audio render, spawned by the hub.
    #[command(hide = true)]
    AudioWorker(kahawai_runtime::AudioWorkerArgs),
    /// HUB-36: measure encoders into a cache file, then exit.
    #[command(hide = true)]
    Benchmark {
        #[arg(long)]
        cache: PathBuf,
        /// Measure only this element (one per process: a crash costs
        /// one measurement, not the rest of the run).
        #[arg(long)]
        only: Option<String>,
        /// Measure the GL tone-map segment.
        #[arg(long)]
        tonemap: bool,
    },
}

#[derive(Subcommand)]
enum HubCmd {
    /// Create the first administrator through the hub's private local socket.
    InitAdmin,
    /// Overwrite a user's password (reads the new password from stdin).
    ResetPassword { username: String },
    /// Snapshot the hub (OPS-5) — database, PKI, subtitles, config —
    /// without stopping it. Image and provider caches are left out: a
    /// running hub fetches those again.
    Backup { dest: PathBuf },
    /// Restore a snapshot into this hub's data dir. Stop the hub first.
    Restore {
        src: PathBuf,
        /// Replace an existing database.
        #[arg(long)]
        force: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    kahawai_runtime::init_tracing();
    let cli = Cli::parse();
    let (cfg, config_used) = kahawai_runtime::load_config(cli.config.as_deref())?;

    match &cli.command {
        Cmd::AllInOne { .. } => {
            let transcoder = cfg.all_in_one.transcoder;
            kahawai_runtime::startup_checks(
                &cfg,
                Roles {
                    transcoder,
                    local_encode: transcoder,
                    ..ROLES
                },
                ocr_rows(),
            )?
        }
        Cmd::Hub { cmd: None, .. } => kahawai_runtime::startup_checks(&cfg, HUB_ROLES, ocr_rows())?,
        Cmd::Mediahost => kahawai_runtime::startup_checks(&cfg, MEDIAHOST_ROLES, Vec::new())?,
        Cmd::Transcoder => kahawai_runtime::startup_checks(&cfg, TRANSCODER_ROLES, Vec::new())?,
        _ => {}
    }
    // clap parses `--web-dir` for every `hub` invocation and only the one that
    // RUNS the hub can act on it. Saying so beats discarding it in silence.
    if let Cmd::Hub {
        cmd: Some(_),
        web_dir: Some(_),
    } = &cli.command
    {
        anyhow::bail!("--web-dir applies to `kahawai hub`, not to its subcommands");
    }
    match cli.command {
        Cmd::Hub { cmd: None, web_dir } => kahawai::run_hub(cfg.hub, config_used, web_dir).await,
        Cmd::Hub {
            cmd: Some(HubCmd::InitAdmin),
            ..
        } => kahawai::init_admin(cfg.hub).await,
        Cmd::Hub {
            cmd: Some(HubCmd::ResetPassword { username }),
            ..
        } => kahawai::reset_password(cfg.hub, &username).await,
        Cmd::Hub {
            cmd: Some(HubCmd::Backup { dest }),
            ..
        } => {
            let m = kahawai_hub::backup::backup(&cfg.hub.data_dir, config_used.as_deref(), &dest)
                .await?;
            println!(
                "snapshot written to {}\n  databases  {:.1} MB\n  subtitles  {} files, {:.1} MB\n  pki        {}\n  config     {}",
                dest.display(),
                (m.db_bytes + m.mediadb_bytes.unwrap_or(0)) as f64 / 1e6,
                m.subtitle_files,
                m.subtitle_bytes as f64 / 1e6,
                if m.has_pki { "included" } else { "absent" },
                if m.has_config { "included" } else { "absent" },
            );
            Ok(())
        }
        Cmd::Hub {
            cmd: Some(HubCmd::Restore { src, force }),
            ..
        } => {
            let m = kahawai_hub::backup::restore(&src, &cfg.hub.data_dir, force).await?;
            println!(
                "restored a snapshot taken at {} (kahawai {}) into {}",
                m.taken_at,
                m.kahawai_version,
                cfg.hub.data_dir.display()
            );
            Ok(())
        }
        Cmd::Mediahost => kahawai_mediahostd::run_mediahost(cfg.mediahost).await,
        Cmd::Doctor {
            json,
            calibrate,
            fix,
        } => kahawai_runtime::doctor(
            &cfg,
            ROLES,
            ocr_rows(),
            json,
            calibrate,
            fix,
            config_used.as_deref(),
        ),
        Cmd::Intro {
            paths,
            fingerprint: true,
            window,
            ..
        } => {
            let (start, end) = window
                .split_once(':')
                .context("--window takes START:END in seconds")?;
            // Exactly one FILE: silently fingerprinting paths[0] of several
            // looked like all of them, and a directory reached the decoder
            // as if it were media.
            let [path] = paths.as_slice() else {
                anyhow::bail!("--fingerprint takes exactly one file");
            };
            anyhow::ensure!(
                path.is_file(),
                "--fingerprint takes a file, not a directory"
            );
            kahawai_intro::print_fingerprint(path, (start.parse()?, end.parse()?))
        }
        Cmd::Intro {
            paths,
            json,
            anime,
            no_refine,
            ..
        } => kahawai_intro::run(
            &paths,
            &kahawai_intro::season::Config {
                anime,
                adjust_on_silence: !no_refine,
                snap_to_keyframe: !no_refine,
                ..Default::default()
            },
            json,
        ),
        Cmd::RemuxWorker(w) => kahawai_runtime::run_remux_worker(&cfg, w),
        Cmd::AudioWorker(w) => kahawai_runtime::run_audio_worker(&cfg, w),
        Cmd::Benchmark {
            cache,
            only,
            tonemap,
        } => kahawai_runtime::run_benchmark(&cfg, cache, only, tonemap),
        Cmd::Transcoder => kahawai_transcoderd::run_transcoder(&cfg).await,
        Cmd::AllInOne { web_dir } => kahawai::run_all_in_one(cfg, config_used, web_dir).await,
    }
}
