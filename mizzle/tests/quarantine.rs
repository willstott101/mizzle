//! Pushed objects stay out of the repository until auth passes, and pushes
//! over `max_pack_bytes` are refused.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

use mizzle::traits::{Comparison, RepoAccess};

/// Allows or denies every push at the content-auth stage, after the pack has
/// been received.
#[derive(Clone)]
struct Gate {
    repo: PathBuf,
    allow: bool,
}

impl RepoAccess for Gate {
    type RepoId = PathBuf;
    type PushContext = ();

    fn repo_id(&self) -> &PathBuf {
        &self.repo
    }

    fn authorize_push(&self, _ctx: &(), _push: &dyn Comparison<'_>) -> Result<(), String> {
        if self.allow {
            Ok(())
        } else {
            Err("push denied by test".into())
        }
    }
}

/// Clone the server's repo and add one commit to `main`.  Returns the clone
/// directory and the new commit id.
fn clone_and_commit(port: u16, dir: &Path, contents: &[u8]) -> anyhow::Result<(PathBuf, String)> {
    let url = format!("http://localhost:{port}/test.git");
    common::run_git(dir, ["clone", "--branch", "main", &url, "test"])?;
    let repo = dir.join("test");
    fs::write(repo.join("pushed.bin"), contents)?;
    common::run_git(&repo, ["add", "."])?;
    common::run_git(&repo, ["commit", "-m", "pushed"])?;
    let head = common::run_git(&repo, ["rev-parse", "HEAD"])?;
    Ok((repo, head))
}

/// Contents git can't compress or delta, so the pack is about this size.
fn incompressible(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn ls_remote_main(port: u16) -> anyhow::Result<String> {
    let dir = tempdir()?;
    let out = common::run_git(
        dir.path(),
        [
            "ls-remote",
            &format!("http://localhost:{port}/test.git"),
            "refs/heads/main",
        ],
    )?;
    Ok(out
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string())
}

/// Whether the server will serve `oid` to a client that asks for it by id
/// (from a fresh, empty repository).
fn fetchable_by_id(port: u16, oid: &str) -> anyhow::Result<bool> {
    let dir = tempdir()?;
    common::run_git(dir.path(), ["init", "-q"])?;
    let url = format!("http://localhost:{port}/test.git");
    Ok(common::run_git(dir.path(), ["fetch", "-q", &url, oid]).is_ok())
}

/// Every pack file and quarantine directory under `objects/`.
fn object_store_entries(bare: &Path) -> Vec<String> {
    let objects = bare.join("objects");
    let mut entries: Vec<String> = fs::read_dir(objects.join("pack"))
        .unwrap()
        .map(|e| format!("pack/{}", e.unwrap().file_name().to_string_lossy()))
        .collect();
    entries.extend(
        fs::read_dir(&objects)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("tmp_objdir")),
    );
    entries.sort();
    entries
}

dual_backend_access_test!(rejected_push_leaves_no_objects, |backend| {
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();
    let before = object_store_entries(&bare);
    let main_before = common::run_git(&bare, ["rev-parse", "refs/heads/main"])?;

    let server = common::axum_access_server_with_backend(bare.clone(), backend, |rp| Gate {
        repo: PathBuf::from(rp.as_ref()),
        allow: false,
    });
    let dir = tempdir()?;
    let (repo, new_commit) = clone_and_commit(server.port, dir.path(), b"secret\n")?;

    let push = common::run_git(&repo, ["push", "origin", "main"]);
    let err = push.expect_err("push should be rejected").to_string();
    assert!(
        err.contains("push denied by test"),
        "unexpected error: {err}"
    );
    assert!(
        !fetchable_by_id(server.port, &new_commit)?,
        "rejected commit was served"
    );
    server.stop();

    assert_eq!(
        common::run_git(&bare, ["rev-parse", "refs/heads/main"])?,
        main_before
    );
    assert!(
        common::run_git(&bare, ["cat-file", "-e", &new_commit]).is_err(),
        "rejected commit {new_commit} is in the repository"
    );
    assert_eq!(
        object_store_entries(&bare),
        before,
        "rejected push changed the object store"
    );
    Ok(())
});

dual_backend_access_test!(accepted_push_lands_and_cleans_up, |backend| {
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();

    let server = common::axum_access_server_with_backend(bare.clone(), backend, |rp| Gate {
        repo: PathBuf::from(rp.as_ref()),
        allow: true,
    });
    let dir = tempdir()?;
    let (repo, new_commit) = clone_and_commit(server.port, dir.path(), b"hello\n")?;
    common::run_git(&repo, ["push", "origin", "main"])?;
    server.stop();

    assert_eq!(
        common::run_git(&bare, ["rev-parse", "refs/heads/main"])?,
        new_commit
    );
    common::run_git(&bare, ["fsck", "--connectivity-only"])?;
    assert!(
        object_store_entries(&bare)
            .iter()
            .all(|e| !e.starts_with("tmp_objdir") && !e.ends_with(".keep")),
        "quarantine left behind: {:?}",
        object_store_entries(&bare)
    );
    Ok(())
});

dual_backend_access_test!(oversized_pack_rejected, |backend| {
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();
    let main_before = common::run_git(&bare, ["rev-parse", "refs/heads/main"])?;
    let before = object_store_entries(&bare);

    let limits = mizzle::serve::ProtocolLimits {
        max_pack_bytes: Some(16 * 1024),
        ..Default::default()
    };
    let server = common::axum_access_server_with_limits(bare.clone(), backend, limits, |rp| Gate {
        repo: PathBuf::from(rp.as_ref()),
        allow: true,
    });
    let dir = tempdir()?;
    let (repo, new_commit) = clone_and_commit(server.port, dir.path(), &incompressible(64 * 1024))?;

    let push = common::run_git(&repo, ["push", "origin", "main"]);
    let err = push
        .expect_err("oversized push should be rejected")
        .to_string();
    assert!(
        err.contains("pack exceeds the maximum size of 16384 bytes"),
        "unexpected error: {err}"
    );
    server.stop();

    assert_eq!(
        common::run_git(&bare, ["rev-parse", "refs/heads/main"])?,
        main_before
    );
    assert!(common::run_git(&bare, ["cat-file", "-e", &new_commit]).is_err());
    assert_eq!(object_store_entries(&bare), before);
    Ok(())
});

/// The client must see the rejection reason even when the server decides long
/// before the upload is finished.
fn assert_large_push_rejected_with(port: u16, expected: &str) -> anyhow::Result<()> {
    let dir = tempdir()?;
    let (repo, _) = clone_and_commit(port, dir.path(), &incompressible(8 * 1024 * 1024))?;
    let err = common::run_git(&repo, ["push", "origin", "main"])
        .expect_err("push should be rejected")
        .to_string();
    assert!(err.contains(expected), "unexpected error: {err}");
    Ok(())
}

dual_backend_access_test!(far_oversized_pack_reports_reason, |backend| {
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();
    let limits = mizzle::serve::ProtocolLimits {
        max_pack_bytes: Some(16 * 1024),
        ..Default::default()
    };
    let server = common::axum_access_server_with_limits(bare, backend, limits, |rp| Gate {
        repo: PathBuf::from(rp.as_ref()),
        allow: true,
    });
    assert_large_push_rejected_with(server.port, "pack exceeds the maximum size of 16384 bytes")?;
    server.stop();
    Ok(())
});

/// Rejects every push from its ref names alone, before the pack is read.
#[derive(Clone)]
struct PreliminaryDeny(PathBuf);

impl RepoAccess for PreliminaryDeny {
    type RepoId = PathBuf;
    type PushContext = ();

    fn repo_id(&self) -> &PathBuf {
        &self.0
    }

    fn authorize_preliminary(&self, _refs: &[mizzle::traits::PushRef<'_>]) -> Result<(), String> {
        Err("denied before upload".into())
    }
}

dual_backend_access_test!(preliminary_reject_of_large_push_reports_reason, |backend| {
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();
    let server = common::axum_access_server_with_backend(bare, backend, |rp| {
        PreliminaryDeny(PathBuf::from(rp.as_ref()))
    });
    assert_large_push_rejected_with(server.port, "denied before upload")?;
    server.stop();
    Ok(())
});

dual_backend_access_test!(small_pack_within_limit_accepted, |backend| {
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();

    let limits = mizzle::serve::ProtocolLimits {
        max_pack_bytes: Some(1024 * 1024),
        ..Default::default()
    };
    let server = common::axum_access_server_with_limits(bare.clone(), backend, limits, |rp| Gate {
        repo: PathBuf::from(rp.as_ref()),
        allow: true,
    });
    let dir = tempdir()?;
    let (repo, new_commit) = clone_and_commit(server.port, dir.path(), &incompressible(4 * 1024))?;
    common::run_git(&repo, ["push", "origin", "main"])?;
    server.stop();

    assert_eq!(
        common::run_git(&bare, ["rev-parse", "refs/heads/main"])?,
        new_commit
    );
    Ok(())
});

// The SQL backend has no on-disk repository to inspect, so check through the
// server: the rejected commit must not be served, the accepted one must.
#[cfg(feature = "sql")]
#[test]
fn sql_push_quarantine() -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let _guard = rt.enter();
    let temprepo = common::temprepo()?;
    let bare = temprepo.path();
    let backend = common::sql_backend_from_fs(&bare);
    let main_before = common::run_git(&bare, ["rev-parse", "refs/heads/main"])?;

    // Rejected push.
    let server =
        common::axum_access_server_with_backend(bare.clone(), backend.clone(), |rp| Gate {
            repo: PathBuf::from(rp.as_ref()),
            allow: false,
        });
    let dir = tempdir()?;
    let (repo, rejected) = clone_and_commit(server.port, dir.path(), b"secret\n")?;
    let err = common::run_git(&repo, ["push", "origin", "main"])
        .expect_err("push should be rejected")
        .to_string();
    assert!(
        err.contains("push denied by test"),
        "unexpected error: {err}"
    );
    assert_eq!(ls_remote_main(server.port)?, main_before);
    // Fetching the rejected commit by id must fail: it was never promoted.
    assert!(
        !fetchable_by_id(server.port, &rejected)?,
        "rejected commit was served"
    );
    server.stop();

    // Accepted push (a thin pack against the SQL store).
    let server = common::axum_access_server_with_backend(bare.clone(), backend, |rp| Gate {
        repo: PathBuf::from(rp.as_ref()),
        allow: true,
    });
    let dir = tempdir()?;
    let (repo, accepted) = clone_and_commit(server.port, dir.path(), b"hello\n")?;
    common::run_git(&repo, ["push", "origin", "main"])?;
    assert_eq!(ls_remote_main(server.port)?, accepted);
    assert!(fetchable_by_id(server.port, &accepted)?);
    let dir = tempdir()?;
    common::run_git(
        dir.path(),
        [
            "clone",
            &format!("http://localhost:{}/test.git", server.port),
            "check",
        ],
    )?;
    common::run_git(&dir.path().join("check"), ["fsck"])?;
    server.stop();
    Ok(())
}
