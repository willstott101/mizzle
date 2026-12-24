//! Turning a raw pushed pack into an indexed, self-contained pack bundle.

use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};

/// Index the raw pack at `staged_pack` into `dest_dir`, writing
/// `pack-<hash>.pack` and `pack-<hash>.idx`.
///
/// Clients push *thin* packs: deltas may reference bases the server already
/// has instead of including them.  `thin_bases` looks those bases up; they
/// are appended to the written pack, so the result is self-contained (the
/// same as `git index-pack --fix-thin`).
///
/// Returns the path of the written `.pack`, or `None` if the pack contains
/// no objects.  `dest_dir` should be empty: if a pack with the same name
/// already exists there, gitoxide skips writing it and this returns an error.
pub(crate) fn index_pack(
    staged_pack: &Path,
    dest_dir: &Path,
    thin_bases: impl gix_object::Find,
) -> Result<Option<PathBuf>> {
    let mut file = std::fs::File::open(staged_pack).context("opening staged pack")?;

    let mut header = [0u8; 12];
    let n = read_up_to(&mut file, &mut header).context("reading pack header")?;
    if mizzle_proto::receive::pack_object_count(&header[..n]).unwrap_or(0) == 0 {
        return Ok(None);
    }
    file.seek(io::SeekFrom::Start(0))
        .context("seeking staged pack to start")?;

    let mut progress = gix_features::progress::Discard;
    let interrupt = AtomicBool::new(false);
    let outcome = gix_pack::Bundle::write_to_directory(
        &mut io::BufReader::new(file),
        Some(dest_dir),
        &mut progress,
        &interrupt,
        Some(thin_bases),
        Default::default(),
    )
    .context("indexing received pack")?;

    let pack = outcome.data_path.context("no .pack file written")?;
    if let Some(keep) = outcome.keep_path {
        // gitoxide marks new packs with a `.keep` file; it is meaningless
        // here and would stop the pack from ever being repacked.
        let _ = std::fs::remove_file(keep);
    }
    Ok(Some(pack))
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Adapter for backends whose object reads are async: implements
/// [`gix_object::Find`] by blocking on `lookup` with the given runtime
/// handle.  Only call from a blocking thread (e.g. inside
/// `tokio::task::spawn_blocking`).
pub(crate) struct BlockingFind<F> {
    pub(crate) handle: tokio::runtime::Handle,
    pub(crate) lookup: F,
}

impl<F, Fut> gix_object::Find for BlockingFind<F>
where
    F: Fn(gix_hash::ObjectId) -> Fut,
    Fut: std::future::Future<Output = Result<Option<(gix_object::Kind, Vec<u8>)>>>,
{
    fn try_find<'a>(
        &self,
        id: &gix_hash::oid,
        buffer: &'a mut Vec<u8>,
    ) -> Result<Option<gix_object::Data<'a>>, gix_object::find::Error> {
        let found = self
            .handle
            .block_on((self.lookup)(id.to_owned()))
            .map_err(|e| -> gix_object::find::Error { e.into() })?;
        Ok(found.map(|(kind, data)| {
            *buffer = data;
            gix_object::Data {
                kind,
                object_hash: id.kind(),
                data: buffer.as_slice(),
            }
        }))
    }
}
