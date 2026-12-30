use std::{path::PathBuf, process::ExitCode, sync::mpsc::channel};

use clap::Parser;
use restic_shared_fs::{
    FuseFS,
    vfs::{FilePolicy, Vfs},
};
use rustic_backend::BackendOptions;
use rustic_core::{CredentialOptions, Credentials, Repository, RepositoryOptions, RusticResult};

/// Mount a restic repository as a file system.
///
/// The current snapshot is mounted writable under `/current`; other snapshots
/// are mounted read-only under `/snapshots`.
#[derive(Debug, Parser)]
#[command(name = "restic-shared-fs", version, about)]
struct Cli {
    /// Path to the restic repository to mount.
    repository: PathBuf,

    /// Path where the repository is mounted.
    mountpoint: PathBuf,

    /// Password of the repository.
    ///
    /// If not given, the password is read from `RUSTIC_PASSWORD` or prompted
    /// for interactively.
    #[arg(long, env = "RUSTIC_PASSWORD", hide_env_values = true)]
    password: Option<String>,
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> RusticResult<()> {
    let repo = open_repository(&cli)?;
    let snapshot = latest_snapshot(&repo)?;
    let root = repo.node_from_snapshot_and_path(&snapshot, "")?;
    let base_dir = cli.repository.join("writefs");
    let vfs = Vfs::from_dir_node(repo, &root, base_dir)?;

    let fs = fuse_mt::FuseMT::new(FuseFS::new(vfs, FilePolicy::Read)?, 1);
    let session = fuse_mt::spawn_mount(fs, &cli.mountpoint, &[]).map_err(|err| {
        rustic_core::RusticError::with_source(
            rustic_core::ErrorKind::InputOutput,
            "Failed to mount the repository at `{mountpoint}`.",
            err,
        )
        .attach_context("mountpoint", cli.mountpoint.display().to_string())
    })?;
    let (tx, rx) = channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })
    .expect("Error setting Ctrl-C handler");
    // 3. Block the main thread until the signal arrives
    rx.recv().expect("Could not receive signal from channel");
    drop(session);

    Ok(())
}

/// Opens the repository given on the command line.
fn open_repository(cli: &Cli) -> RusticResult<Repository<rustic_core::IndexedFullStatus>> {
    let backends = BackendOptions::default()
        .repository(cli.repository.to_string_lossy().to_string())
        .to_backends()?;
    let options = RepositoryOptions::default().no_cache(true);
    let credentials = match &cli.password {
        Some(password) => Credentials::password(password),
        None => CredentialOptions::default().credentials()?.ok_or_else(|| {
            rustic_core::RusticError::new(
                rustic_core::ErrorKind::Credentials,
                "No repository password given. Pass `--password` or set `RUSTIC_PASSWORD`.",
            )
        })?,
    };
    Repository::new(&options, &backends)?
        .open(&credentials)?
        .to_indexed()
}

/// Returns the latest snapshot in the repository.
fn latest_snapshot(
    repo: &Repository<rustic_core::IndexedFullStatus>,
) -> RusticResult<rustic_core::repofile::SnapshotFile> {
    repo.get_all_snapshots()?
        .into_iter()
        .max_by_key(|snapshot| snapshot.time.clone())
        .ok_or_else(|| {
            rustic_core::RusticError::new(
                rustic_core::ErrorKind::InvalidInput,
                "Repository contains no snapshot to mount.",
            )
        })
}
