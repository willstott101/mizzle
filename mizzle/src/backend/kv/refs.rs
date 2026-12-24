//! Ref operations for the KV backend.

use anyhow::{Context, Result};
use gix::ObjectId;
use tikv_client::TransactionClient;

use super::{keys, txn};
use crate::auth_types::CommitInfo;
use crate::backend::{HeadInfo, RefInfo, RefsSnapshot};

/// Per-call cap on the ref scan.  Set absurdly high because real repos have
/// tens-to-thousands of refs, not billions — the SQL backend likewise reads
/// every ref in one query.  A future pagination layer can lower this if
/// we ever see a repo that needs it.
const SCAN_LIMIT: u32 = u32::MAX;

/// Read all refs of a repository plus its HEAD symref target.
pub(super) async fn list_refs(db: &TransactionClient, repo_id: u64) -> Result<RefsSnapshot> {
    let mut t = db
        .begin_optimistic()
        .await
        .context("begin txn for list_refs")?;
    let result: Result<RefsSnapshot> = async {
        let start = keys::refs_prefix_start(repo_id);
        let end = keys::refs_prefix_end(repo_id);

        let pairs = t.scan(start..end, SCAN_LIMIT).await.context("scan refs")?;

        let mut refs: Vec<RefInfo> = Vec::new();
        for pair in pairs {
            let key_bytes: Vec<u8> = pair.key().clone().into();
            let value: Vec<u8> = pair.value().clone();
            let name = keys::refname_from_key(repo_id, &key_bytes)
                .context("decoding ref name from key")?;
            let oid = ObjectId::try_from(value.as_slice())
                .map_err(|e| anyhow::anyhow!("corrupt ref oid for {name}: {e}"))?;
            refs.push(RefInfo {
                name,
                oid,
                peeled: None,
                symref_target: None,
            });
        }

        let head_target = t
            .get(keys::repo_meta(repo_id, keys::REPO_META_HEAD))
            .await
            .context("read HEAD symref")?
            .and_then(|v| String::from_utf8(v).ok())
            .unwrap_or_else(|| "refs/heads/main".to_string());

        let head = refs
            .iter()
            .find(|r| r.name == head_target)
            .map(|r| HeadInfo {
                oid: r.oid,
                symref_target: Some(head_target.clone()),
            });

        Ok(RefsSnapshot { head, refs })
    }
    .await;
    txn::finalize_read(&mut t, result).await
}

pub(super) async fn resolve_ref(
    db: &TransactionClient,
    repo_id: u64,
    refname: &str,
) -> Result<Option<ObjectId>> {
    let mut t = db
        .begin_optimistic()
        .await
        .context("begin txn for resolve_ref")?;
    let result: Result<Option<ObjectId>> = async {
        let value = t
            .get(keys::refkey(repo_id, refname))
            .await
            .context("read ref")?;
        match value {
            Some(bytes) => {
                Ok(Some(ObjectId::try_from(bytes.as_slice()).map_err(|e| {
                    anyhow::anyhow!("corrupt ref value for {refname}: {e}")
                })?))
            }
            None => Ok(None),
        }
    }
    .await;
    txn::finalize_read(&mut t, result).await
}

/// Apply a batch of `RefUpdate`s atomically with per-ref CAS.
///
/// Either every edit lands or none do.  CAS rules per the trait contract:
///
/// - `old_oid` null → ref must not exist (create).
/// - `new_oid` null → ref must exist and equal `old_oid` (delete).
/// - both non-null → ref must exist and currently equal `old_oid` (update).
pub(super) async fn update_refs(
    db: &TransactionClient,
    repo_id: u64,
    updates: &[(ObjectId, ObjectId, String)],
) -> Result<()> {
    update_refs_and_delete(db, repo_id, updates, None).await
}

/// [`update_refs`], also deleting `also_delete` in the same transaction
/// (used to clear a push's pending marker as its refs land).
pub(super) async fn update_refs_and_delete(
    db: &TransactionClient,
    repo_id: u64,
    updates: &[(ObjectId, ObjectId, String)],
    also_delete: Option<Vec<u8>>,
) -> Result<()> {
    let null = ObjectId::null(gix_hash::Kind::Sha1);

    let mut t = db
        .begin_pessimistic()
        .await
        .context("begin txn for update_refs")?;
    let result: Result<()> = async {
        for (old_oid, new_oid, refname) in updates {
            let key = keys::refkey(repo_id, refname);
            let current = t
                .get_for_update(key.clone())
                .await
                .context("CAS read")?
                .map(|v| ObjectId::try_from(v.as_slice()))
                .transpose()
                .map_err(|e| anyhow::anyhow!("corrupt ref value for {refname}: {e}"))?;

            let create = *old_oid == null;
            let delete = *new_oid == null;

            match (create, delete, current) {
                (true, _, Some(actual)) => {
                    anyhow::bail!("stale info: {refname} should not exist but is at {actual}");
                }
                (false, _, None) => {
                    anyhow::bail!("stale info: {refname} expected {old_oid} but is absent");
                }
                (false, _, Some(actual)) if actual != *old_oid => {
                    anyhow::bail!("stale info: {refname} expected {old_oid} but is {actual}");
                }
                _ => {}
            }

            if delete {
                t.delete(key).await.context("delete ref")?;
            } else {
                t.put(key, new_oid.as_bytes().to_vec())
                    .await
                    .context("write ref")?;
            }
        }
        if let Some(key) = also_delete {
            t.delete(key).await.context("delete pending marker")?;
        }
        Ok(())
    }
    .await;
    txn::finalize_write(&mut t, result).await
}

/// Read commit metadata for a commit already in the store.
pub(super) async fn read_commit_info(
    db: &TransactionClient,
    repo_id: u64,
    oid: ObjectId,
) -> Result<CommitInfo> {
    let raw = super::objects::read_object_raw(db, repo_id, oid, u64::MAX)
        .await?
        .with_context(|| format!("commit {oid} not in object store"))?;
    crate::inspect::parse_commit_info(&raw, oid)
}
