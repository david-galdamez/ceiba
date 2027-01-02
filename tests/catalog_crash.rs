//! Crash test for the catalog (Phase 6, step 9; ADR 0006, ADR 0010).
//!
//! One database runs four logged operations (create a model, insert a
//! document, drop the model, create it again) with the checkpoint off, so the
//! four records stay in the WAL. The database file is read after the
//! bootstrap, while the pager is alive: the WAL is the write-back store, so it still
//! holds the empty catalog (`D0`). Every cut of the WAL is then restored with
//! `D0` in a fresh directory, and `Database::open` must recover to the state
//! of the last record that is complete.
//!
//! Cuts for each record `k` (0 to 4, `Ek` is where record `k` ends and `E0` is
//! the WAL header): at `Ek`, at `Ek + 1` and in the middle of record `k + 1`.
//! The last two leave a torn record, which recovery drops.

#[path = "support/db.rs"]
mod db;
#[path = "support/image.rs"]
mod image;

use std::fs;

use anyhow::{Context, Result, ensure};
use ceiba::catalog::Database;
use ceiba::document::{DocumentBuilder, Uuid};
use ceiba::storage::wal::format::LogReader;
use ceiba::storage::wal::log::wal_path;
use db::{new_pager, temp_db};
use image::image;

const MODEL: &str = "people";
const OPERATIONS: usize = 4;

/// What a state must hold after recovery.
struct Expect {
    /// Whether the model exists.
    model: bool,
    /// Whether the inserted document is found.
    document: bool,
}

/// `states[k]` is the state after `k` records.
const STATES: [Expect; 5] = [
    Expect {
        model: false,
        document: false,
    },
    Expect {
        model: true,
        document: false,
    },
    Expect {
        model: true,
        document: true,
    },
    Expect {
        model: false,
        document: false,
    },
    Expect {
        model: true,
        document: false,
    },
];

const fn doc_id() -> Uuid {
    Uuid::from_bytes([7; 16])
}

fn document() -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(doc_id())?;
    b.finish()?;
    Ok(buf)
}

/// The database file after the bootstrap, the full WAL, and where each record
/// ends (`ends[0]` is the header size).
fn fixture() -> Result<(Vec<u8>, Vec<u8>, Vec<usize>)> {
    let (_dir, path) = temp_db()?;
    let mut db = Database::from_pager(new_pager(&path)?)?;
    db.engine_mut()
        .pager_mut()
        .set_checkpoint_threshold(u64::MAX);
    let base = image(db.engine().pager(), &path)?;

    db.create_model(MODEL, None)?;
    db.insert(MODEL, doc_id(), &document()?)?;
    db.drop_model(MODEL)?;
    db.create_model(MODEL, None)?;

    let wal = fs::read(wal_path(&path))?;
    let reader = LogReader::new(&wal)?;
    let mut ends = vec![32];
    for record in reader {
        ensure!(
            Some(&record.offset()) == ends.last(),
            "records not adjacent"
        );
        ends.push(
            record
                .offset()
                .checked_add(record.byte_len())
                .context("overflow")?,
        );
    }
    ensure!(
        ends.len() == OPERATIONS.checked_add(1).context("overflow")?,
        "expected {OPERATIONS} records, got {}",
        ends.len().saturating_sub(1)
    );
    ensure!(ends.last() == Some(&wal.len()), "the WAL has a stale tail");
    Ok((base, wal, ends))
}

/// Restores the files, opens the database and checks it against `state`.
fn check(base: &[u8], wal: &[u8], len: usize, state: usize) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("r.db");
    fs::write(&path, base)?;
    fs::write(wal_path(&path), wal.get(..len).context("cut past the end")?)?;

    let db = Database::open(&path).context("open failed")?;
    let expect = STATES.get(state).context("no such state")?;

    let mut names = Vec::new();
    db.models(|name, _| {
        names.push(name.to_string());
        Ok(())
    })?;
    let want: Vec<String> = if expect.model {
        vec![MODEL.to_owned()]
    } else {
        Vec::new()
    };
    ensure!(names == want, "models {names:?}, want {want:?}");

    // Full accounting: every page is in a tree or on the free list.
    let tree_stats = db.verify().context("verify failed")?;
    ensure!(tree_stats.entries >= names.len(), "catalog entries missing");

    if expect.model {
        let mut out = Vec::new();
        let found = db.find(MODEL, doc_id(), &mut out)?;
        ensure!(
            found == expect.document,
            "document found = {found}, want {}",
            expect.document
        );
    }
    Ok(())
}

#[test]
fn recovers_to_the_last_complete_record_at_every_cut() -> Result<()> {
    let (base, wal, ends) = fixture()?;
    for (k, end) in ends.iter().copied().enumerate() {
        check(&base, &wal, end, k).with_context(|| format!("cut at E{k}"))?;
        let Some(next) = ends.get(k.checked_add(1).context("overflow")?).copied() else {
            continue;
        };
        let plus_one = end.checked_add(1).context("overflow")?;
        let mid = end
            .checked_add(next.checked_sub(end).context("order")? / 2)
            .context("overflow")?;
        ensure!(plus_one < next && mid < next, "record {} too short", k + 1);
        check(&base, &wal, plus_one, k).with_context(|| format!("cut at E{k} + 1"))?;
        check(&base, &wal, mid, k).with_context(|| format!("cut in record {}", k + 1))?;
    }
    Ok(())
}
