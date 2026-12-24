//! Push quarantine for the SQL backend.
//!
//! A pushed pack is decoded into the `quarantine_objects` and
//! `quarantine_parents` staging tables under a fresh `quarantines.id`.
//! Reads through a quarantine view ([`Scope`] with `quarantine` set) see the
//! live tables plus that one quarantine; nothing else does.  Promotion copies
//! the staged rows into the live tables and applies the ref updates in a
//! single transaction.

use std::path::Path;

use anyhow::{Context, Result};
use gix::ObjectId;
use sqlx::SqlitePool;

use super::objects::{extract_pack, kind_from_int, oid_bytes};
use crate::backend::pack_file::{index_pack, BlockingFind};
use crate::backend::PackMetadata;

/// Decode the raw pack at `staged_pack` into a new quarantine.
///
/// Returns the quarantine id and the pack's metadata, or `None` if the pack
/// contains no objects.
pub(super) async fn quarantine_pack(
    pool: &SqlitePool,
    repo_db_id: i64,
    staged_pack: &Path,
) -> Result<Option<(i64, PackMetadata)>> {
    // Index the pack (resolving thin-pack bases from the live objects), then
    // decode every object.  CPU- and disk-bound, so off the async executor.
    let staged = staged_pack.to_path_buf();
    let lookup_pool = pool.clone();
    let handle = tokio::runtime::Handle::current();
    let extracted = tokio::task::spawn_blocking(move || {
        let dir = tempfile::tempdir().context("creating pack index dir")?;
        let thin_bases = BlockingFind {
            handle,
            lookup: move |oid: ObjectId| {
                let pool = lookup_pool.clone();
                async move { read_live_object(&pool, repo_db_id, &oid).await }
            },
        };
        match index_pack(&staged, dir.path(), thin_bases)? {
            Some(pack) => extract_pack(&pack).map(Some),
            None => Ok(None),
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("extract task panicked: {e}"))??;

    let Some((objects, metadata)) = extracted else {
        return Ok(None);
    };

    let mut tx = pool
        .begin()
        .await
        .context("beginning quarantine transaction")?;
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let quarantine_id = sqlx::query("INSERT INTO quarantines (repo_id, created_at) VALUES (?, ?)")
        .bind(repo_db_id)
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .context("creating quarantine")?
        .last_insert_rowid();

    for obj in &objects {
        // Objects the repository already has are not staged: the view sees
        // them anyway, and promotion would skip them.
        sqlx::query(
            "INSERT OR IGNORE INTO quarantine_objects (quarantine_id, repo_id, oid, kind, data)
             SELECT ?1, ?2, ?3, ?4, ?5
              WHERE NOT EXISTS (SELECT 1 FROM objects WHERE repo_id = ?2 AND oid = ?3)",
        )
        .bind(quarantine_id)
        .bind(repo_db_id)
        .bind(oid_bytes(&obj.oid))
        .bind(obj.kind)
        .bind(&obj.data[..])
        .execute(&mut *tx)
        .await
        .context("staging object")?;

        for (parent_oid, position) in &obj.parents {
            sqlx::query(
                "INSERT OR IGNORE INTO quarantine_parents
                     (quarantine_id, repo_id, commit_oid, parent_oid, position)
                 SELECT ?1, ?2, ?3, ?4, ?5
                  WHERE NOT EXISTS (SELECT 1 FROM commit_parents
                                     WHERE repo_id = ?2 AND commit_oid = ?3)",
            )
            .bind(quarantine_id)
            .bind(repo_db_id)
            .bind(oid_bytes(&obj.oid))
            .bind(oid_bytes(parent_oid))
            .bind(position)
            .execute(&mut *tx)
            .await
            .context("staging commit parent")?;
        }
    }

    tx.commit()
        .await
        .context("committing quarantine transaction")?;
    Ok(Some((quarantine_id, metadata)))
}

/// Read an object from the live tables only (thin-pack base lookup).
async fn read_live_object(
    pool: &SqlitePool,
    repo_db_id: i64,
    oid: &ObjectId,
) -> Result<Option<(gix_object::Kind, Vec<u8>)>> {
    let row: Option<(i32, Vec<u8>)> =
        sqlx::query_as("SELECT kind, data FROM objects WHERE repo_id = ? AND oid = ?")
            .bind(repo_db_id)
            .bind(oid_bytes(oid))
            .fetch_optional(pool)
            .await
            .context("reading thin-pack base")?;
    row.map(|(kind, data)| Ok((kind_from_int(kind)?, data)))
        .transpose()
}

/// Apply `updates` and move the quarantine's rows into the live tables, in
/// one transaction.  On any error nothing changes and the quarantine is
/// deleted.
pub(super) async fn promote(
    pool: &SqlitePool,
    repo_db_id: i64,
    quarantine_id: i64,
    updates: &[(ObjectId, ObjectId, String)],
) -> Result<()> {
    let result = promote_tx(pool, repo_db_id, quarantine_id, updates).await;
    if result.is_err() {
        discard(pool, quarantine_id).await;
    }
    result
}

async fn promote_tx(
    pool: &SqlitePool,
    repo_db_id: i64,
    quarantine_id: i64,
    updates: &[(ObjectId, ObjectId, String)],
) -> Result<()> {
    let mut tx = pool
        .begin()
        .await
        .context("beginning promote transaction")?;

    // Refs first: a stale push fails before copying any data.
    super::refs::apply_ref_updates(&mut tx, repo_db_id, updates).await?;

    sqlx::query(
        "INSERT OR IGNORE INTO objects (repo_id, oid, kind, data)
         SELECT repo_id, oid, kind, data FROM quarantine_objects WHERE quarantine_id = ?",
    )
    .bind(quarantine_id)
    .execute(&mut *tx)
    .await
    .context("promoting objects")?;
    sqlx::query(
        "INSERT OR IGNORE INTO commit_parents (repo_id, commit_oid, parent_oid, position)
         SELECT repo_id, commit_oid, parent_oid, position
           FROM quarantine_parents WHERE quarantine_id = ?",
    )
    .bind(quarantine_id)
    .execute(&mut *tx)
    .await
    .context("promoting commit parents")?;
    delete_rows(&mut tx, quarantine_id).await?;

    tx.commit()
        .await
        .context("committing promote transaction")?;
    Ok(())
}

/// Delete a quarantine and its staged rows.  Errors are logged: a leftover
/// quarantine is invisible to every read except its own view.
pub(super) async fn discard(pool: &SqlitePool, quarantine_id: i64) {
    let result = async {
        let mut tx = pool.begin().await?;
        delete_rows(&mut tx, quarantine_id).await?;
        tx.commit().await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(quarantine_id, "failed to delete quarantine: {e:#}");
    }
}

async fn delete_rows(tx: &mut sqlx::SqliteConnection, quarantine_id: i64) -> Result<()> {
    for sql in [
        "DELETE FROM quarantine_objects WHERE quarantine_id = ?",
        "DELETE FROM quarantine_parents WHERE quarantine_id = ?",
        "DELETE FROM quarantines WHERE id = ?",
    ] {
        sqlx::query(sql)
            .bind(quarantine_id)
            .execute(&mut *tx)
            .await
            .context("deleting quarantine")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::backend::quarantine_tests;
    use crate::backend::sql::SqlBackend;
    use crate::backend::StorageBackend;

    #[tokio::test(flavor = "multi_thread")]
    async fn quarantine_lifecycle() {
        let (_src_dir, source) = quarantine_tests::source_repo();
        let (pack, commit) = quarantine_tests::pack_of_main(&source).await;

        let pool = sqlx::SqlitePool::connect(":memory:").await.unwrap();
        let cache = tempfile::tempdir().unwrap();
        let backend = SqlBackend::new(pool.clone(), cache.path().to_path_buf())
            .await
            .unwrap();
        let target = std::path::PathBuf::from("/sql/target.git");
        backend.init_repo(&target).await.unwrap();

        quarantine_tests::quarantine_lifecycle(&backend, &pack, commit, &target, true).await;

        // Every path (discard, promote, failed promote) emptied the staging
        // tables.
        for table in ["quarantines", "quarantine_objects", "quarantine_parents"] {
            let (n,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(n, 0, "{table} not empty");
        }
    }
}
