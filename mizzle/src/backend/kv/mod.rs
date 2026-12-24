//! Transactional KV storage backend (TiKV-targeted PoC).
//!
//! Companion to [`SqlBackend`](super::sql::SqlBackend); same trait surface,
//! different storage engine.  See `design/kv-backend-plan.md` for the full
//! design rationale and key layout.
//!
//! This PoC implements the "spine" — `init_repo`, `open`, refs, object CRUD,
//! push quarantine — and the fetch path (`build_pack`,
//! graph traversal, `tree_diff`).  FDB-style chunking and progress reporting
//! are out of scope.

mod build_pack;
mod graph;
mod keys;
mod objects;
mod refs;
mod txn;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use gix::ObjectId;
use tikv_client::{Config, TransactionClient};

use crate::auth_types::{CommitInfo, RefDiff};
use crate::backend::{
    PackMetadata, PackOptions, PackOutput, ReachableError, RefUpdate, RefsSnapshot, StorageBackend,
};
use crate::traits::PushKind;

/// Transactional KV backend.
///
/// `db` is shared by-clone across all per-request handles — `TransactionClient`
/// is itself an Arc-wrapped pool internally.
#[derive(Clone)]
pub struct KvBackend {
    db: TransactionClient,
    pack_cache_dir: PathBuf,
}

/// Per-request handle for an opened repository.
pub struct KvRepo {
    db: TransactionClient,
    repo_id: u64,
}

/// A pushed pack whose objects are in the store but not yet accepted.
///
/// Unlike the filesystem and SQL backends, the KV backend writes pushed
/// objects straight to their final keys, alongside a `pending` marker, and
/// "promotes" by updating refs and deleting the marker in one transaction.
/// TiKV has no cheap rename, so a separate staging keyspace would mean
/// writing every pushed byte twice; this way a large push is written once,
/// and accepting it costs a single small transaction.
///
/// The trade-off: objects of a rejected push stay in the store (unreferenced)
/// until garbage collection, which does not exist yet.  They are never
/// reachable from a ref, so clones and ordinary fetches do not serve them,
/// but a client that already knows an object's id can `want` it directly.
/// A future GC must not delete unreferenced objects while any `pending`
/// marker for the repository is live: an in-flight push's objects are
/// unreferenced too, and may share keys with orphans of a rejected push.
pub struct KvQuarantine {
    /// `Mutex<Option<…>>` so `inspect_quarantine(&self)` can move the
    /// metadata out exactly once — same pattern as the SQL backend.
    metadata: Mutex<Option<PackMetadata>>,
    pending_key: Vec<u8>,
    db: TransactionClient,
}

/// A fresh 16-byte push id: wall-clock nanoseconds plus per-process random
/// bits, so ids from different servers don't collide.
fn new_push_id() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&nanos.to_be_bytes());
    id[8..].copy_from_slice(&hasher.finish().to_be_bytes());
    id
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

impl KvBackend {
    /// Connect to a TiKV cluster via its PD endpoints.
    pub async fn connect(pd_endpoints: Vec<String>, pack_cache_dir: PathBuf) -> Result<Self> {
        let db = TransactionClient::new(pd_endpoints)
            .await
            .context("connecting to TiKV PD")?;
        Ok(Self { db, pack_cache_dir })
    }

    /// Connect with an explicit [`Config`] (TLS, timeouts, etc.).
    pub async fn connect_with_config(
        pd_endpoints: Vec<String>,
        config: Config,
        pack_cache_dir: PathBuf,
    ) -> Result<Self> {
        let db = TransactionClient::new_with_config(pd_endpoints, config)
            .await
            .context("connecting to TiKV PD")?;
        Ok(Self { db, pack_cache_dir })
    }

    /// Wrap an already-connected client (test harnesses, advanced setup).
    pub fn from_client(db: TransactionClient, pack_cache_dir: PathBuf) -> Self {
        Self { db, pack_cache_dir }
    }

    /// Returns the pack cache directory.  Intended for test assertions.
    pub fn pack_cache_dir(&self) -> &Path {
        &self.pack_cache_dir
    }
}

async fn discard_inner(quarantine: KvQuarantine) {
    if let Err(e) = objects::delete_key(&quarantine.db, quarantine.pending_key).await {
        tracing::warn!("failed to delete pending push marker: {e:#}");
    }
}

// ---------------------------------------------------------------------------
// init / open
// ---------------------------------------------------------------------------

/// Atomically allocate (or look up) a `repo_id` for `path` and mark the
/// repository as existing.  Idempotent.
async fn init_repo_inner(db: &TransactionClient, path: &str) -> Result<u64> {
    // Fast path: read-only check whether the repo already has an id.
    let mut probe = db.begin_optimistic().await.context("begin probe txn")?;
    let probe_result: Result<Option<u64>> = async {
        match probe
            .get(keys::repo_index(path))
            .await
            .context("read repo_index")?
        {
            Some(bytes) => Ok(Some(decode_u64(&bytes).context("decoding repo_id")?)),
            None => Ok(None),
        }
    }
    .await;
    if let Some(id) = txn::finalize_read(&mut probe, probe_result).await? {
        return Ok(id);
    }

    // Slow path: allocate the next id, write the index entry + existence
    // marker, all under one pessimistic txn.
    let mut alloc = db
        .begin_pessimistic()
        .await
        .context("begin alloc txn for init_repo")?;
    let alloc_result: Result<u64> = async {
        // Re-check inside the pessimistic txn in case another writer raced us
        // between the probe and here.
        if let Some(bytes) = alloc
            .get(keys::repo_index(path))
            .await
            .context("re-check repo_index")?
        {
            return decode_u64(&bytes).context("decoding repo_id");
        }

        let counter_key = keys::next_repo_id();
        let next = match alloc
            .get_for_update(counter_key.clone())
            .await
            .context("read repo_id counter")?
        {
            Some(b) => decode_u64(&b).context("decoding repo_id counter")?,
            None => 1, // 0 is reserved.
        };

        alloc
            .put(counter_key, encode_u64(next + 1))
            .await
            .context("write repo_id counter")?;
        alloc
            .put(keys::repo_index(path), encode_u64(next))
            .await
            .context("write repo_index")?;
        alloc
            .put(keys::repo_meta(next, keys::REPO_META_EXISTS), Vec::new())
            .await
            .context("mark repo as existing")?;
        Ok(next)
    }
    .await;
    txn::finalize_write(&mut alloc, alloc_result).await
}

async fn open_inner(db: &TransactionClient, path: &str) -> Result<u64> {
    let mut txn = db.begin_optimistic().await.context("begin txn for open")?;
    let result: Result<u64> = async {
        let value = txn
            .get(keys::repo_index(path))
            .await
            .context("read repo_index")?;
        match value {
            Some(bytes) => decode_u64(&bytes).context("decoding repo_id"),
            None => anyhow::bail!("{path:?} does not appear to be a git repository"),
        }
    }
    .await;
    txn::finalize_read(&mut txn, result).await
}

fn encode_u64(v: u64) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

fn decode_u64(bytes: &[u8]) -> Result<u64> {
    let arr: [u8; 8] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected 8-byte u64, got {} bytes", bytes.len()))?;
    Ok(u64::from_be_bytes(arr))
}

// ---------------------------------------------------------------------------
// StorageBackend impl
// ---------------------------------------------------------------------------

impl StorageBackend for KvBackend {
    type RepoId = PathBuf;
    type Repo = KvRepo;
    type Quarantine = KvQuarantine;

    fn open(&self, id: &PathBuf) -> impl std::future::Future<Output = Result<KvRepo>> + Send {
        let db = self.db.clone();
        let path = id.to_string_lossy().to_string();
        async move {
            let repo_id = open_inner(&db, &path).await?;
            Ok(KvRepo { db, repo_id })
        }
    }

    fn init_repo(&self, repo: &PathBuf) -> impl std::future::Future<Output = Result<()>> + Send {
        let db = self.db.clone();
        let path = repo.to_string_lossy().to_string();
        async move {
            init_repo_inner(&db, &path).await?;
            Ok(())
        }
    }

    fn list_refs(
        &self,
        repo: &KvRepo,
    ) -> impl std::future::Future<Output = Result<RefsSnapshot>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move { refs::list_refs(&db, id).await }
    }

    fn resolve_ref(
        &self,
        repo: &KvRepo,
        refname: &str,
    ) -> impl std::future::Future<Output = Result<Option<ObjectId>>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        let refname = refname.to_string();
        async move { refs::resolve_ref(&db, id, &refname).await }
    }

    fn update_refs(
        &self,
        repo: &KvRepo,
        updates: &[RefUpdate],
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        // RefUpdate isn't Clone; copy field-by-field so the future is 'static.
        let owned: Vec<(ObjectId, ObjectId, String)> = updates
            .iter()
            .map(|u| (u.old_oid, u.new_oid, u.refname.clone()))
            .collect();
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move { refs::update_refs(&db, id, &owned).await }
    }

    fn has_object(
        &self,
        repo: &KvRepo,
        oid: &ObjectId,
    ) -> impl std::future::Future<Output = Result<bool>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        let oid = *oid;
        async move { objects::has_object(&db, id, &oid).await }
    }

    fn has_objects(
        &self,
        repo: &KvRepo,
        oids: &[ObjectId],
    ) -> impl std::future::Future<Output = Result<Vec<bool>>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        let oids = oids.to_vec();
        async move { objects::has_objects(&db, id, &oids).await }
    }

    fn read_commit_info(
        &self,
        repo: &KvRepo,
        oid: ObjectId,
    ) -> impl std::future::Future<Output = Result<CommitInfo>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move { refs::read_commit_info(&db, id, oid).await }
    }

    fn read_blob(
        &self,
        repo: &KvRepo,
        oid: ObjectId,
        cap: u64,
    ) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move { objects::read_blob(&db, id, oid, cap).await }
    }

    fn read_object_raw(
        &self,
        repo: &KvRepo,
        oid: ObjectId,
        cap: u64,
    ) -> impl std::future::Future<Output = Result<Option<Vec<u8>>>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move { objects::read_object_raw(&db, id, oid, cap).await }
    }

    fn compute_push_kind(
        &self,
        repo: &KvRepo,
        update: &RefUpdate,
    ) -> impl std::future::Future<Output = PushKind> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        let old_oid = update.old_oid;
        let new_oid = update.new_oid;
        async move { graph::compute_push_kind(&db, id, old_oid, new_oid).await }
    }

    fn build_pack(
        &self,
        repo: &KvRepo,
        want: &[ObjectId],
        have: &[ObjectId],
        opts: &PackOptions,
    ) -> impl std::future::Future<Output = Result<PackOutput>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        let want = want.to_vec();
        let have = have.to_vec();
        let opts = PackOptions {
            deepen: opts.deepen,
            filter: opts.filter.clone(),
            thin_pack: opts.thin_pack,
        };
        let cache_dir = self.pack_cache_dir.clone();
        async move { build_pack::build_pack(&db, id, &want, &have, &opts, &cache_dir).await }
    }

    fn quarantine_pack<R>(
        &self,
        repo: &KvRepo,
        pack: R,
    ) -> impl std::future::Future<Output = Result<Option<KvQuarantine>>> + Send
    where
        R: futures_lite::AsyncRead + Unpin + Send,
    {
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move {
            let Some(staged) = crate::receive::stage_pack(pack, None).await? else {
                return Ok(None);
            };
            let pending_key = keys::pending(id, &new_push_id());
            Ok(
                objects::quarantine_pack(&db, id, staged.path(), pending_key.clone())
                    .await?
                    .map(|metadata| KvQuarantine {
                        metadata: Mutex::new(Some(metadata)),
                        pending_key,
                        db,
                    }),
            )
        }
    }

    fn quarantine_view(
        &self,
        repo: &KvRepo,
        _quarantine: &KvQuarantine,
    ) -> impl std::future::Future<Output = Result<KvRepo>> + Send {
        // The objects are already at their final keys.
        let view = KvRepo {
            db: repo.db.clone(),
            repo_id: repo.repo_id,
        };
        async move { Ok(view) }
    }

    fn inspect_quarantine(
        &self,
        quarantine: &KvQuarantine,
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
        repo: &KvRepo,
        quarantine: KvQuarantine,
        updates: &[RefUpdate],
    ) -> impl std::future::Future<Output = Result<()>> + Send {
        let owned: Vec<(ObjectId, ObjectId, String)> = updates
            .iter()
            .map(|u| (u.old_oid, u.new_oid, u.refname.clone()))
            .collect();
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move {
            let result =
                refs::update_refs_and_delete(&db, id, &owned, Some(quarantine.pending_key.clone()))
                    .await;
            if result.is_err() {
                discard_inner(quarantine).await;
            }
            result
        }
    }

    fn discard(&self, quarantine: KvQuarantine) -> impl std::future::Future<Output = ()> + Send {
        discard_inner(quarantine)
    }

    fn reachable_excluding(
        &self,
        repo: &KvRepo,
        from: &[ObjectId],
        excluding: &[ObjectId],
        cap: usize,
    ) -> impl std::future::Future<Output = std::result::Result<Vec<ObjectId>, ReachableError>> + Send
    {
        let db = repo.db.clone();
        let id = repo.repo_id;
        let from = from.to_vec();
        let excluding = excluding.to_vec();
        async move { graph::reachable_excluding(&db, id, &from, &excluding, cap).await }
    }

    fn tree_diff(
        &self,
        repo: &KvRepo,
        parent_tree: Option<ObjectId>,
        child_tree: ObjectId,
    ) -> impl std::future::Future<Output = Result<RefDiff>> + Send {
        let db = repo.db.clone();
        let id = repo.repo_id;
        async move { build_pack::tree_diff(&db, id, parent_tree, child_tree).await }
    }
}
