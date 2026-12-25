//! Storage backend traits and types.
//!
//! The [`StorageBackend`] trait abstracts over how repository data is stored,
//! allowing alternative backends (filesystem with git CLI, SQL, distributed KV)
//! to be plugged in alongside the default [`FsGitoxide`](fs_gitoxide::FsGitoxide).

pub mod fs_git_cli;
pub mod fs_gitoxide;
#[cfg(feature = "tikv")]
pub mod kv;
pub mod pack_cache;
pub(crate) mod pack_file;
#[cfg(test)]
pub(crate) mod quarantine_tests;
#[cfg(feature = "sql")]
pub mod sql;

use std::future::Future;
use std::sync::mpsc;

use anyhow::Result;
use futures_lite::AsyncRead;
use gix::ObjectId;

use crate::auth_types::{CommitInfo, RefDiff};
use crate::traits::PushKind;

pub use crate::auth_types::TagInfo;
pub use mizzle_proto::pack::Filter;
pub use mizzle_proto::receive::RefUpdate;

// ---------------------------------------------------------------------------
// Pack inspection types
// ---------------------------------------------------------------------------

/// Metadata extracted from an ingested pack for auth inspection.
pub struct PackMetadata {
    pub objects: Vec<PackObject>,
}

impl PackMetadata {
    /// Iterate parsed commits in the order they appear in the pack.
    pub fn commits(&self) -> impl Iterator<Item = &CommitInfo> {
        self.objects.iter().filter_map(|o| match &o.kind {
            ObjectKind::Commit(c) => Some(c),
            _ => None,
        })
    }

    /// Iterate parsed tags in the order they appear in the pack.
    pub fn tags(&self) -> impl Iterator<Item = &TagInfo> {
        self.objects.iter().filter_map(|o| match &o.kind {
            ObjectKind::Tag(t) => Some(t),
            _ => None,
        })
    }

    /// O(n) lookup of a commit by oid.
    pub fn find_commit(&self, oid: &ObjectId) -> Option<&CommitInfo> {
        self.commits().find(|c| &c.oid == oid)
    }
}

/// A single object from an ingested pack.
pub struct PackObject {
    pub oid: ObjectId,
    pub kind: ObjectKind,
    pub size: u64,
}

/// Object kind with extracted metadata for commits and tags.
pub enum ObjectKind {
    Blob,
    Tree,
    Commit(CommitInfo),
    Tag(TagInfo),
}

/// Snapshot of a repository's refs.
pub struct RefsSnapshot {
    pub head: Option<HeadInfo>,
    pub refs: Vec<RefInfo>,
}

impl RefsSnapshot {
    /// All refs as (oid, name) pairs with HEAD first (for v1 upload-pack advertisement).
    pub fn as_upload_pack_v1(&self) -> Vec<(ObjectId, String)> {
        let mut result = Vec::new();
        if let Some(head) = &self.head {
            result.push((head.oid, "HEAD".to_string()));
        }
        for r in &self.refs {
            if r.name.starts_with("refs/") {
                result.push((r.oid, r.name.clone()));
            }
        }
        result
    }

    /// Only concrete refs (refs/*) as (oid, name) pairs (for receive-pack advertisement).
    pub fn as_receive_pack(&self) -> Vec<(ObjectId, String)> {
        self.refs
            .iter()
            .filter(|r| r.name.starts_with("refs/"))
            .map(|r| (r.oid, r.name.clone()))
            .collect()
    }
}

/// HEAD information.
pub struct HeadInfo {
    pub oid: ObjectId,
    /// The symbolic ref target (e.g. `refs/heads/main`).
    pub symref_target: Option<String>,
}

/// A single ref.
pub struct RefInfo {
    pub name: String,
    pub oid: ObjectId,
    /// Peeled OID for annotated tags (when the peeled ID differs from `oid`).
    pub peeled: Option<ObjectId>,
    /// Symbolic ref target (for non-HEAD symbolic refs).
    pub symref_target: Option<String>,
}

/// Options for pack generation.
pub struct PackOptions {
    pub deepen: Option<u32>,
    pub filter: Option<Filter>,
    pub thin_pack: bool,
}

/// Result of pack generation.
///
/// Pack data is streamed through `reader` — the caller reads chunks and
/// forwards them to the client.  Only the shallow boundary list is buffered.
pub struct PackOutput {
    /// Streaming reader that yields pack bytes incrementally.
    pub reader: Box<dyn std::io::Read + Send>,
    pub shallow: Vec<ObjectId>,
    /// Optional progress messages (e.g. "Counting objects: 42\n").
    /// Backends that don't support progress return `None`.
    pub progress: Option<mpsc::Receiver<String>>,
}

/// Thin storage trait abstracting over repository backends.
///
/// Every method is async, returning `impl Future<…> + Send`.  Filesystem
/// backends compute results synchronously and wrap them in ready futures;
/// network-backed backends (SQL, distributed KV) are natively async.
///
/// Follows the same RPITIT convention as [`SshAuth::authorize`](crate::servers::ssh::SshAuth::authorize).
pub trait StorageBackend: Send + Sync + 'static {
    /// Identifier for a repository (e.g. [`PathBuf`](std::path::PathBuf) for
    /// filesystem backends).
    type RepoId: Send + Sync + Clone + 'static;

    /// Per-request handle for an opened repository.
    ///
    /// Callers open once via [`open`](StorageBackend::open) and pass the handle
    /// to all subsequent methods within the same request.
    type Repo: Send + Sync;

    /// Backend-defined holding area for a pushed pack that has not passed
    /// auth yet.  See [`quarantine_pack`](StorageBackend::quarantine_pack).
    type Quarantine: Send + Sync;

    /// Open a repository, returning a reusable handle.
    fn open(&self, id: &Self::RepoId) -> impl Future<Output = Result<Self::Repo>> + Send;

    /// List all refs in the repository.
    ///
    /// # Consistency
    ///
    /// The returned snapshot is **not** linearisable against concurrent writers.
    /// Each individual ref is read atomically, but the iteration is not
    /// snapshot-isolated: a concurrent `update_refs` that commits during the
    /// walk may cause some refs to reflect the pre-commit state and others to
    /// reflect the post-commit state.  Callers must not derive cross-ref
    /// invariants from a single `list_refs` result.
    fn list_refs(&self, repo: &Self::Repo) -> impl Future<Output = Result<RefsSnapshot>> + Send;

    /// Resolve a single ref name to its OID. Returns `None` if the ref does
    /// not exist.
    fn resolve_ref(
        &self,
        repo: &Self::Repo,
        refname: &str,
    ) -> impl Future<Output = Result<Option<ObjectId>>> + Send;

    /// Update refs after a successful push.
    ///
    /// # Atomicity and CAS
    ///
    /// Implementations must apply `updates` as a single all-or-nothing
    /// transaction: either every edit lands or none do.
    ///
    /// Each `RefUpdate` carries an `old_oid` that represents the ref value the
    /// client observed at the start of the push (from `list_refs`).
    /// Implementations must enforce compare-and-swap semantics:
    ///
    /// - `old_oid` is the null OID → ref must not yet exist (create).
    /// - `new_oid` is the null OID → ref must exist and match `old_oid`
    ///   (delete with CAS).
    /// - both non-null → ref must exist and currently equal `old_oid` (update
    ///   with CAS).
    ///
    /// If any CAS check fails the entire batch must be rolled back and an error
    /// returned.  The protocol layer translates the error into `ng <ref> stale
    /// info` lines for the client.
    fn update_refs(
        &self,
        repo: &Self::Repo,
        updates: &[RefUpdate],
    ) -> impl Future<Output = Result<()>> + Send;

    /// Initialize a bare repository if it does not already exist.
    fn init_repo(&self, repo: &Self::RepoId) -> impl Future<Output = Result<()>> + Send;

    /// Check whether an object exists in the repository.
    fn has_object(
        &self,
        repo: &Self::Repo,
        oid: &ObjectId,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// Check which of the given OIDs exist in the repository.
    ///
    /// The default implementation calls [`has_object`](StorageBackend::has_object)
    /// in a loop.
    fn has_objects(
        &self,
        repo: &Self::Repo,
        oids: &[ObjectId],
    ) -> impl Future<Output = Result<Vec<bool>>> + Send
    where
        Self: Sized,
    {
        async move {
            let mut results = Vec::with_capacity(oids.len());
            for oid in oids {
                results.push(self.has_object(repo, oid).await?);
            }
            Ok(results)
        }
    }

    /// Classify a ref update as create / delete / fast-forward / force-push.
    fn compute_push_kind(
        &self,
        repo: &Self::Repo,
        update: &RefUpdate,
    ) -> impl Future<Output = PushKind> + Send;

    /// Build a pack containing objects reachable from `want` but not from
    /// `have`.
    fn build_pack(
        &self,
        repo: &Self::Repo,
        want: &[ObjectId],
        have: &[ObjectId],
        opts: &PackOptions,
    ) -> impl Future<Output = Result<PackOutput>> + Send;

    /// Accept a pushed pack into quarantine.
    ///
    /// `pack` is the raw pack stream from the client, already wrapped in the
    /// [`ProtocolLimits::max_pack_bytes`](crate::serve::ProtocolLimits) cap.
    /// The backend decides where the data lands — a temporary directory, a
    /// staging table, or its final location plus a pending marker — as long
    /// as the following hold until [`promote`](StorageBackend::promote):
    ///
    /// - No ref points at the quarantined objects.
    /// - [`quarantine_view`](StorageBackend::quarantine_view) can read them.
    /// - [`discard`](StorageBackend::discard) leaves the repository as if the
    ///   push never happened, apart from unreferenced objects the backend
    ///   documents as left for garbage collection.
    ///
    /// Backends that need a local file to index can use
    /// [`stage_pack`](crate::receive::stage_pack).  Returns `None` when the
    /// pack contains no objects (e.g. a delete-only push).
    fn quarantine_pack<R>(
        &self,
        repo: &Self::Repo,
        pack: R,
    ) -> impl Future<Output = Result<Option<Self::Quarantine>>> + Send
    where
        R: AsyncRead + Unpin + Send;

    /// Return a repository handle that sees the live repository *plus* the
    /// quarantined objects.  Push classification and every
    /// [`Comparison`](crate::auth::Comparison) accessor run against this
    /// handle, so the read methods need no quarantine awareness of their own.
    fn quarantine_view(
        &self,
        repo: &Self::Repo,
        quarantine: &Self::Quarantine,
    ) -> impl Future<Output = Result<Self::Repo>> + Send;

    /// Extract metadata (object kinds, commit and tag headers) from the
    /// quarantined pack for auth decisions.
    fn inspect_quarantine(
        &self,
        quarantine: &Self::Quarantine,
    ) -> impl Future<Output = Result<PackMetadata>> + Send;

    /// Auth passed: make the quarantined objects permanent and apply
    /// `updates` with the same all-or-nothing compare-and-swap rules as
    /// [`update_refs`](StorageBackend::update_refs).
    ///
    /// If this returns an error, no ref has moved and the backend has
    /// already disposed of the quarantine (as [`discard`] would).
    ///
    /// [`discard`]: StorageBackend::discard
    fn promote(
        &self,
        repo: &Self::Repo,
        quarantine: Self::Quarantine,
        updates: &[RefUpdate],
    ) -> impl Future<Output = Result<()>> + Send;

    /// Auth failed or the push was abandoned: dispose of the quarantine.
    fn discard(&self, quarantine: Self::Quarantine) -> impl Future<Output = ()> + Send;

    /// Walk commits reachable from `from`, stopping at any commit reachable
    /// from `excluding`.  Returns oids in parent-first topological order.
    ///
    /// Used by both `Comparison::new_commits` (walk from new tip excluding
    /// pre-existing refs and earlier same-push refs) and
    /// `Comparison::dropped_commits` (walk from old tip excluding new tip).
    ///
    /// Returns [`ReachableError::CapExceeded`] if the walk hits `cap` before
    /// terminating.  Implementations must observe the cap as a hard ceiling.
    fn reachable_excluding(
        &self,
        repo: &Self::Repo,
        from: &[ObjectId],
        excluding: &[ObjectId],
        cap: usize,
    ) -> impl Future<Output = Result<Vec<ObjectId>, ReachableError>> + Send;

    /// Compute the path-level diff between two trees.
    ///
    /// `parent_tree` may be `None` to mean "the empty tree" (e.g. the diff
    /// for a root commit).
    fn tree_diff(
        &self,
        repo: &Self::Repo,
        parent_tree: Option<ObjectId>,
        child_tree: ObjectId,
    ) -> impl Future<Output = Result<RefDiff>> + Send;

    /// Read commit metadata for a commit already in the repository (used by
    /// `Comparison::dropped_commits`, since dropped commits are not in the
    /// staged pack).
    fn read_commit_info(
        &self,
        repo: &Self::Repo,
        oid: ObjectId,
    ) -> impl Future<Output = Result<CommitInfo>> + Send;

    /// Read raw blob bytes, capped at `cap`.  Returns `Ok(None)` if the blob
    /// is larger than the cap, not found, or the OID points at a non-blob
    /// object (commit, tree, tag).
    fn read_blob(
        &self,
        repo: &Self::Repo,
        oid: ObjectId,
        cap: u64,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;

    /// Read raw object bytes regardless of kind, capped at `cap`.  Returns
    /// `Ok(None)` if the object is larger than the cap or not found.
    ///
    /// Used by signature-verification reconstruction
    /// ([`Comparison::verify`](crate::auth::Comparison::verify)) which needs
    /// the canonical commit/tag bytes; callers that genuinely need a blob
    /// should use [`read_blob`](Self::read_blob) so non-blob OIDs are
    /// rejected.
    fn read_object_raw(
        &self,
        repo: &Self::Repo,
        oid: ObjectId,
        cap: u64,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;
}

/// Error type for [`StorageBackend::reachable_excluding`].
#[derive(Debug)]
pub enum ReachableError {
    /// The walk hit its configured cap before terminating.
    CapExceeded { limit: usize },
    /// The backend itself returned an error.
    Other(anyhow::Error),
}

impl std::fmt::Display for ReachableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CapExceeded { limit } => {
                write!(f, "reachability walk exceeded cap of {limit} commits")
            }
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ReachableError {}

impl From<anyhow::Error> for ReachableError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

/// Full-bypass trait for backends that handle the entire git protocol.
///
/// Not implemented in this phase — defined as a marker for the architecture.
pub trait BypassBackend: Send + Sync + 'static {
    type RepoId;
}
