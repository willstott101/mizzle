//! SQL storage backend.
//!
//! Stores objects, refs, and the commit-parent graph in a SQL database
//! (initially SQLite via `sqlx`).  Pack files are cached on the local
//! filesystem.
//!
//! See `design/sql-backend-plan.md` for the phased implementation plan.

mod graph;
mod objects;
mod quarantine;
mod refs;
pub(crate) mod schema;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use futures_lite::AsyncRead;

use anyhow::{Context, Result};
use gix::ObjectId;
use sqlx::SqlitePool;

use crate::auth_types::{CommitInfo, RefDiff};
use crate::backend::{
    PackMetadata, PackOptions, PackOutput, ReachableError, RefUpdate, RefsSnapshot, StorageBackend,
};
use crate::traits::PushKind;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// SQL storage backend.
///
/// `RepoId` is [`PathBuf`] for test-harness compatibility — the path has no
/// filesystem meaning; it is a unique key in the `repositories` table.
#[derive(Clone)]
pub struct SqlBackend {
    pool: SqlitePool,
    /// Directory for cached pack files.
    pack_cache_dir: PathBuf,
}

/// Per-request handle for an opened repository.
pub struct SqlRepo {
    pool: SqlitePool,
    /// Row id in the `repositories` table.
    repo_db_id: i64,
    /// Set on a quarantine view: reads also see this quarantine's rows.
    quarantine: Option<i64>,
}

impl SqlRepo {
    fn scope(&self) -> Scope {
        Scope {
            repo: self.repo_db_id,
            quarantine: self.quarantine,
        }
    }
}

/// Which rows a read can see: one repository's live rows, plus optionally
/// one quarantine's staged rows.
#[derive(Clone, Copy)]
pub(super) struct Scope {
    pub(super) repo: i64,
    pub(super) quarantine: Option<i64>,
}

impl Scope {
    /// Live rows only: what fetch serves.
    pub(super) fn live(repo: i64) -> Self {
        Scope {
            repo,
            quarantine: None,
        }
    }

    /// Table expression for objects, with the `objects` table's columns.
    pub(super) fn objects(&self) -> String {
        match self.quarantine {
            None => "objects".into(),
            // `q` is an i64 from our own table, so inlining it is safe.
            Some(q) => format!(
                "(SELECT repo_id, oid, kind, data FROM objects \
                  UNION ALL \
                  SELECT repo_id, oid, kind, data FROM quarantine_objects \
                   WHERE quarantine_id = {q})"
            ),
        }
    }

    /// Table expression for the commit graph, with `commit_parents`' columns.
    pub(super) fn parents(&self) -> String {
        match self.quarantine {
            None => "commit_parents".into(),
            Some(q) => format!(
                "(SELECT repo_id, commit_oid, parent_oid, position FROM commit_parents \
                  UNION ALL \
                  SELECT repo_id, commit_oid, parent_oid, position FROM quarantine_parents \
                   WHERE quarantine_id = {q})"
            ),
        }
    }
}

/// A pushed pack staged in the `quarantine_*` tables until auth passes.
pub struct SqlQuarantine {
    id: i64,
    /// Wrapped in `Mutex<Option<…>>` so `inspect_quarantine` (which takes
    /// `&self`) can move the metadata out.  The protocol calls it once.
    metadata: Mutex<Option<PackMetadata>>,
    pool: SqlitePool,
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

impl SqlBackend {
    /// Create a new `SqlBackend` from an existing connection pool.
    ///
    /// Runs `ensure_schema` to create tables if they do not exist.
    pub async fn new(pool: SqlitePool, pack_cache_dir: PathBuf) -> Result<Self> {
        schema::ensure_schema(&pool).await?;
        Ok(Self {
            pool,
            pack_cache_dir,
        })
    }

    /// Returns the pack cache directory.  Intended for test assertions.
    pub fn pack_cache_dir(&self) -> &Path {
        &self.pack_cache_dir
    }
}

// ---------------------------------------------------------------------------
// StorageBackend impl
// ---------------------------------------------------------------------------

impl StorageBackend for SqlBackend {
    type RepoId = PathBuf;
    type Repo = SqlRepo;
    type Quarantine = SqlQuarantine;

    fn open(&self, id: &PathBuf) -> impl std::future::Future<Output = Result<SqlRepo>> + Send {
        let pool = self.pool.clone();
        let path = id.to_string_lossy().to_string();
        async move {
            let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM repositories WHERE path = ?")
                .bind(&path)
                .fetch_optional(&pool)
                .await
                .context("looking up repository")?;

            match row {
                Some((db_id,)) => Ok(SqlRepo {
                    pool,
                    repo_db_id: db_id,
                    quarantine: None,
                }),
                None => anyhow::bail!("{path:?} does not appear to be a git repository"),
            }
        }
    }

    fn init_repo(&self, repo: &PathBuf) -> impl std::future::Future<Output = Result<()>> + Send {
        let pool = self.pool.clone();
        let path = repo.to_string_lossy().to_string();
        async move {
            sqlx::query("INSERT OR IGNORE INTO repositories (path) VALUES (?)")
                .bind(&path)
                .execute(&pool)
                .await
                .context("initialising repository")?;
            Ok(())
        }
    }

    fn list_refs(
        &self,
        repo: &SqlRepo,
    ) -> impl std::future::Future<Output = Result<RefsSnapshot>> + Send {
        let pool = repo.pool.clone();
        let db_id = repo.repo_db_id;
        async move { refs::list_refs(&pool, db_id).await }
    }

    fn resolve_ref(
        &self,
        repo: &SqlRepo,
        refname: &str,
    ) -> impl std::future::Future<Output = Result<Option<ObjectId>>> + Send {
        let pool = repo.pool.clone();
        let db_id = repo.repo_db_id;
        let refname = refname.to_string();
        async move { refs::resolve_ref(&pool, db_id, &refname).await }
    }

    fn update_refs(
        &self,
        repo: &SqlRepo,
        updates: &[RefUpdate],
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        // Copy the update data into owned tuples so the future is 'static + Send.
        let owned: Vec<(ObjectId, ObjectId, String)> = updates
            .iter()
            .map(|u| (u.old_oid, u.new_oid, u.refname.clone()))
            .collect();
        let pool = repo.pool.clone();
        let db_id = repo.repo_db_id;
        async move { refs::update_refs_owned(&pool, db_id, &owned).await }
    }

    fn has_object(
        &self,
        repo: &SqlRepo,
        oid: &ObjectId,
    ) -> impl std::future::Future<Output = Result<bool>> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        let oid = *oid;
        async move { objects::has_object(&pool, scope, &oid).await }
    }

    fn has_objects(
        &self,
        repo: &SqlRepo,
        oids: &[ObjectId],
    ) -> impl std::future::Future<Output = Result<Vec<bool>>> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        let oids = oids.to_vec();
        async move { objects::has_objects(&pool, scope, &oids).await }
    }

    fn read_commit_info(
        &self,
        repo: &SqlRepo,
        oid: ObjectId,
    ) -> impl std::future::Future<Output = Result<CommitInfo>> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        async move { objects::read_commit_info(&pool, scope, oid).await }
    }

    fn read_blob(
        &self,
        repo: &SqlRepo,
        oid: ObjectId,
        cap: u64,
    ) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        async move { objects::read_blob(&pool, scope, oid, cap).await }
    }

    fn read_object_raw(
        &self,
        repo: &SqlRepo,
        oid: ObjectId,
        cap: u64,
    ) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        async move { objects::read_object_raw(&pool, scope, oid, cap).await }
    }

    fn compute_push_kind(
        &self,
        repo: &SqlRepo,
        update: &RefUpdate,
    ) -> impl std::future::Future<Output = PushKind> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        let old_oid = update.old_oid;
        let new_oid = update.new_oid;
        async move { graph::compute_push_kind(&pool, scope, old_oid, new_oid).await }
    }

    fn build_pack(
        &self,
        repo: &SqlRepo,
        want: &[ObjectId],
        have: &[ObjectId],
        opts: &PackOptions,
    ) -> impl std::future::Future<Output = Result<PackOutput>> + Send {
        let pool = repo.pool.clone();
        let db_id = repo.repo_db_id;
        let want = want.to_vec();
        let have = have.to_vec();
        let opts = PackOptions {
            deepen: opts.deepen,
            filter: opts.filter.clone(),
            thin_pack: opts.thin_pack,
        };
        let cache_dir = self.pack_cache_dir.clone();
        async move { objects::build_pack(&pool, db_id, &want, &have, &opts, &cache_dir).await }
    }

    fn quarantine_pack<R>(
        &self,
        repo: &SqlRepo,
        pack: R,
    ) -> impl std::future::Future<Output = Result<Option<SqlQuarantine>>> + Send
    where
        R: AsyncRead + Unpin + Send,
    {
        let pool = repo.pool.clone();
        let db_id = repo.repo_db_id;
        async move {
            let Some(staged) = crate::receive::stage_pack(pack, None).await? else {
                return Ok(None);
            };
            Ok(quarantine::quarantine_pack(&pool, db_id, staged.path())
                .await?
                .map(|(id, metadata)| SqlQuarantine {
                    id,
                    metadata: Mutex::new(Some(metadata)),
                    pool,
                }))
        }
    }

    fn quarantine_view(
        &self,
        repo: &SqlRepo,
        quarantine: &SqlQuarantine,
    ) -> impl std::future::Future<Output = Result<SqlRepo>> + Send {
        let view = SqlRepo {
            pool: repo.pool.clone(),
            repo_db_id: repo.repo_db_id,
            quarantine: Some(quarantine.id),
        };
        async move { Ok(view) }
    }

    fn inspect_quarantine(
        &self,
        quarantine: &SqlQuarantine,
    ) -> impl std::future::Future<Output = Result<PackMetadata>> + Send {
        let result = quarantine
            .metadata
            .lock()
            .map_err(|_| anyhow::anyhow!("metadata mutex poisoned"))
            .and_then(|mut guard| {
                guard
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("inspect_quarantine called more than once"))
            });
        async move { result }
    }

    fn promote(
        &self,
        repo: &SqlRepo,
        quarantine: SqlQuarantine,
        updates: &[RefUpdate],
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        let owned: Vec<(ObjectId, ObjectId, String)> = updates
            .iter()
            .map(|u| (u.old_oid, u.new_oid, u.refname.clone()))
            .collect();
        let pool = repo.pool.clone();
        let db_id = repo.repo_db_id;
        async move { quarantine::promote(&pool, db_id, quarantine.id, &owned).await }
    }

    fn discard(&self, quarantine: SqlQuarantine) -> impl std::future::Future<Output = ()> + Send {
        async move { quarantine::discard(&quarantine.pool, quarantine.id).await }
    }

    fn reachable_excluding(
        &self,
        repo: &SqlRepo,
        from: &[ObjectId],
        excluding: &[ObjectId],
        cap: usize,
    ) -> impl std::future::Future<Output = std::result::Result<Vec<ObjectId>, ReachableError>> + Send
    {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        let from = from.to_vec();
        let excluding = excluding.to_vec();
        async move { graph::reachable_excluding(&pool, scope, &from, &excluding, cap).await }
    }

    fn tree_diff(
        &self,
        repo: &SqlRepo,
        parent_tree: Option<ObjectId>,
        child_tree: ObjectId,
    ) -> impl std::future::Future<Output = Result<RefDiff>> + Send {
        let pool = repo.pool.clone();
        let scope = repo.scope();
        async move { objects::tree_diff(&pool, scope, parent_tree, child_tree).await }
    }
}
