use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use cortana_core::BoxError;
use cortana_store_sqlite::SqliteTapeStore;

/// Open the app's transcript database and finish any legacy tape migration.
pub(super) async fn open(data_dir: &Path) -> Result<SqliteTapeStore, BoxError> {
    let data_dir = if data_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        data_dir
    };
    fs::create_dir_all(data_dir)?;
    let database = data_dir.join("transcripts.db");
    let store = SqliteTapeStore::open(&database)
        .map_err(|error| format!("Could not open {} ({error})", database.display()))?;
    let legacy = data_dir.join("tapes");
    if !legacy.try_exists()? {
        return Ok(store);
    }

    // Keep other starts from moving tapes/ while the JSONL reader opens files by path.
    let _migration = migration_lock(data_dir).await?;
    if !legacy.try_exists()? {
        return Ok(store);
    }
    let report = store.import_jsonl(&legacy).await.map_err(|error| {
        format!(
            "Could not import legacy tapes in {} ({error})",
            legacy.display()
        )
    })?;
    let archive = archive_tapes(data_dir, &legacy)?;
    tracing::info!(
        tapes_inserted = report.tapes_inserted,
        tapes_extended = report.tapes_extended,
        entries_imported = report.entries_imported,
        tapes_skipped = report.tapes_skipped,
        archive = ?archive,
        "Imported legacy tapes"
    );
    Ok(store)
}

async fn migration_lock(data_dir: &Path) -> io::Result<File> {
    let data_dir = data_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let directory = File::open(data_dir)?;
        directory.lock()?;
        Ok(directory)
    })
    .await?
}

fn archive_tapes(data_dir: &Path, legacy: &Path) -> Result<Option<PathBuf>, BoxError> {
    let mut archive = data_dir.join("tapes.imported");
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let mut suffix = 1;
    loop {
        match rename_archive(legacy, &archive) {
            Ok(()) => return Ok(Some(archive)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                archive = data_dir.join(format!("tapes.imported-{timestamp}-{suffix}"));
                suffix += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !legacy.try_exists()? => {
                return Ok(None);
            }
            Err(error) => {
                return Err(format!(
                    "Could not archive {} to {} ({error})",
                    legacy.display(),
                    archive.display()
                )
                .into());
            }
        }
    }
}

fn rename_archive(legacy: &Path, archive: &Path) -> io::Result<()> {
    // The migration lock makes the existence check and rename exclusive among starts.
    // Checking first also keeps a rename from replacing an existing empty directory.
    match fs::symlink_metadata(archive) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(legacy, archive),
        Err(error) => Err(error),
    }
}
