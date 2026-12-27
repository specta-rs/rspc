mod diff;

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser};
use tempfile::{TempDir, TempPath};
use walkdir::WalkDir;

#[derive(Parser)]
#[command(bin_name = "cargo rspc")]
enum Cli {
    /// Compare a fresh export with the entire bindings directory, read-only.
    Check(Export),
    /// Compare a base contract against a saved head or a fresh generator.
    Diff(diff::Diff),
    /// Rebuild, publish bindings and restart the server on source changes.
    Dev {
        #[command(flatten)]
        export: Export,
        /// Executable built by the generator. Started directly without arguments.
        #[arg(long)]
        server: PathBuf,
        /// Input file or directory to poll. Repeat for additional inputs.
        #[arg(long, required = true)]
        watch: Vec<PathBuf>,
    },
}

#[derive(Args)]
struct Export {
    /// Directory owned entirely by the generator. Dev removes stale files.
    out: PathBuf,
    /// Command and arguments to generate all files in RSPC_OUT_DIR.
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

fn main() -> Result<ExitCode> {
    // Cargo passes the subcommand name as argv[1].
    let mut args = env::args_os();
    if env::args_os().nth(1).is_some_and(|arg| arg == "rspc") {
        args.next();
    }
    match Cli::parse_from(args) {
        Cli::Check(export) => {
            let stage = tempfile::tempdir()?;
            ensure!(
                !export.generate(stage.path(), false)?,
                "bindings are out of date"
            );
            Ok(ExitCode::SUCCESS)
        }
        Cli::Diff(diff) => Ok(diff.run().unwrap_or_else(|error| {
            eprintln!("error: {error:#}");
            ExitCode::from(2)
        })),
        Cli::Dev {
            export,
            server,
            watch,
        } => dev(export, server, watch).map(|()| ExitCode::SUCCESS),
    }
}

type Files = BTreeMap<PathBuf, SystemTime>;

fn files(root: &Path) -> Result<Files> {
    let mut files = Files::new();
    for entry in WalkDir::new(root).follow_root_links(false) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        ensure!(
            entry.file_type().is_file(),
            "expected a regular file: {}",
            entry.path().display()
        );
        files.insert(
            entry.path().strip_prefix(root)?.to_owned(),
            entry.metadata()?.modified()?,
        );
    }
    Ok(files)
}

fn run_generator(command: &[OsString], stage: &Path, stdout: Stdio) -> Result<()> {
    let (program, args) = command.split_first().context("missing generator command")?;
    let status = Command::new(program)
        .args(args)
        .env("RSPC_OUT_DIR", stage)
        .stdout(stdout)
        .status()
        .context("running generator")?;
    ensure!(status.success(), "generator failed ({status})");
    ensure!(stage.is_dir(), "generator removed staging directory");
    Ok(())
}

impl Export {
    fn generate(&self, stage: &Path, publish: bool) -> Result<bool> {
        run_generator(&self.command, stage, Stdio::inherit())?;
        let generated = files(stage)?;
        ensure!(!generated.is_empty(), "generator produced no bindings");
        let mut current = match self.out.symlink_metadata() {
            Ok(meta) if meta.is_dir() => files(&self.out)?,
            Ok(_) => bail!("expected a directory: {}", self.out.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Files::new(),
            Err(e) => return Err(e.into()),
        };
        let mut dirty = false;
        for path in generated.keys() {
            let new = stage.join(path);
            let old = self.out.join(path);
            let change = match current.remove(path) {
                None => "missing",
                Some(_) if fs::read(&old)? != fs::read(&new)? => "changed",
                Some(time) => {
                    if publish {
                        fs::File::options()
                            .write(true)
                            .open(new)?
                            .set_modified(time)?;
                    }
                    continue;
                }
            };
            eprintln!("{change} {}", old.display());
            dirty = true;
        }
        for path in current.keys() {
            eprintln!("stale {}", self.out.join(path).display());
        }
        Ok(dirty || !current.is_empty())
    }

    fn rebuild(&self, binary: &Path, server: &mut Server) -> Result<()> {
        let out = &self.out;
        let stage = TempDir::new_in(out.parent().context("missing output parent")?)?;
        let new = stage.path().join("new");
        let old = stage.path().join("old");
        fs::create_dir(&new)?;
        let changed = self.generate(&new, true)?;

        // Keep the previous executable runnable even when Cargo replaces its binary.
        let next = tempfile::Builder::new()
            .suffix(env::consts::EXE_SUFFIX)
            .tempfile_in(binary.parent().context("missing server parent")?)?
            .into_temp_path();
        fs::copy(binary, &next).with_context(|| format!("copying {}", binary.display()))?;
        let backup = changed && out.try_exists()?;
        if backup {
            fs::rename(out, &old)?;
        }
        // Keep the backup until both the directory swap and spawn have succeeded.
        let install = || -> Result<()> {
            if changed {
                fs::rename(&new, out)?;
            }
            server.start(next)
        };
        if let Err(error) = install() {
            let restore = || -> Result<()> {
                if changed && !new.try_exists()? {
                    fs::rename(out, &new)?;
                }
                if backup {
                    fs::rename(&old, out)?;
                }
                Ok(())
            };
            restore()
                .with_context(|| format!("rollback failed, retained {}", stage.keep().display()))?;
            if let (None, Some(previous)) = (&server.child, &server.binary) {
                let child = Command::new(previous)
                    .spawn()
                    .context("restarting previous server")?;
                server.child = Some(child);
            }
            return Err(error);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Server {
    child: Option<Child>,
    binary: Option<TempPath>,
}

impl Server {
    fn start(&mut self, next: TempPath) -> Result<()> {
        self.stop()?;
        self.child = Some(Command::new(&next).spawn().context("starting new server")?);
        self.binary = Some(next);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(child) = &mut self.child {
            child.kill()?;
            child.wait()?;
            self.child = None;
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn dev(mut export: Export, binary: PathBuf, watch: Vec<PathBuf>) -> Result<()> {
    let out = env::current_dir()?.join(&export.out);
    let name = out
        .file_name()
        .context("expected a dedicated output directory")?;
    let parent = out.parent().context("missing output parent")?;
    fs::create_dir_all(parent)?;
    export.out = parent.canonicalize()?.join(name);
    ensure!(
        !env::current_dir()?.starts_with(&export.out),
        "cannot replace working directory"
    );
    for path in &watch {
        let path = path.canonicalize()?;
        ensure!(
            !path.starts_with(&export.out) && !export.out.starts_with(path),
            "watch inputs and output must be separate"
        );
    }

    static STOP: AtomicBool = AtomicBool::new(false);
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))?;
    let mut server = Server::default();
    let mut last = None;
    while !STOP.load(Ordering::Relaxed) {
        let snapshot = watch
            .iter()
            .map(|path| files(path))
            .collect::<Result<Vec<_>>>();
        match snapshot {
            Ok(snapshot) if last.as_ref() != Some(&snapshot) => {
                last = Some(snapshot);
                if let Err(error) = export.rebuild(&binary, &mut server) {
                    eprintln!("rspc: {error:#}");
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("rspc: {error:#}"),
        }
        thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}
