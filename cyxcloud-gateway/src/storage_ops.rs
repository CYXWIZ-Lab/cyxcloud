//! Operating the storage key (TOFIX176 phase 3):
//! the start-up check that the configured key is the one the stored files
//! need, re-wrapping data keys under a new master key, and re-encrypting
//! files the nodes still hold plain.

use crate::state::{record_shards, AppState};
use crate::storage_key::{self, ForNodes, MasterKey, StoredAs};
use bytes::Bytes;
use cyxcloud_core::{split_into_chunks, DATA_SHARDS, DEFAULT_CHUNK_SIZE};
use cyxcloud_metadata::{Database, File, PlacementNode};
use tracing::{info, warn};
use uuid::Uuid;

/// Whether `key` (the configured storage key, if any) may serve the files in
/// the database. Refuses: encrypted files and no key; encrypted files under
/// another key; no key when `required` (production).
pub async fn check_storage_key(
    db: &Database,
    key: Option<&MasterKey>,
    required: bool,
) -> Result<(), String> {
    let ids = db.sealed_file_key_ids().await.map_err(|e| {
        format!(
            "cannot read which storage keys the files use ({}); is the database migrated?",
            e
        )
    })?;
    check_key_against(&ids, key, required)
}

/// The rule of [`check_storage_key`] for the key ids the database names
/// (with their file counts).
pub fn check_key_against(
    ids: &[(String, i64)],
    key: Option<&MasterKey>,
    required: bool,
) -> Result<(), String> {
    match key {
        None => {
            if let Some((id, count)) = ids.first() {
                return Err(format!(
                    "{} stored file(s) are encrypted with storage key {}: start the gateway with --storage-key FILE (restore the file from its backup if it is lost)",
                    count, id
                ));
            }
            if required {
                return Err(
                    "this gateway must encrypt files before they reach the storage nodes (CYXCLOUD_ENV=production or --require-storage-key): make a key once with `cyxcloud-gateway storage-key new FILE`, back it up, and start with --storage-key FILE"
                        .into(),
                );
            }
            Ok(())
        }
        Some(key) => {
            let others: Vec<String> = ids
                .iter()
                .filter(|(id, _)| id != key.id())
                .map(|(id, n)| format!("{} ({} file(s))", id, n))
                .collect();
            if others.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "the stored files are encrypted with storage key {}, but the key given is {}: give the key file those files were sealed with (or finish `cyxcloud-gateway storage-key rewrap`)",
                    others.join(", "),
                    key.id()
                ))
            }
        }
    }
}

/// Re-wraps every data key sealed under `from` so it is sealed under `to`,
/// a page at a time; safe to stop and run again. Returns the files changed.
/// Run it with the gateway stopped, then start the gateway with `to`.
pub async fn rewrap_all(db: &Database, from: &MasterKey, to: &MasterKey) -> Result<u64, String> {
    if from.id() == to.id() {
        return Err("the two keys are the same key".into());
    }
    let mut changed = 0u64;
    loop {
        let files = db
            .files_with_key_id(from.id(), 500)
            .await
            .map_err(|e| e.to_string())?;
        if files.is_empty() {
            return Ok(changed);
        }
        for file in files {
            let wrapped = file.wrapped_key.as_deref().ok_or_else(|| {
                format!(
                    "file {} names key {} but has no wrapped key",
                    file.id,
                    from.id()
                )
            })?;
            let data_key = from.unwrap(file.id, wrapped).map_err(|e| {
                format!(
                    "file {} ({}): {}; nothing more was changed",
                    file.id, file.path, e
                )
            })?;
            let rewrapped = to.wrap(file.id, &data_key);
            if db
                .rewrap_file_key(file.id, from.id(), &rewrapped, to.id())
                .await
                .map_err(|e| e.to_string())?
            {
                changed += 1;
            }
        }
    }
}

/// What re-encryption needs from the storage (the database and the nodes
/// in the gateway; memory in the tests).
#[tonic::async_trait]
pub trait ReencryptStore: Send + Sync {
    /// Up to `limit` files the nodes still hold plain.
    async fn plain_files(&self, limit: i64) -> Result<Vec<File>, String>;
    /// Files with shard rows of a generation that is not theirs.
    async fn files_with_stale_generations(&self) -> Result<Vec<Uuid>, String>;
    /// Removes a file's shard rows of other generations, and the node
    /// copies no row names any more. Returns the rows removed.
    async fn remove_stale_generations(&self, file_id: Uuid) -> Result<usize, String>;
    /// The file's bytes as `file` describes them (checked against its hash).
    async fn read(&self, file: &File) -> Result<Bytes, String>;
    /// Stores `stored` as generation `generation` of `file`; returns the
    /// chunk count.
    async fn write_generation(
        &self,
        file: &File,
        generation: i32,
        stored: &Bytes,
        encrypted: bool,
    ) -> Result<i32, String>;
    /// Makes `next` the file's if it is still at `current.generation`.
    async fn switch(&self, current: &File, next: &File) -> Result<bool, String>;
}

/// How one file's re-encryption ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reencrypted {
    Done,
    /// The file changed meanwhile (deleted, or re-encrypted elsewhere).
    Skipped,
}

/// Re-encrypts one plain file: reads it, seals it under a new data key,
/// stores the sealed shards as the next generation, reads them back and
/// checks them against the file's hash, switches the record, and only then
/// removes the plain shards. Stopped at any step, the file stays readable;
/// the next run cleans up and repeats.
pub async fn reencrypt_one(
    store: &dyn ReencryptStore,
    master: &MasterKey,
    file: &File,
) -> Result<Reencrypted, String> {
    if file.encryption != storage_key::PLAIN {
        return Ok(Reencrypted::Skipped);
    }
    // Leftovers of an earlier, interrupted run.
    store.remove_stale_generations(file.id).await?;

    let plain = store.read(file).await?;
    let ForNodes { stored_as, bytes } = storage_key::for_nodes(Some(master), file.id, plain)
        .map_err(|e| format!("sealing failed: {}", e))?;
    let generation = file.generation + 1;
    let chunk_count = store
        .write_generation(file, generation, &bytes, true)
        .await?;
    drop(bytes);

    let mut next = file.clone();
    next.generation = generation;
    next.chunk_count = chunk_count;
    next.chunk_size = DEFAULT_CHUNK_SIZE as i32;
    next.encryption = stored_as.encryption().to_string();
    if let StoredAs::Sealed {
        wrapped_key,
        key_id,
    } = &stored_as
    {
        next.wrapped_key = Some(wrapped_key.clone());
        next.key_id = Some(key_id.clone());
    }
    // The new copy must read back as the same file before the old one goes.
    store.read(&next).await.map_err(|e| {
        format!(
            "the sealed copy did not read back ({}); the plain copy stays",
            e
        )
    })?;
    if !store.switch(file, &next).await? {
        store.remove_stale_generations(file.id).await?;
        return Ok(Reencrypted::Skipped);
    }
    store.remove_stale_generations(file.id).await?;
    Ok(Reencrypted::Done)
}

/// Re-encrypts up to `limit` plain files (all with `None`), after finishing
/// the clean-up of any earlier run. Returns (done, skipped, failed); a
/// failed file is reported and left plain and readable.
pub async fn reencrypt_all(
    store: &dyn ReencryptStore,
    master: &MasterKey,
    limit: Option<u64>,
    mut report: impl FnMut(&File, &Result<Reencrypted, String>),
) -> Result<(u64, u64, u64), String> {
    for file_id in store.files_with_stale_generations().await? {
        let removed = store.remove_stale_generations(file_id).await?;
        info!(file_id = %file_id, removed, "Removed shards an interrupted re-encryption left");
    }
    let (mut done, mut skipped, mut failed) = (0u64, 0u64, 0u64);
    let mut failed_ids = std::collections::HashSet::new();
    loop {
        let left = limit.map(|l| l.saturating_sub(done + skipped + failed));
        if left == Some(0) {
            break;
        }
        let page = store
            .plain_files(left.unwrap_or(100).min(100) as i64 + failed_ids.len() as i64)
            .await?;
        let todo: Vec<File> = page
            .into_iter()
            .filter(|f| !failed_ids.contains(&f.id))
            .collect();
        if todo.is_empty() {
            break;
        }
        for file in todo {
            if limit.is_some_and(|l| done + skipped + failed >= l) {
                break;
            }
            let outcome = reencrypt_one(store, master, &file).await;
            report(&file, &outcome);
            match outcome {
                Ok(Reencrypted::Done) => done += 1,
                Ok(Reencrypted::Skipped) => skipped += 1,
                Err(_) => {
                    failed += 1;
                    failed_ids.insert(file.id);
                }
            }
        }
    }
    Ok((done, skipped, failed))
}

/// The gateway's own storage: the database and the storage nodes.
#[tonic::async_trait]
impl ReencryptStore for AppState {
    async fn plain_files(&self, limit: i64) -> Result<Vec<File>, String> {
        let meta = self.metadata_service().ok_or("no metadata database")?;
        meta.database()
            .plain_files(limit)
            .await
            .map_err(|e| e.to_string())
    }

    async fn files_with_stale_generations(&self) -> Result<Vec<Uuid>, String> {
        let meta = self.metadata_service().ok_or("no metadata database")?;
        meta.database()
            .files_with_stale_generations()
            .await
            .map_err(|e| e.to_string())
    }

    async fn remove_stale_generations(&self, file_id: Uuid) -> Result<usize, String> {
        let meta = self.metadata_service().ok_or("no metadata database")?;
        let rows = meta
            .database()
            .stale_generation_chunks(file_id)
            .await
            .map_err(|e| e.to_string())?;
        for row in &rows {
            let orphaned = meta
                .database()
                .remove_chunk_row(row.id, &row.chunk_id)
                .await
                .map_err(|e| e.to_string())?;
            for address in orphaned {
                if let Err(e) = self
                    .node_client()
                    .delete_chunk(&address, &row.chunk_id)
                    .await
                {
                    // The row is gone; the node keeps an unnamed shard until
                    // shard garbage collection exists.
                    warn!(node = %address, error = %e, "Could not delete an old shard on its node");
                }
            }
        }
        Ok(rows.len())
    }

    async fn read(&self, file: &File) -> Result<Bytes, String> {
        self.read_file(file).await.map_err(|e| e.to_string())
    }

    async fn write_generation(
        &self,
        file: &File,
        generation: i32,
        stored: &Bytes,
        encrypted: bool,
    ) -> Result<i32, String> {
        let meta = self.metadata_service().ok_or("no metadata database")?;
        let nodes = meta.get_online_nodes().await.map_err(|e| e.to_string())?;
        if nodes.is_empty() {
            return Err("no storage node is online".into());
        }
        let chunks = split_into_chunks(stored, DEFAULT_CHUNK_SIZE, Some(file.id))
            .map_err(|e| e.to_string())?;
        let chunk_count = chunks.len();
        let placement: Vec<PlacementNode> = nodes.iter().map(PlacementNode::from_node).collect();
        let sent = self
            .send_shards(&placement, &chunks, encrypted)
            .await
            .map_err(|e| e.to_string())?;
        let per_chunk = record_shards(meta, &nodes, file.id, generation, chunk_count, &sent).await;
        if let Some((i, n)) = per_chunk
            .iter()
            .enumerate()
            .find(|(_, n)| **n < DATA_SHARDS)
        {
            return Err(format!(
                "chunk {} of {}: {} shards stored, {} needed",
                i + 1,
                chunk_count,
                n,
                DATA_SHARDS
            ));
        }
        Ok(chunk_count as i32)
    }

    async fn switch(&self, current: &File, next: &File) -> Result<bool, String> {
        let meta = self.metadata_service().ok_or("no metadata database")?;
        let switched = meta
            .database()
            .switch_file_generation(
                current.id,
                current.generation,
                next.generation,
                &next.encryption,
                next.wrapped_key.as_deref(),
                next.key_id.as_deref(),
                next.chunk_count,
                next.chunk_size,
            )
            .await
            .map_err(|e| e.to_string())?;
        meta.forget_cached_file(current.id).await;
        Ok(switched)
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// A plain file record for `plain`, generation 0.
    pub(crate) fn file_record(id: Uuid, plain: &[u8]) -> File {
        File {
            id,
            name: "f".into(),
            path: format!("bucket/{}", id),
            content_hash: blake3::hash(plain).as_bytes().to_vec(),
            size_bytes: plain.len() as i64,
            chunk_count: 1,
            data_shards: 10,
            parity_shards: 4,
            chunk_size: DEFAULT_CHUNK_SIZE as i32,
            owner_id: None,
            bucket: Some("bucket".into()),
            status: "complete".into(),
            content_type: None,
            metadata: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            deleted_at: None,
            encryption: storage_key::PLAIN.into(),
            wrapped_key: None,
            key_id: None,
            generation: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::file_record as test_file;
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn key() -> (tempfile::TempDir, MasterKey) {
        let dir = tempfile::tempdir().unwrap();
        let k = MasterKey::create(&dir.path().join("k")).unwrap();
        (dir, k)
    }

    #[test]
    fn the_start_up_check_refuses_what_would_fail_later() {
        let (_d, k) = key();
        let (_d2, other) = key();
        let none: Vec<(String, i64)> = vec![];
        let mine = vec![(k.id().to_string(), 3)];
        let theirs = vec![(other.id().to_string(), 2)];
        // No encrypted files: any key, or none unless a key is required.
        assert!(check_key_against(&none, None, false).is_ok());
        assert!(check_key_against(&none, Some(&k), true).is_ok());
        assert!(check_key_against(&none, None, true)
            .unwrap_err()
            .contains("storage-key new"));
        // Encrypted files: the key they name, nothing else.
        assert!(check_key_against(&mine, Some(&k), true).is_ok());
        let missing = check_key_against(&mine, None, false).unwrap_err();
        assert!(
            missing.contains("3 stored file(s)") && missing.contains(k.id()),
            "{missing}"
        );
        let wrong = check_key_against(&theirs, Some(&k), false).unwrap_err();
        assert!(
            wrong.contains(other.id()) && wrong.contains(k.id()),
            "{wrong}"
        );
        let mixed = vec![(k.id().to_string(), 1), (other.id().to_string(), 1)];
        assert!(check_key_against(&mixed, Some(&k), false).is_err());
    }

    /// Storage in memory: files, and the stored bytes of each generation.
    #[derive(Default)]
    struct Memory {
        files: Mutex<HashMap<Uuid, File>>,
        stored: Mutex<HashMap<(Uuid, i32), Bytes>>,
        master: Option<MasterKey>,
        /// Fail the n-th call (from 1) of this step ("write", "readback",
        /// "switch", "clean"), once.
        fail: Mutex<Option<(&'static str, usize)>>,
        calls: Mutex<HashMap<&'static str, usize>>,
    }

    impl Memory {
        fn failing(&self, step: &'static str) -> Result<(), String> {
            let mut calls = self.calls.lock().unwrap();
            let n = calls.entry(step).or_default();
            *n += 1;
            let mut f = self.fail.lock().unwrap();
            if *f == Some((step, *n)) {
                *f = None;
                return Err(format!("{} interrupted", step));
            }
            Ok(())
        }

        fn add_plain(&self, bytes: &[u8]) -> Uuid {
            let id = Uuid::new_v4();
            let file = test_file(id, bytes);
            self.stored
                .lock()
                .unwrap()
                .insert((id, 0), Bytes::copy_from_slice(bytes));
            self.files.lock().unwrap().insert(id, file);
            id
        }

        fn generations(&self, id: Uuid) -> Vec<i32> {
            let mut g: Vec<i32> = self
                .stored
                .lock()
                .unwrap()
                .keys()
                .filter(|(f, _)| *f == id)
                .map(|(_, g)| *g)
                .collect();
            g.sort();
            g
        }

        /// What a reader gets now (as the gateway would: record, then bytes).
        fn read_now(&self, id: Uuid) -> Vec<u8> {
            let file = self.files.lock().unwrap()[&id].clone();
            let stored = self.stored.lock().unwrap()[&(id, file.generation)].clone();
            open(&file, &stored, self.master.as_ref()).unwrap()
        }
    }

    fn open(file: &File, stored: &[u8], master: Option<&MasterKey>) -> Result<Vec<u8>, String> {
        let stored_as = StoredAs::from_record(
            &file.encryption,
            file.wrapped_key.as_deref(),
            file.key_id.as_deref(),
        )?;
        let mut reader = storage_key::PlainReader::new(&stored_as, file.id, master)?;
        let mut out = reader.push(stored).map_err(|e| e.to_string())?;
        out.extend(reader.finish().map_err(|e| e.to_string())?);
        if blake3::hash(&out).as_bytes().as_slice() != file.content_hash.as_slice() {
            return Err("hash".into());
        }
        Ok(out)
    }

    #[tonic::async_trait]
    impl ReencryptStore for Memory {
        async fn plain_files(&self, limit: i64) -> Result<Vec<File>, String> {
            let mut files: Vec<File> = self
                .files
                .lock()
                .unwrap()
                .values()
                .filter(|f| f.encryption == storage_key::PLAIN)
                .cloned()
                .collect();
            files.sort_by_key(|f| f.id);
            files.truncate(limit as usize);
            Ok(files)
        }
        async fn files_with_stale_generations(&self) -> Result<Vec<Uuid>, String> {
            let files = self.files.lock().unwrap();
            let mut ids: Vec<Uuid> = self
                .stored
                .lock()
                .unwrap()
                .keys()
                .filter(|(id, g)| files.get(id).is_some_and(|f| f.generation != *g))
                .map(|(id, _)| *id)
                .collect();
            ids.sort();
            ids.dedup();
            Ok(ids)
        }
        async fn remove_stale_generations(&self, file_id: Uuid) -> Result<usize, String> {
            self.failing("clean")?;
            let current = self.files.lock().unwrap()[&file_id].generation;
            let mut stored = self.stored.lock().unwrap();
            let before = stored.len();
            stored.retain(|(id, g), _| *id != file_id || *g == current);
            Ok(before - stored.len())
        }
        async fn read(&self, file: &File) -> Result<Bytes, String> {
            if file.generation > 0 {
                self.failing("readback")?;
            }
            let stored = self
                .stored
                .lock()
                .unwrap()
                .get(&(file.id, file.generation))
                .cloned()
                .ok_or("no shards")?;
            open(file, &stored, self.master.as_ref()).map(Bytes::from)
        }
        async fn write_generation(
            &self,
            file: &File,
            generation: i32,
            stored: &Bytes,
            _encrypted: bool,
        ) -> Result<i32, String> {
            // A write that stops half-way leaves rows of the new generation.
            self.stored
                .lock()
                .unwrap()
                .insert((file.id, generation), stored.clone());
            self.failing("write")?;
            Ok(1)
        }
        async fn switch(&self, current: &File, next: &File) -> Result<bool, String> {
            self.failing("switch")?;
            let mut files = self.files.lock().unwrap();
            let f = files.get_mut(&current.id).ok_or("gone")?;
            if f.generation != current.generation {
                return Ok(false);
            }
            *f = next.clone();
            Ok(true)
        }
    }

    fn store() -> (tempfile::TempDir, Memory) {
        let (dir, k) = key();
        (
            dir,
            Memory {
                master: Some(k),
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn plain_files_are_re_encrypted_and_stay_readable() {
        let (_d, mem) = store();
        let master = mem.master.clone().unwrap();
        let empty = mem.add_plain(b"");
        let big: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let large = mem.add_plain(&big);
        let (done, skipped, failed) = reencrypt_all(&mem, &master, None, |_, _| {}).await.unwrap();
        assert_eq!((done, skipped, failed), (2, 0, 0));
        for (id, plain) in [(empty, &b""[..]), (large, &big[..])] {
            let f = mem.files.lock().unwrap()[&id].clone();
            assert_eq!(f.encryption, storage_key::SEALED_V1);
            assert_eq!(f.key_id.as_deref(), Some(master.id()));
            assert_eq!(mem.generations(id), vec![1], "the plain copy is gone");
            assert_eq!(mem.read_now(id), plain);
            let stored = mem.stored.lock().unwrap()[&(id, 1)].clone();
            assert!(cyxcloud_core::sealed_file::is_sealed(&stored));
        }
        // Nothing left to do.
        assert_eq!(
            reencrypt_all(&mem, &master, None, |_, _| {}).await.unwrap(),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn an_interrupted_run_leaves_the_file_readable_and_the_next_run_finishes() {
        // (the clean-up runs before the read and again after the switch)
        for (step, nth) in [
            ("clean", 1),
            ("write", 1),
            ("readback", 1),
            ("switch", 1),
            ("clean", 2),
        ] {
            let (_d, mem) = store();
            let master = mem.master.clone().unwrap();
            let id = mem.add_plain(b"rows of a private table");
            *mem.fail.lock().unwrap() = Some((step, nth));
            let mut outcomes = Vec::new();
            reencrypt_all(&mem, &master, None, |_, o| outcomes.push(o.clone()))
                .await
                .unwrap();
            assert!(outcomes.iter().any(|o| o.is_err()), "{step}: {outcomes:?}");
            // Whatever stopped, the file reads back as it was.
            assert_eq!(mem.read_now(id), b"rows of a private table", "after {step}");
            if (step, nth) == ("clean", 2) {
                // Switched to the sealed copy; the plain one is still there.
                assert_eq!(mem.generations(id), vec![0, 1]);
            }
            let second = reencrypt_all(&mem, &master, None, |_, _| {}).await.unwrap();
            let f = mem.files.lock().unwrap()[&id].clone();
            assert_eq!(
                f.encryption,
                storage_key::SEALED_V1,
                "after {step}: {second:?}"
            );
            assert_eq!(f.key_id.as_deref(), Some(master.id()));
            assert_eq!(mem.generations(id), vec![f.generation], "after {step}");
            assert_eq!(mem.read_now(id), b"rows of a private table", "after {step}");
        }
    }

    #[tokio::test]
    async fn a_limit_stops_after_that_many_files() {
        let (_d, mem) = store();
        let master = mem.master.clone().unwrap();
        for i in 0..5u8 {
            mem.add_plain(&[i; 10]);
        }
        let (done, _, _) = reencrypt_all(&mem, &master, Some(2), |_, _| {})
            .await
            .unwrap();
        assert_eq!(done, 2);
        assert_eq!(mem.plain_files(100).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn sealed_files_are_not_touched() {
        let (_d, mem) = store();
        let master = mem.master.clone().unwrap();
        let id = mem.add_plain(b"x");
        reencrypt_all(&mem, &master, None, |_, _| {}).await.unwrap();
        let before = mem.files.lock().unwrap()[&id].clone();
        assert_eq!(
            reencrypt_one(&mem, &master, &before).await.unwrap(),
            Reencrypted::Skipped
        );
        assert_eq!(mem.files.lock().unwrap()[&id].generation, before.generation);
    }
}
