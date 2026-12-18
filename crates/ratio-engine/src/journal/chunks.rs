//! Each snapshot is independently addressable. Chunk IDs are local to this
//! database. Both the event digest and chunk digests cover uncompressed bytes.
use ring::digest::{SHA256, digest};
use rusqlite::{Connection, OptionalExtension, Result, params};

const MIN: usize = 4096;
const MAX: usize = 65536;

// Gear rolling hash. A boundary depends only on recent bytes, so an insertion
// near the beginning doesn't shift every subsequent chunk. The hash is only
// used for splitting, never for identity.
const GEAR: [u64; 256] = {
    let mut table = [0; 256];
    let mut x = 0x243f6a8885a308d3_u64;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        table[i] = x;
        i += 1;
    }
    table
};

fn boundary(data: &[u8]) -> usize {
    let end = data.len().min(MAX);
    let mut hash = 0_u64;
    for (i, &byte) in data[..end].iter().enumerate().skip(MIN - 1) {
        hash = (hash << 1).wrapping_add(GEAR[byte as usize]);
        if hash >> 50 == 0 {
            return i + 1;
        }
    }
    end
}

pub(super) fn upgrade(db: &Connection) -> Result<()> {
    db.execute_batch(
        "
        ALTER TABLE checkpoint_blobs ADD COLUMN encoding INTEGER NOT NULL DEFAULT 0;
        CREATE TABLE checkpoint_chunks (
            id INTEGER PRIMARY KEY,
            digest BLOB NOT NULL UNIQUE,
            data BLOB NOT NULL
        );
        PRAGMA user_version=2;
    ",
    )
}

pub(super) fn key(bytes: &[u8]) -> String {
    use std::fmt::Write;
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            write!(s, "{b:02x}").unwrap();
            s
        })
}

fn invalid(message: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        1,
        rusqlite::types::Type::Blob,
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Ratio checkpoint: {message}"),
        )
        .into(),
    )
}

// Caller holds an immediate transaction covering the chunks, manifest and event.
pub(super) fn encode(db: &Connection, mut bytes: &[u8]) -> Result<Vec<u8>> {
    let mut find = db.prepare_cached("SELECT id FROM checkpoint_chunks WHERE digest=?1")?;
    let mut insert =
        db.prepare_cached("INSERT INTO checkpoint_chunks(digest,data) VALUES (?1,?2)")?;
    let mut manifest = Vec::new();
    let mut compressor = zstd::bulk::Compressor::new(1).map_err(invalid)?;
    while !bytes.is_empty() {
        let (part, rest) = bytes.split_at(boundary(bytes));
        let hash = digest(&SHA256, part);
        let id: i64 = match find
            .query_row([hash.as_ref()], |row| row.get(0))
            .optional()?
        {
            Some(id) => id,
            None => insert.insert(params![
                hash.as_ref(),
                compressor.compress(part).map_err(invalid)?
            ])?,
        };
        manifest.extend_from_slice(&id.to_le_bytes());
        bytes = rest;
    }
    Ok(manifest)
}

pub(super) fn load(db: &Connection, expected: &str) -> Result<Vec<u8>> {
    // v1 readers have no encoding column. Test the returned schema within
    // this same SQLite snapshot, including during an incremental migration.
    db.query_row(
        "SELECT * FROM checkpoint_blobs WHERE digest=?1",
        [expected],
        |row| {
            let data: Vec<u8> = row.get("content")?;
            let encoding = if row.as_ref().column_count() == 2 {
                0
            } else {
                row.get::<_, i64>("encoding")?
            };
            let bytes = match encoding {
                0 => data,
                1 if data.len() % 8 == 0 => {
                    let mut read =
                        db.prepare_cached("SELECT data FROM checkpoint_chunks WHERE id=?1")?;
                    let mut decoder = zstd::bulk::Decompressor::new().map_err(invalid)?;
                    let mut bytes = Vec::new();
                    let mut buffer = vec![0; MAX];
                    for entry in data.chunks_exact(8) {
                        let id = i64::from_le_bytes(entry.try_into().unwrap());
                        read.query_row([id], |chunk| {
                            let compressed = chunk.get_ref(0)?.as_blob().map_err(invalid)?;
                            let size = decoder
                                .decompress_to_buffer(compressed, buffer.as_mut_slice())
                                .map_err(invalid)?;
                            bytes.extend_from_slice(&buffer[..size]);
                            Ok(())
                        })
                        .map_err(|err| invalid(format!("chunk {id}: {err}")))?;
                    }
                    bytes
                }
                _ => return Err(invalid("invalid manifest or encoding")),
            };
            if key(&bytes) != expected {
                return Err(invalid(format!("digest mismatch for {expected}")));
            }
            Ok(bytes)
        },
    )
    .map_err(|error| match error {
        // Outer readers use optional() for a missing event. A dangling
        // checkpoint reference must never look like an empty journal.
        rusqlite::Error::QueryReturnedNoRows => invalid(format!("missing checkpoint {expected}")),
        other => other,
    })
}

fn flush_wal(db: &Connection) -> anyhow::Result<()> {
    let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    anyhow::ensure!(
        busy == 0,
        "another connection is holding the journal open; retry migration when idle"
    );
    Ok(())
}

impl super::Journal {
    // Must run under Store's exclusive session lock. Never copy the large
    // source database. Each batch commits only after decoding the replacement
    // through the normal reader and comparing it with the original.
    pub(crate) fn migrate(&mut self) -> anyhow::Result<()> {
        use anyhow::{Context, ensure};
        use rusqlite::TransactionBehavior::Immediate;
        let db = &mut self.0;
        // Migration visits snapshots in digest order. Keep shared chunks hot
        // across batches on this short-lived connection (negative units are KiB).
        db.pragma_update(None, "cache_size", -131_072)?;
        flush_wal(db)?;
        let tx = db.transaction_with_behavior(Immediate)?;
        if super::check_version(&tx, false)? == 1 {
            upgrade(&tx)?;
        }
        tx.commit()?;
        let total: u64 = db.query_row(
            "SELECT count(*) FROM checkpoint_blobs WHERE encoding=0",
            [],
            |row| row.get(0),
        )?;
        eprintln!("Migrating {total} legacy checkpoints");
        let mut last = String::new();
        let mut done = 0;
        let mut processed = 0u64;
        let mut since_flush = 0;
        while done < total {
            let tx = db.transaction_with_behavior(Immediate)?;
            let mut size = 0;
            while size < 64 * 1024 * 1024 && done < total {
                let key: String = tx.query_row(
                    "SELECT digest FROM checkpoint_blobs
                     WHERE digest>?1 AND encoding=0 ORDER BY digest LIMIT 1",
                    [&last],
                    |row| row.get(0),
                )?;
                let original =
                    load(&tx, &key).with_context(|| format!("read legacy checkpoint {key}"))?;
                let manifest = encode(&tx, &original)?;
                let changed = tx.execute(
                    "UPDATE checkpoint_blobs SET content=?1, encoding=1
                     WHERE digest=?2 AND encoding=0",
                    params![manifest, key],
                )?;
                ensure!(changed == 1, "checkpoint changed during migration");
                ensure!(
                    load(&tx, &key)? == original,
                    "checkpoint verification failed for {key}"
                );
                size += original.len() as u64;
                done += 1;
                last = key;
            }
            tx.commit()?;
            processed += size;
            since_flush += size;
            if since_flush >= 512 * 1024 * 1024 || done == total {
                eprintln!(
                    "Verified {done}/{total} checkpoints ({} MiB)",
                    processed >> 20
                );
                flush_wal(db)?;
                since_flush = 0;
            }
        }
        let free: u64 = db.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        if free > 0 {
            eprintln!("Reclaiming {free} free pages with VACUUM");
            db.execute_batch("VACUUM").context(
                "compact journal; conversion is committed, rerun migration to retry compaction",
            )?;
            flush_wal(db)?;
        }
        let check: String = db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(check == "ok", "journal quick_check failed: {check}");
        ensure!(
            !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "journal foreign key check failed"
        );
        eprintln!("Journal migration complete");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Journal, RunReader, session::Store};
    use std::path::Path;

    fn legacy(path: &Path, content: &[u8]) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(super::super::SCHEMA).unwrap();
        let digest = key(content);
        db.execute(
            "INSERT INTO checkpoint_blobs VALUES (?1,?2)",
            params![digest, content],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events VALUES(1,1,'r','Work',1,?1,'[]','[]','{}')",
            [digest],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO runs VALUES('r','Work',1,1,1);
            INSERT INTO budgets VALUES('r',x'7b7d');",
        )
        .unwrap();
    }

    #[test]
    fn mixed_history_preserves_budget_resume_across_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.sqlite3");
        let initial = br#"{"phase":"Work","data":"test"}"#;
        let terminal = br#"{"phase":"Exhausted","data":"test","assessment":"Run budget exhausted: metered tokens"}"#;
        legacy(&path, initial);
        let reader = RunReader::open(&path).unwrap();
        assert_eq!(reader.snapshot("r", None).unwrap().unwrap(), initial);
        let mut writer = Journal::open(&path).unwrap();
        writer.commit("r", "Exhausted", 1, terminal).unwrap();
        writer.commit("other", "Work", 1, b"other").unwrap();
        for _ in 0..2 {
            assert_eq!(
                reader.budget_resume_checkpoint("r").unwrap(),
                Some((1, "Work".into()))
            );
            writer.migrate().unwrap();
            assert_eq!(writer.checkpoint(None).unwrap().unwrap(), b"other");
            assert_eq!(reader.snapshot("r", Some(1)).unwrap().unwrap(), initial);
            assert_eq!(reader.snapshot("r", None).unwrap().unwrap(), terminal);
            assert_eq!(writer.budget("r").unwrap().unwrap(), b"{}");
        }
        writer.commit("r","Exhausted",1,br#"{"phase":"Exhausted","data":"changed","assessment":"Run budget exhausted: metered tokens"}"#).unwrap();
        assert!(reader.budget_resume_checkpoint("r").unwrap().is_none());
    }

    #[test]
    fn migration_refuses_live_writer_and_rolls_back_corrupt_batch() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::create_dir(workspace.join(".ratio")).unwrap();
        let path = workspace.join(".ratio/runs.sqlite3");
        let bytes = vec![b'x'; 512 * 1024];
        legacy(&path, &bytes);
        let store = Store::open(workspace).unwrap();
        assert!(Store::migrate_journal(workspace).is_err());
        let db = Connection::open(&path).unwrap();
        assert_eq!(super::super::check_version(&db, false).unwrap(), 1);
        drop(store);
        db.execute("INSERT INTO checkpoint_blobs VALUES('zzz',x'00')", [])
            .unwrap();
        assert!(Store::migrate_journal(workspace).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM checkpoint_chunks", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            0
        );
        assert_eq!(load(&db, &key(&bytes)).unwrap(), bytes);
        db.execute("DELETE FROM checkpoint_blobs WHERE digest='zzz'", [])
            .unwrap();
        Store::migrate_journal(workspace).unwrap();
        assert!(path.metadata().unwrap().len() < bytes.len() as u64);
        assert_eq!(load(&db, &key(&bytes)).unwrap(), bytes);
        db.execute("UPDATE checkpoint_chunks SET data=x'00'", [])
            .unwrap();
        assert!(RunReader::open(&path).unwrap().snapshot("r", None).is_err());
    }

    #[test]
    fn shifted_snapshots_share_chunks_and_reopen_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.sqlite3");
        let mut writer = Journal::open(&path).unwrap();
        let data: Vec<u8> = (0..32768u32)
            .flat_map(|i| digest(&SHA256, &i.to_le_bytes()).as_ref().to_vec())
            .collect();
        for i in 1..=12 {
            let mut bytes = data.clone();
            bytes.splice(100..100, vec![b'a'; i]);
            writer.commit("r", "Work", 1, &bytes).unwrap();
        }
        let stored: u64 = writer
            .0
            .query_row("SELECT sum(length(data)) FROM checkpoint_chunks", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(stored < 2 * data.len() as u64, "{stored} bytes stored");
        drop(writer);
        let reader = RunReader::open(&path).unwrap();
        for i in 1..=12 {
            let mut bytes = data.clone();
            bytes.splice(100..100, vec![b'a'; i]);
            assert!(reader.snapshot("r", Some(i as u64)).unwrap().unwrap() == bytes);
        }
    }
}
