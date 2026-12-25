//! Backend-agnostic checks of the push quarantine contract, run by each
//! backend's unit tests.

use std::path::{Path, PathBuf};

use gix::ObjectId;

use super::{PackOptions, RefUpdate, StorageBackend};

/// Build a full pack of `refs/heads/main` from the repo at `source`, using
/// [`FsGitoxide`](super::fs_gitoxide::FsGitoxide).  Returns the pack bytes
/// and the commit id.
pub(crate) async fn pack_of_main(source: &Path) -> (Vec<u8>, ObjectId) {
    use super::fs_gitoxide::FsGitoxide;
    let repo = FsGitoxide.open(&source.to_path_buf()).await.unwrap();
    let main = FsGitoxide
        .resolve_ref(&repo, "refs/heads/main")
        .await
        .unwrap()
        .expect("source has refs/heads/main");
    let mut output = FsGitoxide
        .build_pack(
            &repo,
            &[main],
            &[],
            &PackOptions {
                deepen: None,
                filter: None,
                thin_pack: false,
            },
        )
        .await
        .unwrap();
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut output.reader, &mut data).unwrap();
    (data, main)
}

fn create(refname: &str, oid: ObjectId) -> RefUpdate {
    RefUpdate {
        old_oid: ObjectId::null(gix_hash::Kind::Sha1),
        new_oid: oid,
        refname: refname.into(),
    }
}

/// No `tmp_objdir-incoming-*` directory left behind in a filesystem repo.
fn assert_no_quarantine_dirs(target: &Path) {
    let objects = target.join("objects");
    if !objects.exists() {
        return; // not a filesystem backend
    }
    for entry in std::fs::read_dir(objects).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !name
                .to_string_lossy()
                .starts_with(super::fs_gitoxide::QUARANTINE_PREFIX),
            "quarantine dir {name:?} left behind"
        );
    }
}

/// Exercise quarantine → view → discard, quarantine → promote, and a stale
/// promote, against an empty repository at `target` (already initialised).
///
/// `isolated` says whether the backend keeps quarantined objects out of the
/// live store (every backend except KV, which writes them in place).
pub(crate) async fn quarantine_lifecycle<B: StorageBackend<RepoId = PathBuf>>(
    backend: &B,
    pack: &[u8],
    commit: ObjectId,
    target: &Path,
    isolated: bool,
) {
    let target_id = target.to_path_buf();
    let live = backend.open(&target_id).await.unwrap();

    // --- Quarantine, look through the view, then discard. ---
    let q = backend
        .quarantine_pack(&live, pack)
        .await
        .unwrap()
        .expect("non-empty pack");
    if isolated {
        assert!(
            !backend.has_object(&live, &commit).await.unwrap(),
            "quarantined object visible in the live repository"
        );
    }
    let view = backend.quarantine_view(&live, &q).await.unwrap();
    assert!(backend.has_object(&view, &commit).await.unwrap());
    let info = backend.read_commit_info(&view, commit).await.unwrap();
    assert_eq!(info.oid, commit);
    let meta = backend.inspect_quarantine(&q).await.unwrap();
    assert!(meta.commits().any(|c| c.oid == commit));
    drop(view);
    backend.discard(q).await;

    let live = backend.open(&target_id).await.unwrap();
    if isolated {
        assert!(
            !backend.has_object(&live, &commit).await.unwrap(),
            "discarded object visible in the live repository"
        );
    }
    assert_eq!(
        backend.resolve_ref(&live, "refs/heads/main").await.unwrap(),
        None
    );
    assert_no_quarantine_dirs(target);

    // --- Quarantine and promote. ---
    let q = backend.quarantine_pack(&live, pack).await.unwrap().unwrap();
    backend
        .promote(&live, q, &[create("refs/heads/main", commit)])
        .await
        .unwrap();
    let live = backend.open(&target_id).await.unwrap();
    assert!(backend.has_object(&live, &commit).await.unwrap());
    assert_eq!(
        backend.resolve_ref(&live, "refs/heads/main").await.unwrap(),
        Some(commit)
    );
    assert_no_quarantine_dirs(target);

    // --- A stale promote fails, moves no ref, and cleans up. ---
    let q = backend.quarantine_pack(&live, pack).await.unwrap().unwrap();
    let err = backend
        .promote(
            &live,
            q,
            &[
                create("refs/heads/other", commit),
                // Wrong old value: the whole promote must fail.
                RefUpdate {
                    old_oid: ObjectId::from_hex(b"1111111111111111111111111111111111111111")
                        .unwrap(),
                    new_oid: commit,
                    refname: "refs/heads/main".into(),
                },
            ],
        )
        .await;
    assert!(err.is_err(), "stale promote should fail");
    let live = backend.open(&target_id).await.unwrap();
    assert_eq!(
        backend
            .resolve_ref(&live, "refs/heads/other")
            .await
            .unwrap(),
        None,
        "failed promote moved a ref"
    );
    assert_no_quarantine_dirs(target);

    // --- An empty pack yields no quarantine. ---
    let mut empty = Vec::new();
    empty.extend_from_slice(b"PACK");
    empty.extend_from_slice(&2u32.to_be_bytes());
    empty.extend_from_slice(&0u32.to_be_bytes());
    assert!(backend
        .quarantine_pack(&live, &empty[..])
        .await
        .unwrap()
        .is_none());
    assert!(backend
        .quarantine_pack(&live, &[][..])
        .await
        .unwrap()
        .is_none());
}

/// A bare repository with one commit on `refs/heads/main`, for tests that
/// need a pack to push.
pub(crate) fn source_repo() -> (tempfile::TempDir, PathBuf) {
    use std::process::{Command, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("source.git");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "t@t.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "t@t.com")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    };
    git(&work, &["init", "-b", "main"]);
    git(&work, &["config", "commit.gpgsign", "false"]);
    std::fs::write(work.join("README.md"), "# Demo\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "Initial"]);
    git(
        dir.path(),
        &["clone", "--bare", "-q", "work", bare.to_str().unwrap()],
    );
    (dir, bare)
}
