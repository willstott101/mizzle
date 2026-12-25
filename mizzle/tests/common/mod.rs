#![allow(dead_code, unused_imports, unused_macros)]

use anyhow::{anyhow, bail, Result};
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use mizzle::backend::StorageBackend;
use mizzle::traits::RepoAccess;
use std::ffi::OsStr;
use std::path::{Path as FsPath, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Once};
use std::{fs, thread};

use tempfile::{tempdir, TempDir};

// ─── ReadySignal ─────────────────────────────────────────────────────────────
//
// One-shot signalling primitive for test infrastructure.  A background task
// (server, proxy, …) sends [`ReadySender::signal`] once it is ready; the test
// thread blocks on [`ReadyReceiver::wait`].
//
// Servers that bind their `TcpListener` *before* spawning a thread do not need
// this — the bound port is the readiness guarantee (see `axum_server`).  Use
// `ReadySignal` when the readiness event happens *inside* the spawned task.

/// Sending half of a [`ready_signal`] pair.
pub struct ReadySender(std::sync::mpsc::SyncSender<()>);

/// Receiving half of a [`ready_signal`] pair.
pub struct ReadyReceiver(std::sync::mpsc::Receiver<()>);

/// Create a one-shot readiness signal.
pub fn ready_signal() -> (ReadySender, ReadyReceiver) {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    (ReadySender(tx), ReadyReceiver(rx))
}

impl ReadySender {
    /// Signal that the background task is ready.  Consumes `self` so it can
    /// only be called once.
    pub fn signal(self) {
        let _ = self.0.send(());
    }
}

impl ReadyReceiver {
    /// Block until the sender calls [`ReadySender::signal`] or is dropped
    /// (e.g. the background task panicked before becoming ready).
    pub fn wait(self) {
        let _ = self.0.recv();
    }
}

/// Generate a test for each backend (FsGitoxide and FsGitCli).
///
/// The body receives a `make_server` closure: `fn(Config) -> ServerHandle`.
#[macro_export]
macro_rules! dual_backend_test {
    ($name:ident, $body:expr) => {
        paste::paste! {
            #[test]
            fn [< $name _gitoxide >]() -> anyhow::Result<()> {
                let make_server = |config: common::Config| common::axum_server(config);
                $body(make_server)
            }

            #[test]
            fn [< $name _git_cli >]() -> anyhow::Result<()> {
                let make_server = |config: common::Config| {
                    common::axum_server_with_backend(
                        config,
                        mizzle::backend::fs_git_cli::FsGitCli,
                    )
                };
                $body(make_server)
            }
        }
    };
}

/// Generate a test for each backend, passing the backend directly to the body.
///
/// Use this for tests that need a custom [`RepoAccess`] impl and call
/// [`axum_access_server_with_backend`] themselves.
#[macro_export]
macro_rules! dual_backend_access_test {
    ($name:ident, $body:expr) => {
        paste::paste! {
            #[test]
            fn [< $name _gitoxide >]() -> anyhow::Result<()> {
                $body(mizzle::backend::fs_gitoxide::FsGitoxide)
            }

            #[test]
            fn [< $name _git_cli >]() -> anyhow::Result<()> {
                $body(mizzle::backend::fs_git_cli::FsGitCli)
            }
        }
    };
}

/// Like [`dual_backend_access_test!`] but for the SQL backend only.
///
/// The body receives a `SqlBackend`.  A tokio runtime is active for the
/// duration of the test (required by sqlx).  Gated behind `feature = "sql"`.
#[cfg(feature = "sql")]
#[macro_export]
macro_rules! sql_backend_access_test {
    ($name:ident, $body:expr) => {
        paste::paste! {
            #[test]
            fn [< $name _sql >]() -> anyhow::Result<()> {
                let rt = tokio::runtime::Runtime::new().unwrap();
                let _guard = rt.enter();
                let repo_tmp = common::temprepo()?;
                let backend = common::sql_backend_from_fs(&repo_tmp.path());
                $body(backend)
            }
        }
    };
}

pub struct TempRepo {
    dir: TempDir,
}

impl TempRepo {
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("temprepo.git")
    }
}

pub fn temprepo() -> Result<TempRepo> {
    let dir = tempdir()?;
    let repo = TempRepo { dir };

    create_bare_repo_with_refs(&repo.path())?;

    Ok(repo)
}

/// Returns a completely empty bare repo — no commits, no refs.
/// Use this to test first-push scenarios (exercises `ofs-delta` capability advertisement).
pub fn bare_empty_repo() -> Result<TempRepo> {
    let dir = tempdir()?;
    let repo = TempRepo { dir };
    fs::create_dir_all(repo.path())?;
    _run_git(repo.path().as_path(), ["init", "--bare"])?;
    Ok(repo)
}

/// Returns a bare repo whose HEAD commit contains a single large text file (~12 KB).
/// Use this to test thin-pack pushes: cloning and then pushing a modified version of
/// the large file causes git to emit a REF_DELTA against the existing server-side blob,
/// exercising the thin-pack resolver used by `quarantine_pack`.
pub fn temprepo_with_large_file() -> Result<TempRepo> {
    let dir = tempdir()?;
    let repo = TempRepo { dir };
    create_bare_repo_with_large_file(&repo.path())?;
    Ok(repo)
}

fn create_bare_repo_with_large_file(bare_dir: &FsPath) -> Result<()> {
    if bare_dir.exists() {
        bail!(
            "Target bare repo path already exists: {}",
            bare_dir.display()
        );
    }
    let parent = bare_dir
        .parent()
        .ok_or(anyhow!("bare_dir must have a parent directory"))?;
    fs::create_dir_all(parent)?;

    let work_dir: PathBuf = parent.join(format!(
        ".work_{}",
        bare_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo")
    ));
    if work_dir.exists() {
        fs::remove_dir_all(&work_dir)?;
    }
    fs::create_dir_all(&work_dir)?;

    _run_git(&work_dir, ["init", "-b", "main"])?;
    _run_git(&work_dir, ["config", "user.name", "Example Bot"])?;
    _run_git(&work_dir, ["config", "user.email", "bot@example.invalid"])?;
    _run_git(&work_dir, ["config", "commit.gpgsign", "false"])?;
    _run_git(&work_dir, ["config", "core.autocrlf", "false"])?;
    _run_git(&work_dir, ["config", "core.filemode", "false"])?;

    // 500 lines × ~25 chars ≈ 12 KB — above git's threshold for delta compression.
    let large_content: String = (0..500)
        .map(|i| format!("line {i:04}: padding content for delta compression test\n"))
        .collect();
    fs::write(work_dir.join("large.txt"), &large_content)?;
    _run_git(&work_dir, ["add", "large.txt"])?;
    _run_git(&work_dir, ["commit", "-m", "add large file"])?;

    fs::create_dir_all(bare_dir)?;
    _run_git(bare_dir, ["init", "--bare"])?;
    _run_git(
        &work_dir,
        ["remote", "add", "origin", bare_dir.to_str().unwrap()],
    )?;
    _run_git(&work_dir, ["push", "--mirror", "origin"])?;
    _run_git(bare_dir, ["symbolic-ref", "HEAD", "refs/heads/main"])?;
    fs::remove_dir_all(&work_dir)?;

    Ok(())
}

const AUTHOR_NAME: &str = "Test Author";
const AUTHOR_EMAIL: &str = "author@example.com";
const COMMITTER_NAME: &str = "Test Committer";
const COMMITTER_EMAIL: &str = "committer@example.com";
const FIXED_TIME: &str = "1700000000 +0000";

/// Creates a bare repo at `bare_dir` that contains several refs (branches/tags/custom refs).
///
/// Strategy:
/// 1) Create a temporary working repo
/// 2) Create commits + refs in the working repo
/// 3) Initialize bare repo
/// 4) Push refs into the bare repo (including custom refs) via `git push --mirror` + explicit pushes
fn create_bare_repo_with_refs(bare_dir: &FsPath) -> Result<()> {
    // Ensure target doesn't already exist (or is empty).
    if bare_dir.exists() {
        bail!(
            "Target bare repo path already exists: {}",
            bare_dir.display()
        );
    }

    // Make a temp-ish workspace dir next to the bare repo path.
    // (You can replace this with the `tempfile` crate if you want true OS temp dirs.)
    let parent = bare_dir
        .parent()
        .ok_or(anyhow!("bare_dir must have a parent directory"))?;
    fs::create_dir_all(parent)?;

    let work_dir: PathBuf = parent.join(format!(
        ".work_{}",
        bare_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo")
    ));

    if work_dir.exists() {
        fs::remove_dir_all(&work_dir)?;
    }
    fs::create_dir_all(&work_dir)?;

    // 1) Init working repo
    _run_git(&work_dir, ["init", "-b", "main"])?;

    // Set an identity so commits succeed even without global git config
    _run_git(&work_dir, ["config", "user.name", "Example Bot"])?;
    _run_git(&work_dir, ["config", "user.email", "bot@example.invalid"])?;

    // Disable features that can introduce nondeterminism
    _run_git(&work_dir, ["config", "commit.gpgsign", "false"])?;
    _run_git(&work_dir, ["config", "core.autocrlf", "false"])?;
    _run_git(&work_dir, ["config", "core.filemode", "false"])?;

    // Create initial commit
    fs::write(work_dir.join("README.md"), "# Demo repo\n")?;
    _run_git(&work_dir, ["add", "."])?;
    _run_git(&work_dir, ["commit", "-m", "Initial commit"])?;

    // Second commit on main
    fs::write(work_dir.join("hello.txt"), "hello\n")?;
    _run_git(&work_dir, ["add", "."])?;
    _run_git(&work_dir, ["commit", "-m", "Add hello.txt"])?;

    // Create a dev branch with an extra commit
    _run_git(&work_dir, ["checkout", "-b", "dev"])?;
    fs::write(work_dir.join("dev.txt"), "dev branch work\n")?;
    _run_git(&work_dir, ["add", "."])?;
    _run_git(&work_dir, ["commit", "-m", "Dev commit"])?;

    // Back to main
    _run_git(&work_dir, ["checkout", "main"])?;

    // Create a tag on main (lightweight)
    _run_git(&work_dir, ["tag", "v1.0.0"])?;

    // Create a custom ref pointing at the current HEAD (main)
    let head_oid = _run_git(&work_dir, ["rev-parse", "HEAD"])?;
    _run_git(
        &work_dir,
        ["update-ref", "refs/custom/demo", head_oid.as_str()],
    )?;

    // Create another custom ref pointing at dev tip
    let dev_oid = _run_git(&work_dir, ["rev-parse", "dev"])?;
    _run_git(
        &work_dir,
        ["update-ref", "refs/custom/dev-tip", dev_oid.as_str()],
    )?;

    // 2) Init bare repo
    fs::create_dir_all(bare_dir)?;
    _run_git(bare_dir, ["init", "--bare"])?;

    // 3) Add bare as a remote and push everything
    _run_git(
        &work_dir,
        ["remote", "add", "origin", bare_dir.to_str().unwrap()],
    )?;

    // Push branches + tags + "normal" refs
    // --mirror pushes refs under refs/* (including custom ones) and deletes remote refs not present locally.
    _run_git(&work_dir, ["push", "--mirror", "origin"])?;

    // Create a symbolic ref in the bare repo so HEAD points to main.
    // (Some tooling expects HEAD to reference the default branch.)
    _run_git(bare_dir, ["symbolic-ref", "HEAD", "refs/heads/main"])?;

    // Cleanup working dir
    fs::remove_dir_all(&work_dir)?;

    Ok(())
}

pub fn run_git<I, S>(cwd: &FsPath, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        // Specified for determinism
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_AUTHOR_DATE", FIXED_TIME)
        .env("GIT_COMMITTER_NAME", COMMITTER_NAME)
        .env("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL)
        .env("GIT_COMMITTER_DATE", FIXED_TIME)
        .env("TZ", "UTC")
        // Disable commit signing regardless of the host's global config —
        // tests issue commits in freshly-cloned repos that inherit it.
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_TRACE_PACKET", "1")
        .env("GIT_TRACE", "2")
        .env("GIT_CURL_VERBOSE", "1")
        .stdin(Stdio::null())
        .output()?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git failed (status {}):\nSTDOUT:\n{}\nSTDERR:\n{}",
            output.status,
            stdout,
            stderr
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn _run_git<I, S>(cwd: &FsPath, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        // Specified for determinism
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_AUTHOR_DATE", FIXED_TIME)
        .env("GIT_COMMITTER_NAME", COMMITTER_NAME)
        .env("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL)
        .env("GIT_COMMITTER_DATE", FIXED_TIME)
        .env("TZ", "UTC")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .stdin(Stdio::null())
        .output()?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git failed (status {}):\nSTDOUT:\n{}\nSTDERR:\n{}",
            output.status,
            stdout,
            stderr
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Clone)]
pub struct Config {
    pub bare_repo_path: PathBuf,
}

impl RepoAccess for Config {
    type RepoId = PathBuf;
    type PushContext = ();
    fn repo_id(&self) -> &PathBuf {
        &self.bare_repo_path
    }
}

static INIT: Once = Once::new();

pub fn init_logging() {
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .try_init();
    });
}

pub struct ServerHandle {
    pub port: u16,
    stop: Box<dyn FnOnce()>,
}

impl ServerHandle {
    pub fn new(port: u16, stop: impl FnOnce() + 'static) -> Self {
        ServerHandle {
            port,
            stop: Box::new(stop),
        }
    }

    pub fn stop(self) {
        (self.stop)();
    }
}

// Concrete axum handler for the test Config type.
async fn axum_git_handler(
    State(config): State<Arc<Config>>,
    Path(path): Path<String>,
    req: Request,
) -> Response {
    let limits = mizzle::serve::ProtocolLimits::default();
    mizzle::servers::axum::serve_with_backends(
        (*config).clone(),
        mizzle::backend::fs_gitoxide::FsGitoxide,
        mizzle::lfs::NoLfs::new(),
        &path,
        &limits,
        req,
    )
    .await
}

pub fn axum_server(config: Config) -> ServerHandle {
    init_logging();

    let config = Arc::new(config);

    let app = Router::new()
        .route("/{*key}", get(axum_git_handler).post(axum_git_handler))
        .with_state(config);

    let rt = tokio::runtime::Runtime::new().unwrap();

    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    thread::spawn(move || {
        rt.block_on(async {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    rx.await.ok();
                })
                .await
        })
        .unwrap()
    });

    ServerHandle::new(port, move || {
        let _ = tx.send(());
    })
}

/// Spin up an axum test server with an arbitrary [`StorageBackend`].
pub fn axum_server_with_backend<B>(config: Config, backend: B) -> ServerHandle
where
    B: StorageBackend<RepoId = PathBuf> + Clone + Send + Sync + 'static,
{
    init_logging();

    async fn handler_with_backend<B>(
        State(state): State<Arc<(Config, B)>>,
        Path(path): Path<String>,
        req: Request,
    ) -> Response
    where
        B: StorageBackend<RepoId = PathBuf> + Clone + Send + Sync + 'static,
    {
        let limits = mizzle::serve::ProtocolLimits::default();
        mizzle::servers::axum::serve_with_backends(
            state.0.clone(),
            state.1.clone(),
            mizzle::lfs::NoLfs::new(),
            &path,
            &limits,
            req,
        )
        .await
    }

    let state = Arc::new((config, backend));

    let app = Router::new()
        .route(
            "/{*key}",
            get(handler_with_backend::<B>).post(handler_with_backend::<B>),
        )
        .with_state(state);

    let rt = tokio::runtime::Runtime::new().unwrap();

    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    thread::spawn(move || {
        rt.block_on(async {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    rx.await.ok();
                })
                .await
        })
        .unwrap()
    });

    ServerHandle::new(port, move || {
        let _ = tx.send(());
    })
}

/// Spin up an axum server with a custom [`RepoAccess`] and arbitrary [`StorageBackend`].
///
/// `make_access` is called per-request with the repo path string, returning the access object.
pub fn axum_access_server_with_backend<A, B, F>(
    bare_repo_path: PathBuf,
    backend: B,
    make_access: F,
) -> ServerHandle
where
    A: RepoAccess<RepoId = PathBuf> + Send + Sync + 'static,
    B: StorageBackend<RepoId = PathBuf> + Clone + Send + Sync + 'static,
    F: Fn(Box<str>) -> A + Send + Sync + 'static,
{
    axum_access_server_with_limits(
        bare_repo_path,
        backend,
        mizzle::serve::ProtocolLimits::default(),
        make_access,
    )
}

/// [`axum_access_server_with_backend`] with explicit [`ProtocolLimits`].
pub fn axum_access_server_with_limits<A, B, F>(
    bare_repo_path: PathBuf,
    backend: B,
    limits: mizzle::serve::ProtocolLimits,
    make_access: F,
) -> ServerHandle
where
    A: RepoAccess<RepoId = PathBuf> + Send + Sync + 'static,
    B: StorageBackend<RepoId = PathBuf> + Clone + Send + Sync + 'static,
    F: Fn(Box<str>) -> A + Send + Sync + 'static,
{
    init_logging();

    let state = Arc::new((
        bare_repo_path.to_str().unwrap().to_string(),
        backend,
        make_access,
    ));
    let handler = {
        let state = Arc::clone(&state);
        move |Path(path): Path<String>, req: Request| {
            let state = Arc::clone(&state);
            async move {
                let access = state.2(state.0.as_str().into());
                mizzle::servers::axum::serve_with_backends(
                    access,
                    state.1.clone(),
                    mizzle::lfs::NoLfs::new(),
                    &path,
                    &limits,
                    req,
                )
                .await
            }
        }
    };
    let app = Router::new().route("/{*key}", get(handler.clone()).post(handler));

    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();

    thread::spawn(move || {
        rt.block_on(async {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    rx.await.ok();
                })
                .await
        })
        .unwrap()
    });

    ServerHandle::new(port, move || {
        let _ = tx.send(());
    })
}

// ---------------------------------------------------------------------------
// SQL backend test helpers
// ---------------------------------------------------------------------------

/// A full pack of everything reachable from the refs of the bare repo at
/// `bare_path`, plus ref updates that create those refs.
#[cfg(any(feature = "sql", feature = "tikv"))]
async fn mirror_pack_and_refs(
    bare_path: &FsPath,
) -> (Vec<u8>, Vec<mizzle_proto::receive::RefUpdate>) {
    use mizzle::backend::fs_gitoxide::FsGitoxide;
    use mizzle::backend::PackOptions;

    let fs = FsGitoxide;
    let fs_repo = fs.open(&bare_path.to_path_buf()).await.unwrap();
    let refs_snap = fs.list_refs(&fs_repo).await.unwrap();
    let ref_updates: Vec<mizzle_proto::receive::RefUpdate> = refs_snap
        .refs
        .iter()
        .filter(|r| r.name.starts_with("refs/"))
        .map(|r| mizzle_proto::receive::RefUpdate {
            old_oid: gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
            new_oid: r.oid,
            refname: r.name.clone(),
        })
        .collect();
    let wants: Vec<_> = ref_updates.iter().map(|u| u.new_oid).collect();
    if wants.is_empty() {
        return (Vec::new(), ref_updates);
    }
    let mut output = fs
        .build_pack(
            &fs_repo,
            &wants,
            &[],
            &PackOptions {
                deepen: None,
                filter: None,
                thin_pack: false,
            },
        )
        .await
        .unwrap();
    let mut pack = Vec::new();
    std::io::Read::read_to_end(&mut output.reader, &mut pack).unwrap();
    (pack, ref_updates)
}

/// Create a [`SqlBackend`] backed by an in-memory SQLite database, pre-populated
/// with the refs and objects from a filesystem bare repo at `bare_path`.
///
/// Finds the existing `.pack` files in the bare repo's `objects/pack/` directory
/// (already indexed by `git push --mirror`) and ingests them into SQL.
#[cfg(feature = "sql")]
pub fn sql_backend_from_fs(bare_path: &FsPath) -> mizzle::backend::sql::SqlBackend {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let pool = sqlx::SqlitePool::connect(":memory:").await.unwrap();
        let pack_cache_dir = tempdir().unwrap().keep();
        let sql = mizzle::backend::sql::SqlBackend::new(pool, pack_cache_dir)
            .await
            .unwrap();

        // Register the repo in SQL (using the same path key as the FS repo).
        sql.init_repo(&bare_path.to_path_buf()).await.unwrap();
        let sql_repo = sql.open(&bare_path.to_path_buf()).await.unwrap();

        // Copy every object and ref with one full pack, through the same
        // quarantine-and-promote path a push takes.  (Reading the fixture's
        // `objects/pack` directly would miss loose objects.)
        let (pack, updates) = mirror_pack_and_refs(bare_path).await;
        if let Some(q) = sql.quarantine_pack(&sql_repo, &pack[..]).await.unwrap() {
            sql.promote(&sql_repo, q, &updates).await.unwrap();
        } else if !updates.is_empty() {
            sql.update_refs(&sql_repo, &updates).await.unwrap();
        }

        sql
    })
}

/// Create a [`KvBackend`](mizzle::backend::kv::KvBackend) connected to the
/// TiKV cluster at `$MIZZLE_TIKV_PD_ADDR` and pre-populated with the refs
/// and objects from a filesystem bare repo at `bare_path`.
///
/// The caller owns the tokio runtime so it can outlive the backend.
/// `TransactionClient` spawns background tasks (PD client, timestamp oracle)
/// on the runtime that's current at construction time — if the helper owned
/// its own runtime locally those tasks would die on return and the next
/// operation would hit `TimestampRequest channel is closed`.
///
/// Returns the backend and the `TempDir` that owns the pack cache; the
/// caller must keep the `TempDir` alive for the duration of the backend so
/// the cache directory isn't cleaned up prematurely, and isn't leaked on
/// test exit.  Returns `None` if the env var is unset so tests can skip
/// cleanly when no TiKV cluster is available locally.
#[cfg(feature = "tikv")]
pub fn kv_backend_from_fs(
    rt: &tokio::runtime::Runtime,
    bare_path: &FsPath,
) -> Option<(mizzle::backend::kv::KvBackend, TempDir)> {
    let pd_addr = std::env::var("MIZZLE_TIKV_PD_ADDR").ok()?;
    let cache_dir = tempdir().unwrap();
    let cache_path = cache_dir.path().to_path_buf();
    let backend = rt.block_on(async move {
        let kv = mizzle::backend::kv::KvBackend::connect(vec![pd_addr], cache_path)
            .await
            .expect("connect to TiKV");

        kv.init_repo(&bare_path.to_path_buf()).await.unwrap();
        let kv_repo = kv.open(&bare_path.to_path_buf()).await.unwrap();

        // Copy every object and ref with one full pack, through the same
        // quarantine-and-promote path a push takes.  (Reading the fixture's
        // `objects/pack` directly would miss loose objects.)
        let (pack, updates) = mirror_pack_and_refs(bare_path).await;
        if let Some(q) = kv.quarantine_pack(&kv_repo, &pack[..]).await.unwrap() {
            kv.promote(&kv_repo, q, &updates).await.unwrap();
        } else if !updates.is_empty() {
            kv.update_refs(&kv_repo, &updates).await.unwrap();
        }

        kv
    });
    Some((backend, cache_dir))
}

/// Spin up an axum server with a custom [`RepoAccess`] using the default FsGitoxide backend.
pub fn axum_access_server<A, F>(bare_repo_path: PathBuf, make_access: F) -> ServerHandle
where
    A: RepoAccess<RepoId = PathBuf> + Send + Sync + 'static,
    F: Fn(Box<str>) -> A + Send + Sync + 'static,
{
    axum_access_server_with_backend(
        bare_repo_path,
        mizzle::backend::fs_gitoxide::FsGitoxide,
        make_access,
    )
}
