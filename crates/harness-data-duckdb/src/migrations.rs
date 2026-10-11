use duckdb::Connection;
use duckdb::params;
use sha2::Digest;
use sha2::Sha256;

use crate::Error;
use crate::OpenMode;
use crate::Result;

/// Trusted SQL affecting only `history`. Versions must be contiguous, starting at one.
/// SQL must not control transactions or write Lance, files, or another database.
#[derive(Clone, Copy, Debug)]
pub struct Migration<'a> {
    pub version: u32,
    pub sql: &'a str,
}

pub(crate) struct OwnedMigration {
    version: u32,
    sql: String,
    checksum: String,
}

pub(crate) fn prepare(migrations: &[Migration<'_>]) -> Result<Vec<OwnedMigration>> {
    migrations
        .iter()
        .enumerate()
        .map(|(index, migration)| {
            if usize::try_from(migration.version).ok() != index.checked_add(1)
                || migration.sql.trim().is_empty()
            {
                return Err(Error::Migration(
                    "nonempty migrations must have contiguous versions starting at one".into(),
                ));
            }
            Ok(OwnedMigration {
                version: migration.version,
                sql: migration.sql.to_owned(),
                checksum: format!("{:x}", Sha256::digest(migration.sql.as_bytes())),
            })
        })
        .collect()
}

pub(crate) fn apply(
    connection: &mut Connection,
    generation: &str,
    migrations: &[OwnedMigration],
    mode: OpenMode,
) -> Result<()> {
    let transaction = connection.transaction()?;
    let outcome = (|| {
        if mode == OpenMode::Initialize {
            transaction.execute_batch(
                "CREATE SCHEMA history.harness_data;
                 CREATE TABLE history.harness_data.generation (identity VARCHAR NOT NULL);
                 CREATE TABLE history.harness_data.migrations (version UINTEGER NOT NULL, checksum VARCHAR NOT NULL);",
            )?;
            transaction
                .execute("INSERT INTO history.harness_data.generation VALUES (?)", [generation])?;
        }
        let identities = transaction
            .prepare("SELECT identity FROM history.harness_data.generation")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<duckdb::Result<Vec<_>>>()?;
        if identities != [generation] {
            return Err(Error::Generation(
                "catalog identity differs from configured generation".into(),
            ));
        }
        let applied = transaction
            .prepare(
                "SELECT version, checksum FROM history.harness_data.migrations ORDER BY version",
            )?
            .query_map([], |row| Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?)))?
            .collect::<duckdb::Result<Vec<_>>>()?;
        for (index, (version, checksum)) in applied.iter().enumerate() {
            let expected = migrations.get(index).ok_or_else(|| {
                Error::Migration("catalog is newer than supplied migrations".into())
            })?;
            if *version != expected.version || checksum != &expected.checksum {
                return Err(Error::Migration(format!(
                    "migration version/checksum drift at version {version}"
                )));
            }
        }
        if mode == OpenMode::Current && applied.len() != migrations.len() {
            return Err(Error::Migration(
                "generation has unapplied migrations; migrate explicitly before opening the current schema".into(),
            ));
        }
        for migration in &migrations[applied.len()..] {
            transaction.execute_batch(&migration.sql)?;
            transaction.execute(
                "INSERT INTO history.harness_data.migrations VALUES (?, ?)",
                params![migration.version, migration.checksum],
            )?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => transaction.commit().map_err(Error::from),
        Err(error) => {
            transaction.rollback().map_err(|rollback| {
                Error::Migration(format!("{error}; rollback failed: {rollback}"))
            })?;
            Err(error)
        }
    }
}
