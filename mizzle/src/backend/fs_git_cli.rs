//! Filesystem backend that shells out to the `git` CLI.
//!
//! This backend serves as a correctness oracle: the same integration tests can
//! be run against both [`FsGitoxide`](super::fs_gitoxide::FsGitoxide) and
//! `FsGitCli` to verify identical behaviour.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::{Context, Result};
use gix::ObjectId;

use crate::auth_types::{CommitInfo, RefDiff, RefDiffChange, RefDiffEntry};
use crate::backend::{
    HeadInfo, PackMetadata, PackOptions, PackOutput, ReachableError, RefInfo, RefUpdate,
    RefsSnapshot, StorageBackend,
};
use crate::traits::PushKind;

/// Filesystem backend using the `git` CLI.
///
/// Every method shells out to a `git` subprocess.  Only used after auth has
/// passed (see `CLAUDE.md` architecture rules).
#[derive(Clone, Copy)]
pub struct FsGitCli;

/// Opened repository handle for [`FsGitCli`].
///
/// A thin wrapper around the repository path — opening is a no-op for the CLI
/// backend, but the type satisfies the [`StorageBackend::Repo`] contract.
pub struct FsGitCliRepo {
    path: PathBuf,
    /// Set on a [`quarantine_view`](StorageBackend::quarantine_view): the
    /// absolute path of the quarantine object directory.
    quarantine: Option<PathBuf>,
}

/// A pushed pack held outside the live object store until auth passes.
///
/// Same layout as [`FsQuarantine`](super::fs_gitoxide::FsQuarantine): a
/// temporary object directory inside `objects/` whose `info/alternates`
/// points at the live store.  `git` sees it through `GIT_OBJECT_DIRECTORY`,
/// the mechanism git's own receive-pack quarantine uses.
pub struct CliQuarantine {
    dir: tempfile::TempDir,
    /// Canonical path of `dir`, for `GIT_OBJECT_DIRECTORY`.
    objects: PathBuf,
    pack: PathBuf,
}

impl CliQuarantine {
    fn view(&self, repo: &FsGitCliRepo) -> FsGitCliRepo {
        FsGitCliRepo {
            path: repo.path.clone(),
            quarantine: Some(self.objects.clone()),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build a `Command` for `git` targeting `repo_path`, with interactive
/// prompts and pager disabled.
fn git_cmd(repo: &FsGitCliRepo) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(&repo.path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(quarantine) = &repo.quarantine {
        // Read objects from the quarantine first; its info/alternates chains
        // back to the live store.
        cmd.env("GIT_OBJECT_DIRECTORY", quarantine);
    }
    cmd
}

/// Run a `git` command and return stdout as a trimmed string.
/// Returns an error on non-zero exit.
fn run_git(repo: &FsGitCliRepo, args: &[&str]) -> Result<String> {
    let output = git_cmd(repo)
        .args(args)
        .output()
        .with_context(|| format!("spawning git {:?} in {}", args, repo.path.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "git {:?} failed (status {}):\n{}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Index the pack at `staged_pack` with `git index-pack --stdin --fix-thin`
/// into `view`'s quarantine object directory.  Returns the `.pack` path, or
/// `None` if the pack contains no objects.
fn index_pack_in(view: &FsGitCliRepo, staged_pack: &Path) -> Result<Option<PathBuf>> {
    let objects = view
        .quarantine
        .as_ref()
        .context("index_pack_in needs a quarantine view")?;

    // Check the object count in the pack header.
    let mut file = std::fs::File::open(staged_pack).context("opening staged pack")?;
    let mut header = [0u8; 12];
    let n = file.read(&mut header).context("reading pack header")?;
    if mizzle_proto::receive::pack_object_count(&header[..n]).unwrap_or(0) == 0 {
        return Ok(None);
    }
    drop(file);

    // With GIT_OBJECT_DIRECTORY set, index-pack --stdin writes
    // pack-<hash>.{pack,idx} into the quarantine's pack/ and resolves
    // thin-pack bases through its alternates.  It prints "pack\t<hash>".
    let output = git_cmd(view)
        .args(["index-pack", "--stdin", "--index-version=2", "--fix-thin"])
        .stdin(std::fs::File::open(staged_pack)?)
        .output()
        .context("running git index-pack")?;
    if !output.status.success() {
        anyhow::bail!(
            "git index-pack failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let hash = raw
        .trim()
        .split('\t')
        .last()
        .context("no hash in index-pack output")?;
    Ok(Some(objects.join("pack").join(format!("pack-{hash}.pack"))))
}

// ---------------------------------------------------------------------------
// ProgressChildReader — wraps a child process stdout as `impl Read`
// ---------------------------------------------------------------------------

/// Wraps a child process stdout as `impl Read`, with stderr consumed by a
/// separate progress thread.  The thread accumulates raw stderr bytes in a
/// shared buffer so that error messages are available on non-zero exit.
///
/// The `Drop` impl kills the child if it is still running.
struct ProgressChildReader {
    stdout: ChildStdout,
    child: Option<Child>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
}

impl Read for ProgressChildReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n == 0 {
            if let Some(mut child) = self.child.take() {
                let status = child.wait()?;
                if !status.success() {
                    let stderr = self.stderr_buf.lock().unwrap();
                    let msg = String::from_utf8_lossy(&stderr);
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!("git process exited with {status}: {msg}"),
                    ));
                }
            }
        }
        Ok(n)
    }
}

impl Drop for ProgressChildReader {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Spawn a thread that reads `stderr` in chunks, sends each chunk as a
/// progress message through `tx`, and accumulates raw bytes in the returned
/// shared buffer.
fn spawn_stderr_progress(
    mut stderr: std::process::ChildStderr,
    tx: mpsc::Sender<String>,
) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf2 = buf.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 512];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = &chunk[..n];
                    buf2.lock().unwrap().extend_from_slice(data);
                    let _ = tx.send(String::from_utf8_lossy(data).into_owned());
                }
            }
        }
    });
    buf
}

// ---------------------------------------------------------------------------
// StorageBackend implementation
// ---------------------------------------------------------------------------

impl StorageBackend for FsGitCli {
    type RepoId = PathBuf;
    type Repo = FsGitCliRepo;
    type Quarantine = CliQuarantine;

    fn open(&self, id: &PathBuf) -> impl std::future::Future<Output = Result<FsGitCliRepo>> + Send {
        let result = Ok(FsGitCliRepo {
            path: id.clone(),
            quarantine: None,
        });
        async move { result }
    }

    fn init_repo(
        &self,
        repo_path: &PathBuf,
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        let result = self.init_repo_sync(repo_path);
        async move { result }
    }

    fn list_refs(
        &self,
        repo: &FsGitCliRepo,
    ) -> impl std::future::Future<Output = Result<RefsSnapshot>> + Send {
        let result = self.list_refs_sync(repo);
        async move { result }
    }

    fn resolve_ref(
        &self,
        repo: &FsGitCliRepo,
        refname: &str,
    ) -> impl std::future::Future<Output = Result<Option<ObjectId>>> + Send {
        let result = self.resolve_ref_sync(repo, refname);
        async move { result }
    }

    fn has_object(
        &self,
        repo: &FsGitCliRepo,
        oid: &ObjectId,
    ) -> impl std::future::Future<Output = Result<bool>> + Send {
        let result = self.has_object_sync(repo, oid);
        async move { result }
    }

    fn has_objects(
        &self,
        repo: &FsGitCliRepo,
        oids: &[ObjectId],
    ) -> impl std::future::Future<Output = Result<Vec<bool>>> + Send {
        let result = self.has_objects_sync(repo, oids);
        async move { result }
    }

    fn compute_push_kind(
        &self,
        repo: &FsGitCliRepo,
        update: &RefUpdate,
    ) -> impl std::future::Future<Output = PushKind> + Send {
        let result = self.compute_push_kind_sync(repo, update);
        async move { result }
    }

    fn update_refs(
        &self,
        repo: &FsGitCliRepo,
        updates: &[RefUpdate],
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        let result = self.update_refs_sync(repo, updates);
        async move { result }
    }

    fn build_pack(
        &self,
        repo: &FsGitCliRepo,
        want: &[ObjectId],
        have: &[ObjectId],
        opts: &PackOptions,
    ) -> impl std::future::Future<Output = Result<PackOutput>> + Send {
        let result = self.build_pack_sync(repo, want, have, opts);
        async move { result }
    }

    fn quarantine_pack<R>(
        &self,
        repo: &FsGitCliRepo,
        pack: R,
    ) -> impl std::future::Future<Output = Result<Option<CliQuarantine>>> + Send
    where
        R: futures_lite::AsyncRead + Unpin + Send,
    {
        let path = repo.path.clone();
        async move {
            let dir = super::fs_gitoxide::create_quarantine_dir(&path.join("objects"))?;
            let objects = dir
                .path()
                .canonicalize()
                .context("resolving quarantine dir")?;
            let Some(staged) = crate::receive::stage_pack(pack, Some(dir.path())).await? else {
                return Ok(None);
            };
            let view = FsGitCliRepo {
                path,
                quarantine: Some(objects.clone()),
            };
            tokio::task::spawn_blocking(move || {
                let pack = index_pack_in(&view, staged.path())?;
                Ok(pack.map(|pack| CliQuarantine { dir, objects, pack }))
            })
            .await
            .map_err(|e| anyhow::anyhow!("quarantine task panicked: {e}"))?
        }
    }

    fn quarantine_view(
        &self,
        repo: &FsGitCliRepo,
        quarantine: &CliQuarantine,
    ) -> impl std::future::Future<Output = Result<FsGitCliRepo>> + Send {
        let view = quarantine.view(repo);
        async move { Ok(view) }
    }

    fn inspect_quarantine(
        &self,
        quarantine: &CliQuarantine,
    ) -> impl std::future::Future<Output = Result<PackMetadata>> + Send {
        let pack_path = quarantine.pack.clone();
        async move {
            tokio::task::spawn_blocking(move || crate::inspect::inspect_pack(&pack_path))
                .await
                .map_err(|e| anyhow::anyhow!("inspect task panicked: {e}"))?
        }
    }

    fn promote(
        &self,
        repo: &FsGitCliRepo,
        quarantine: CliQuarantine,
        updates: &[RefUpdate],
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        // update-ref checks that new values exist, so it runs against the
        // quarantine view.  Refs are locked and checked (prepare), the pack
        // is moved into the live store, then the transaction commits.
        let view = quarantine.view(repo);
        let pack_dir = repo.path.join("objects").join("pack");
        let result = self.with_ref_transaction(&view, updates, || {
            super::fs_gitoxide::migrate_pack_dir(&quarantine.dir.path().join("pack"), &pack_dir)
        });
        drop(quarantine);
        async move { result }
    }

    fn discard(&self, quarantine: CliQuarantine) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let _ = tokio::task::spawn_blocking(move || drop(quarantine)).await;
        }
    }

    fn reachable_excluding(
        &self,
        repo: &FsGitCliRepo,
        from: &[ObjectId],
        excluding: &[ObjectId],
        cap: usize,
    ) -> impl std::future::Future<Output = std::result::Result<Vec<ObjectId>, ReachableError>> + Send
    {
        let result = self.reachable_excluding_sync(repo, from, excluding, cap);
        async move { result }
    }

    fn tree_diff(
        &self,
        repo: &FsGitCliRepo,
        parent_tree: Option<ObjectId>,
        child_tree: ObjectId,
    ) -> impl std::future::Future<Output = Result<RefDiff>> + Send {
        let result = self.tree_diff_sync(repo, parent_tree, child_tree);
        async move { result }
    }

    fn read_commit_info(
        &self,
        repo: &FsGitCliRepo,
        oid: ObjectId,
    ) -> impl std::future::Future<Output = Result<CommitInfo>> + Send {
        let result = self.read_commit_info_sync(repo, oid);
        async move { result }
    }

    fn read_blob(
        &self,
        repo: &FsGitCliRepo,
        oid: ObjectId,
        cap: u64,
    ) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send {
        let result = self.read_blob_sync(repo, oid, cap);
        async move { result }
    }

    fn read_object_raw(
        &self,
        repo: &FsGitCliRepo,
        oid: ObjectId,
        cap: u64,
    ) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send {
        let result = self.read_object_raw_sync(repo, oid, cap);
        async move { result }
    }
}

// ---------------------------------------------------------------------------
// Synchronous method bodies (extracted for the async wrapper)
// ---------------------------------------------------------------------------

impl FsGitCli {
    fn init_repo_sync(&self, repo_path: &PathBuf) -> Result<()> {
        if !repo_path.exists() {
            let output = Command::new("git")
                .args(["init", "--bare"])
                .arg(repo_path)
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .context("spawning git init")?;
            if !output.status.success() {
                anyhow::bail!(
                    "git init --bare failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        Ok(())
    }

    fn list_refs_sync(&self, repo: &FsGitCliRepo) -> Result<RefsSnapshot> {
        // HEAD
        let head = match run_git(repo, &["symbolic-ref", "HEAD"]) {
            Ok(symref_target) => {
                // Resolve HEAD to an OID.  On an unborn branch `git rev-parse
                // HEAD` exits 0 but prints the literal string "HEAD" — treat
                // that (and any other non-hex output) as unborn.
                match run_git(repo, &["rev-parse", "HEAD"]) {
                    Ok(hex) => ObjectId::from_hex(hex.as_bytes()).ok().map(|oid| HeadInfo {
                        oid,
                        symref_target: Some(symref_target),
                    }),
                    Err(_) => None,
                }
            }
            Err(_) => {
                // Detached HEAD or unborn
                match run_git(repo, &["rev-parse", "HEAD"]) {
                    Ok(hex) => ObjectId::from_hex(hex.as_bytes()).ok().map(|oid| HeadInfo {
                        oid,
                        symref_target: None,
                    }),
                    Err(_) => None,
                }
            }
        };

        // All refs
        let format = "%(objectname) %(refname) %(symref) %(*objectname)";
        let output = run_git(repo, &["for-each-ref", &format!("--format={format}")])?;

        let mut refs = Vec::new();
        for line in output.lines() {
            if line.is_empty() {
                continue;
            }
            // Format: "<oid> <refname> <symref> <peeled>"
            // symref and peeled may be empty strings
            let parts: Vec<&str> = line.splitn(4, ' ').collect();
            if parts.len() < 2 {
                continue;
            }

            let oid_hex = parts[0];
            let name = parts[1].to_string();
            let symref = parts.get(2).copied().unwrap_or("");
            let peeled_hex = parts.get(3).copied().unwrap_or("");

            let oid = ObjectId::from_hex(oid_hex.as_bytes()).context("parsing ref oid")?;

            let symref_target = if symref.is_empty() {
                None
            } else {
                Some(symref.to_string())
            };

            let peeled = if peeled_hex.is_empty() || peeled_hex == &"0".repeat(40) {
                None
            } else {
                let peeled_oid =
                    ObjectId::from_hex(peeled_hex.as_bytes()).context("parsing peeled oid")?;
                if peeled_oid == oid {
                    None
                } else {
                    Some(peeled_oid)
                }
            };

            refs.push(RefInfo {
                name,
                oid,
                peeled,
                symref_target,
            });
        }

        Ok(RefsSnapshot { head, refs })
    }

    fn resolve_ref_sync(&self, repo: &FsGitCliRepo, refname: &str) -> Result<Option<ObjectId>> {
        let arg = format!("{refname}^{{}}");
        match run_git(repo, &["rev-parse", "--verify", &arg]) {
            Ok(hex) => {
                let oid = ObjectId::from_hex(hex.as_bytes()).context("parsing resolved oid")?;
                Ok(Some(oid))
            }
            Err(_) => Ok(None), // exit 128 → ref doesn't exist
        }
    }

    fn has_object_sync(&self, repo: &FsGitCliRepo, oid: &ObjectId) -> Result<bool> {
        let status = git_cmd(repo)
            .args(["cat-file", "-e", &oid.to_hex().to_string()])
            .status()
            .context("spawning git cat-file -e")?;
        Ok(status.success())
    }

    fn has_objects_sync(&self, repo: &FsGitCliRepo, oids: &[ObjectId]) -> Result<Vec<bool>> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }

        let mut child = git_cmd(repo)
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .spawn()
            .context("spawning git cat-file --batch-check")?;

        let mut stdin = child.stdin.take().unwrap();
        for oid in oids {
            writeln!(stdin, "{}", oid.to_hex())?;
        }
        drop(stdin);

        let output = child.wait_with_output().context("waiting for cat-file")?;
        let stdout = String::from_utf8_lossy(&output.stdout);

        let mut results = Vec::with_capacity(oids.len());
        for line in stdout.lines() {
            results.push(!line.contains("missing"));
        }

        // Pad with false if we got fewer lines than expected
        while results.len() < oids.len() {
            results.push(false);
        }

        Ok(results)
    }

    fn compute_push_kind_sync(&self, repo: &FsGitCliRepo, update: &RefUpdate) -> PushKind {
        if update.old_oid.is_null() {
            return PushKind::Create;
        }
        if update.new_oid.is_null() {
            return PushKind::Delete;
        }

        let status = git_cmd(repo)
            .args([
                "merge-base",
                "--is-ancestor",
                &update.old_oid.to_hex().to_string(),
                &update.new_oid.to_hex().to_string(),
            ])
            .status();

        match status {
            Ok(s) if s.success() => PushKind::FastForward,
            _ => PushKind::ForcePush,
        }
    }

    fn update_refs_sync(&self, repo: &FsGitCliRepo, updates: &[RefUpdate]) -> Result<()> {
        self.with_ref_transaction(repo, updates, || Ok(()))
    }

    /// Apply `updates` as one `git update-ref --stdin` transaction, running
    /// `between` after every ref is locked and its old value checked
    /// (`prepare`) but before anything is written (`commit`).  If `between`
    /// fails the transaction is aborted and no ref moves.
    fn with_ref_transaction(
        &self,
        repo: &FsGitCliRepo,
        updates: &[RefUpdate],
        between: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        use std::io::BufRead;

        if updates.is_empty() {
            return between();
        }

        let mut child = git_cmd(repo)
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()
            .context("spawning git update-ref --stdin")?;
        let mut stdin = child.stdin.take().context("update-ref stdin")?;
        let mut stdout = io::BufReader::new(child.stdout.take().context("update-ref stdout")?);

        let mut script = String::from("start\n");
        for update in updates {
            let line = if update.new_oid.is_null() {
                format!("delete {} {}\n", update.refname, update.old_oid.to_hex())
            } else if update.old_oid.is_null() {
                format!("create {} {}\n", update.refname, update.new_oid.to_hex())
            } else {
                format!(
                    "update {} {} {}\n",
                    update.refname,
                    update.new_oid.to_hex(),
                    update.old_oid.to_hex()
                )
            };
            script.push_str(&line);
        }
        script.push_str("prepare\n");
        stdin.write_all(script.as_bytes())?;
        stdin.flush()?;

        // Expect "start: ok" then "prepare: ok".  On a failed prepare (stale
        // old value, lock held) git exits and stdout hits EOF early.
        let mut prepared = true;
        for expected in ["start: ok", "prepare: ok"] {
            let mut line = String::new();
            if stdout.read_line(&mut line)? == 0 || line.trim_end() != expected {
                prepared = false;
                break;
            }
        }

        let finish = |child: std::process::Child, stdin: std::process::ChildStdin| {
            drop(stdin);
            let output = child.wait_with_output().context("waiting for update-ref")?;
            if !output.status.success() {
                anyhow::bail!(
                    "git update-ref failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(())
        };

        if !prepared {
            finish(child, stdin)?;
            anyhow::bail!("git update-ref did not prepare the transaction");
        }
        if let Err(e) = between() {
            let _ = stdin.write_all(b"abort\n");
            let _ = finish(child, stdin);
            return Err(e);
        }
        stdin.write_all(b"commit\n")?;
        finish(child, stdin)
    }

    fn build_pack_sync(
        &self,
        repo: &FsGitCliRepo,
        want: &[ObjectId],
        have: &[ObjectId],
        opts: &PackOptions,
    ) -> Result<PackOutput> {
        if let Some(depth) = opts.deepen {
            return self.build_pack_shallow(repo, want, have, depth, opts);
        }

        let mut args = vec![
            "pack-objects".to_string(),
            "--revs".to_string(),
            "--stdout".to_string(),
            "--progress".to_string(),
        ];
        if opts.thin_pack {
            args.push("--thin".to_string());
        }
        if let Some(ref filter) = opts.filter {
            use crate::backend::Filter;
            let spec = match filter {
                Filter::BlobNone => "blob:none",
                Filter::TreeNone => "tree:0",
            };
            args.push(format!("--filter={spec}"));
        }

        let mut child = git_cmd(repo)
            .args(&args)
            .stdin(Stdio::piped())
            .spawn()
            .context("spawning git pack-objects")?;

        let mut stdin = child.stdin.take().unwrap();
        for oid in want {
            writeln!(stdin, "{}", oid.to_hex())?;
        }
        for oid in have {
            writeln!(stdin, "^{}", oid.to_hex())?;
        }
        drop(stdin);

        let (progress_tx, progress_rx) = mpsc::channel();
        let stderr = child.stderr.take().unwrap();
        let stderr_buf = spawn_stderr_progress(stderr, progress_tx);

        let stdout = child.stdout.take().unwrap();
        let reader = ProgressChildReader {
            stdout,
            child: Some(child),
            stderr_buf,
        };

        Ok(PackOutput {
            reader: Box::new(reader),
            shallow: Vec::new(),
            progress: Some(progress_rx),
        })
    }

    fn reachable_excluding_sync(
        &self,
        repo: &FsGitCliRepo,
        from: &[ObjectId],
        excluding: &[ObjectId],
        cap: usize,
    ) -> std::result::Result<Vec<ObjectId>, ReachableError> {
        if from.is_empty() {
            return Ok(Vec::new());
        }
        // git rev-list --topo-order <from...> ^<excluding...>
        let mut args: Vec<String> = vec!["rev-list".into(), "--topo-order".into()];
        for oid in from {
            args.push(oid.to_hex().to_string());
        }
        for oid in excluding {
            args.push(format!("^{}", oid.to_hex()));
        }
        // Cap the walk: --max-count is exact, but we want to detect overruns,
        // so request cap+1 and treat that as the cap-exceeded signal.
        args.push(format!("--max-count={}", cap + 1));

        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let stdout = run_git(repo, &arg_refs)
            .map_err(|e| ReachableError::Other(anyhow::anyhow!("rev-list: {e:#}")))?;

        let mut out = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let oid = ObjectId::from_hex(trimmed.as_bytes())
                .map_err(|e| ReachableError::Other(anyhow::anyhow!("rev-list parse: {e}")))?;
            if out.len() >= cap {
                return Err(ReachableError::CapExceeded { limit: cap });
            }
            out.push(oid);
        }
        Ok(out)
    }

    fn tree_diff_sync(
        &self,
        repo: &FsGitCliRepo,
        parent_tree: Option<ObjectId>,
        child_tree: ObjectId,
    ) -> Result<RefDiff> {
        // git diff-tree -r --raw <parent> <child>
        // Output format: ":<mode_l> <mode_r> <oid_l> <oid_r> <STATUS>\t<path>"
        let lhs = parent_tree
            .map(|o| o.to_hex().to_string())
            .unwrap_or_else(|| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string());
        let rhs = child_tree.to_hex().to_string();

        let stdout = run_git(repo, &["diff-tree", "-r", "--raw", "-z", &lhs, &rhs])
            .context("running git diff-tree")?;

        let mut entries = Vec::new();
        // -z output: each record terminated by NUL.  Adjacent records may be
        // R/C with src+dst paths but we don't ask for rename detection so each
        // record is a single change: ":mode_l mode_r oid_l oid_r STATUS\0path\0".
        let bytes = stdout.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // Read one record: header (terminated by \0), path (terminated by \0).
            let header_end = match bytes[i..].iter().position(|&b| b == 0) {
                Some(p) => i + p,
                None => break,
            };
            let header = std::str::from_utf8(&bytes[i..header_end])?;
            i = header_end + 1;
            let path_end = match bytes[i..].iter().position(|&b| b == 0) {
                Some(p) => i + p,
                None => bytes.len(),
            };
            let path = bstr::BString::from(&bytes[i..path_end]);
            i = path_end + 1;

            // Header parse
            let header = header.strip_prefix(':').unwrap_or(header);
            let mut parts = header.split_whitespace();
            let mode_l = parts.next().unwrap_or("0");
            let mode_r = parts.next().unwrap_or("0");
            let oid_l = parts.next().unwrap_or("");
            let oid_r = parts.next().unwrap_or("");
            let status = parts.next().unwrap_or("M");

            let (change, oid_hex, mode_str) = match status.chars().next() {
                Some('A') => (RefDiffChange::Added, oid_r, mode_r),
                Some('D') => (RefDiffChange::Removed, oid_l, mode_l),
                _ => (RefDiffChange::Modified, oid_r, mode_r),
            };

            let oid = ObjectId::from_hex(oid_hex.as_bytes()).context("parsing diff-tree oid")?;
            let mode = u32::from_str_radix(mode_str, 8).unwrap_or(0);

            entries.push(RefDiffEntry {
                path,
                change,
                mode,
                oid,
            });
        }

        Ok(RefDiff { entries })
    }

    fn read_commit_info_sync(&self, repo: &FsGitCliRepo, oid: ObjectId) -> Result<CommitInfo> {
        let output = git_cmd(repo)
            .args(["cat-file", "commit", &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .context("running git cat-file")?;
        if !output.status.success() {
            anyhow::bail!(
                "git cat-file failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        crate::inspect::parse_commit_info(&output.stdout, oid)
    }

    fn read_blob_sync(
        &self,
        repo: &FsGitCliRepo,
        oid: ObjectId,
        cap: u64,
    ) -> Result<Option<Vec<u8>>> {
        // Check size first to avoid reading huge blobs into memory.
        let size_out = git_cmd(repo)
            .args(["cat-file", "-s", &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
        let size: u64 = match size_out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse()
                .unwrap_or(u64::MAX),
            _ => return Ok(None),
        };
        if size > cap {
            return Ok(None);
        }

        let kind_out = git_cmd(repo)
            .args(["cat-file", "-t", &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
        let kind = match kind_out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            _ => return Ok(None),
        };
        if kind != "blob" {
            return Ok(None);
        }

        let output = git_cmd(repo)
            .args(["cat-file", "blob", &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .context("running git cat-file blob")?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(output.stdout))
    }

    fn read_object_raw_sync(
        &self,
        repo: &FsGitCliRepo,
        oid: ObjectId,
        cap: u64,
    ) -> Result<Option<Vec<u8>>> {
        // Check size first to bound memory.
        let size_out = git_cmd(repo)
            .args(["cat-file", "-s", &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
        let size: u64 = match size_out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse()
                .unwrap_or(u64::MAX),
            _ => return Ok(None),
        };
        if size > cap {
            return Ok(None);
        }

        // Need the kind to pick the right cat-file mode (commit/tree/blob/tag).
        let kind_out = git_cmd(repo)
            .args(["cat-file", "-t", &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output();
        let kind = match kind_out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            _ => return Ok(None),
        };

        let output = git_cmd(repo)
            .args(["cat-file", kind.as_str(), &oid.to_hex().to_string()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .context("running git cat-file")?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(output.stdout))
    }
}

// ---------------------------------------------------------------------------
// Shallow pack building
// ---------------------------------------------------------------------------

impl FsGitCli {
    /// Build a pack for a shallow fetch.
    ///
    /// Two subprocesses total:
    /// 1. `git rev-list --boundary --parents --max-count=<depth>` to identify
    ///    the shallow boundary (no per-commit subprocess needed).
    /// 2. `git pack-objects --revs --stdout` with `--shallow` lines on stdin
    ///    so git limits the walk and builds the correct pack.
    fn build_pack_shallow(
        &self,
        repo: &FsGitCliRepo,
        want: &[ObjectId],
        have: &[ObjectId],
        depth: u32,
        opts: &PackOptions,
    ) -> Result<PackOutput> {
        // Step 1: find the shallow boundary.
        // --parents makes each commit line: "<oid> <parent1> <parent2> ..."
        // --boundary adds excluded parents prefixed with '-'.
        let mut rev_args: Vec<String> = vec![
            "rev-list".into(),
            "--boundary".into(),
            "--parents".into(),
            format!("--max-count={depth}"),
        ];
        for oid in want {
            rev_args.push(oid.to_hex().to_string());
        }
        for oid in have {
            rev_args.push(format!("^{}", oid.to_hex()));
        }

        let output = git_cmd(repo)
            .args(&rev_args)
            .output()
            .context("spawning git rev-list for shallow")?;
        if !output.status.success() {
            anyhow::bail!(
                "git rev-list failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let rev_stdout = String::from_utf8_lossy(&output.stdout);

        // Collect boundary OIDs (excluded parents, prefixed with '-').
        let boundary_set: std::collections::HashSet<ObjectId> = rev_stdout
            .lines()
            .filter_map(|l| l.strip_prefix('-'))
            .filter_map(|l| {
                let hex = l.split_whitespace().next().unwrap_or(l);
                ObjectId::from_hex(hex.as_bytes()).ok()
            })
            .collect();

        // A commit is a shallow root if any of its parents is in the boundary.
        let mut shallow = Vec::new();
        for line in rev_stdout.lines() {
            if line.starts_with('-') || line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let commit_hex = parts.next().unwrap_or("");
            let commit = match ObjectId::from_hex(commit_hex.as_bytes()) {
                Ok(oid) => oid,
                Err(_) => continue,
            };
            if parts.any(|p| {
                ObjectId::from_hex(p.as_bytes())
                    .map(|oid| boundary_set.contains(&oid))
                    .unwrap_or(false)
            }) {
                shallow.push(commit);
            }
        }

        // Step 2: `git pack-objects --revs --stdout` with `--shallow` lines.
        // git's own pack-objects understands `--shallow <oid>` on stdin and
        // limits the traversal accordingly, producing the correct pack.
        let mut pack_args = vec![
            "pack-objects".to_string(),
            "--revs".to_string(),
            "--stdout".to_string(),
            "--progress".to_string(),
        ];
        if opts.thin_pack {
            pack_args.push("--thin".to_string());
        }
        if let Some(ref filter) = opts.filter {
            use crate::backend::Filter;
            let spec = match filter {
                Filter::BlobNone => "blob:none",
                Filter::TreeNone => "tree:0",
            };
            pack_args.push(format!("--filter={spec}"));
        }

        let mut child = git_cmd(repo)
            .args(&pack_args)
            .stdin(Stdio::piped())
            .spawn()
            .context("spawning git pack-objects for shallow")?;

        let mut stdin = child.stdin.take().unwrap();
        for oid in want {
            writeln!(stdin, "{}", oid.to_hex())?;
        }
        for oid in have {
            writeln!(stdin, "^{}", oid.to_hex())?;
        }
        for oid in &shallow {
            writeln!(stdin, "--shallow {}", oid.to_hex())?;
        }
        drop(stdin);

        let (progress_tx, progress_rx) = mpsc::channel();
        let stderr = child.stderr.take().unwrap();
        let stderr_buf = spawn_stderr_progress(stderr, progress_tx);

        let stdout = child.stdout.take().unwrap();
        let reader = ProgressChildReader {
            stdout,
            child: Some(child),
            stderr_buf,
        };

        Ok(PackOutput {
            reader: Box::new(reader),
            shallow,
            progress: Some(progress_rx),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    use futures_lite::future::block_on;

    /// Create a bare repo with known commits and refs for testing.
    ///
    /// Layout mirrors `FsGitoxide::tests::test_bare_repo`.
    fn test_bare_repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("test.git");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        let git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "t@t.com")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "t@t.com")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        git(&work, &["init", "-b", "main"]);
        git(&work, &["config", "user.email", "t@t.com"]);
        git(&work, &["config", "user.name", "T"]);
        git(&work, &["config", "commit.gpgsign", "false"]);
        std::fs::write(work.join("README.md"), "# Demo\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "Initial"]);
        std::fs::write(work.join("hello.txt"), "hello\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "Add hello.txt"]);

        git(&work, &["checkout", "-b", "dev"]);
        std::fs::write(work.join("dev.txt"), "dev\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "Dev commit"]);
        git(&work, &["checkout", "main"]);
        git(&work, &["tag", "v1.0.0"]);

        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&work, &["push", "--mirror", "origin"]);
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        (dir, bare)
    }

    #[test]
    fn test_init_repo_creates_bare_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("test.git");
        assert!(!repo_path.exists());
        block_on(FsGitCli.init_repo(&repo_path)).unwrap();
        assert!(repo_path.exists());
        // Calling again is a no-op
        block_on(FsGitCli.init_repo(&repo_path)).unwrap();
    }

    #[test]
    fn list_refs_returns_head_and_branches() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let snap = block_on(FsGitCli.list_refs(&repo)).unwrap();

        let head = snap.head.as_ref().expect("HEAD should exist");
        assert_eq!(
            head.symref_target.as_deref(),
            Some("refs/heads/main"),
            "HEAD should be a symref to main"
        );

        let ref_names: Vec<&str> = snap.refs.iter().map(|r| r.name.as_str()).collect();
        assert!(ref_names.contains(&"refs/heads/main"), "missing main");
        assert!(ref_names.contains(&"refs/heads/dev"), "missing dev");
        assert!(ref_names.contains(&"refs/tags/v1.0.0"), "missing tag");

        let main_ref = snap
            .refs
            .iter()
            .find(|r| r.name == "refs/heads/main")
            .unwrap();
        assert_eq!(head.oid, main_ref.oid, "HEAD oid should match main");

        let tag = snap
            .refs
            .iter()
            .find(|r| r.name == "refs/tags/v1.0.0")
            .unwrap();
        assert!(
            tag.peeled.is_none(),
            "lightweight tag should not have peeled oid"
        );
    }

    #[test]
    fn refs_snapshot_as_upload_pack_v1() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let snap = block_on(FsGitCli.list_refs(&repo)).unwrap();
        let v1 = snap.as_upload_pack_v1();

        assert!(!v1.is_empty());
        assert_eq!(v1[0].1, "HEAD");
        for (_, name) in &v1[1..] {
            assert!(
                name.starts_with("refs/"),
                "expected refs/ prefix, got {name}"
            );
        }
    }

    #[test]
    fn refs_snapshot_as_receive_pack() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let snap = block_on(FsGitCli.list_refs(&repo)).unwrap();
        let rp = snap.as_receive_pack();

        for (_, name) in &rp {
            assert_ne!(name, "HEAD", "receive-pack should not include HEAD");
            assert!(name.starts_with("refs/"));
        }
    }

    #[test]
    fn resolve_ref_existing_and_nonexistent() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();

        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main")).unwrap();
        assert!(main_oid.is_some(), "main should resolve");

        let dev_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/dev")).unwrap();
        assert!(dev_oid.is_some(), "dev should resolve");
        assert_ne!(main_oid, dev_oid, "main and dev should differ");

        let none = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/nonexistent")).unwrap();
        assert!(none.is_none(), "nonexistent ref should return None");
    }

    #[test]
    fn has_object_and_has_objects() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();

        assert!(block_on(FsGitCli.has_object(&repo, &main_oid)).unwrap());

        let fake_oid = ObjectId::from_hex(b"0000000000000000000000000000000000000001").unwrap();
        assert!(!block_on(FsGitCli.has_object(&repo, &fake_oid)).unwrap());

        let results = block_on(FsGitCli.has_objects(&repo, &[main_oid, fake_oid])).unwrap();
        assert_eq!(results, vec![true, false]);
    }

    #[test]
    fn update_refs_creates_new_ref() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();

        block_on(FsGitCli.update_refs(
            &repo,
            &[RefUpdate {
                old_oid: ObjectId::null(gix_hash::Kind::Sha1),
                new_oid: main_oid,
                refname: "refs/heads/new-branch".to_string(),
            }],
        ))
        .unwrap();

        let resolved = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/new-branch")).unwrap();
        assert_eq!(resolved, Some(main_oid));
    }

    #[test]
    fn compute_push_kind_create() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();

        let kind = block_on(FsGitCli.compute_push_kind(
            &repo,
            &RefUpdate {
                old_oid: ObjectId::null(gix_hash::Kind::Sha1),
                new_oid: main_oid,
                refname: "refs/heads/new".to_string(),
            },
        ));
        assert_eq!(kind, PushKind::Create);
    }

    #[test]
    fn compute_push_kind_delete() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();

        let kind = block_on(FsGitCli.compute_push_kind(
            &repo,
            &RefUpdate {
                old_oid: main_oid,
                new_oid: ObjectId::null(gix_hash::Kind::Sha1),
                refname: "refs/heads/main".to_string(),
            },
        ));
        assert_eq!(kind, PushKind::Delete);
    }

    #[test]
    fn compute_push_kind_fast_forward() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();
        let dev_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/dev"))
            .unwrap()
            .unwrap();

        let kind = block_on(FsGitCli.compute_push_kind(
            &repo,
            &RefUpdate {
                old_oid: main_oid,
                new_oid: dev_oid,
                refname: "refs/heads/main".to_string(),
            },
        ));
        assert_eq!(kind, PushKind::FastForward);
    }

    #[test]
    fn compute_push_kind_force_push() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();
        let dev_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/dev"))
            .unwrap()
            .unwrap();

        let kind = block_on(FsGitCli.compute_push_kind(
            &repo,
            &RefUpdate {
                old_oid: dev_oid,
                new_oid: main_oid,
                refname: "refs/heads/main".to_string(),
            },
        ));
        assert_eq!(kind, PushKind::ForcePush);
    }

    #[test]
    fn build_pack_returns_valid_pack_data() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();

        let mut output = block_on(FsGitCli.build_pack(
            &repo,
            &[main_oid],
            &[],
            &PackOptions {
                deepen: None,
                filter: None,
                thin_pack: false,
            },
        ))
        .unwrap();

        let mut data = Vec::new();
        io::Read::read_to_end(&mut output.reader, &mut data).unwrap();

        assert!(data.len() >= 12, "pack too short: {} bytes", data.len());
        assert_eq!(&data[0..4], b"PACK", "pack should start with PACK magic");
    }

    #[test]
    fn build_pack_with_have_produces_smaller_pack() {
        let (_dir, bare) = test_bare_repo();
        let repo = block_on(FsGitCli.open(&bare)).unwrap();
        let main_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/main"))
            .unwrap()
            .unwrap();
        let dev_oid = block_on(FsGitCli.resolve_ref(&repo, "refs/heads/dev"))
            .unwrap()
            .unwrap();

        let mut full = block_on(FsGitCli.build_pack(
            &repo,
            &[dev_oid],
            &[],
            &PackOptions {
                deepen: None,
                filter: None,
                thin_pack: false,
            },
        ))
        .unwrap();
        let mut full_data = Vec::new();
        io::Read::read_to_end(&mut full.reader, &mut full_data).unwrap();

        let mut incr = block_on(FsGitCli.build_pack(
            &repo,
            &[dev_oid],
            &[main_oid],
            &PackOptions {
                deepen: None,
                filter: None,
                thin_pack: false,
            },
        ))
        .unwrap();
        let mut incr_data = Vec::new();
        io::Read::read_to_end(&mut incr.reader, &mut incr_data).unwrap();

        assert!(
            incr_data.len() < full_data.len(),
            "incremental pack ({} bytes) should be smaller than full pack ({} bytes)",
            incr_data.len(),
            full_data.len()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quarantine_lifecycle() {
        let (_dir, bare) = test_bare_repo();
        let (pack, commit) = crate::backend::quarantine_tests::pack_of_main(&bare).await;
        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        FsGitCli.init_repo(&target).await.unwrap();
        crate::backend::quarantine_tests::quarantine_lifecycle(
            &FsGitCli, &pack, commit, &target, true,
        )
        .await;
    }
}
