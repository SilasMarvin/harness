use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use harness_data_duckdb::Config;
use harness_data_duckdb::DataAccess;
use harness_data_duckdb::Error;
use harness_data_duckdb::Migration;
use tempfile::TempDir;

const INITIAL: Migration<'static> =
    Migration { version: 1, sql: "CREATE TABLE history.main.facts (id BIGINT, text VARCHAR);" };

fn config(root: &TempDir) -> Config {
    let extensions = PathBuf::from(
        std::env::var_os("HARNESS_DUCKDB_EXTENSION_DIR")
            .expect("HARNESS_DUCKDB_EXTENSION_DIR must name preinstalled compatible extensions"),
    );
    Config::new(root.path(), "synthetic-generation", extensions).unwrap()
}

#[test]
fn rejects_relative_missing_roots_and_invalid_identity() {
    let directory = tempfile::tempdir().unwrap();
    assert!(Config::new("relative", "test", directory.path()).is_err());
    assert!(Config::new(directory.path().join("missing"), "test", directory.path()).is_err());
    assert!(Config::new(directory.path(), "../bad", directory.path()).is_err());
    assert!(Config::new(directory.path(), "test", "relative").is_err());
    assert!(!directory.path().join("missing").exists());
}

#[tokio::test]
async fn migration_order_is_checked_before_factory_work() {
    let directory = tempfile::tempdir().unwrap();
    let config = Config::new(directory.path(), "test", directory.path()).unwrap();
    assert!(matches!(
        DataAccess::initialize(config, &[Migration { version: 2, sql: "SELECT 1" }]).await,
        Err(Error::Migration(_))
    ));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn unavailable_extensions_do_not_initialize_storage() {
    let root = tempfile::tempdir().unwrap();
    let extensions = tempfile::tempdir().unwrap();
    let config = Config::new(root.path(), "test", extensions.path()).unwrap();
    assert!(matches!(DataAccess::initialize(config, &[]).await, Err(Error::Compatibility(_))));
    assert!(!root.path().join("catalog.sqlite").exists());
    assert!(!root.path().join("harness-data-generation").exists());
    assert_eq!(std::fs::read_dir(root.path().join("scratch")).unwrap().count(), 0);
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn cloned_operations_share_attachments_and_restart_preserves_data() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    assert!(matches!(
        DataAccess::open(config.clone(), &[INITIAL]).await,
        Err(Error::Generation(_))
    ));
    let access = DataAccess::initialize(config.clone(), &[INITIAL]).await.unwrap();
    access.with_connection(|connection| {
        let downloads: (bool, bool) = connection.query_row(
            "SELECT current_setting('autoinstall_known_extensions'), current_setting('autoload_known_extensions')",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(downloads, (false, false));
        connection.execute("INSERT INTO history.main.facts VALUES (?, ?)", harness_data_duckdb::duckdb::params![1, "synthetic fact"])?;
        connection.execute_batch("CREATE TABLE search.main.facts (id BIGINT, text VARCHAR); INSERT INTO search.main.facts VALUES (1, 'synthetic fact')")?;
        Ok(())
    }).await.unwrap();
    let count = access.clone().with_connection(|connection| Ok(connection.query_row(
        "SELECT (SELECT count(*) FROM history.main.facts) + (SELECT count(*) FROM search.main.facts)", [], |row| row.get::<_, i64>(0))?))
        .await.unwrap();
    assert_eq!(count, 2);
    access.shutdown().await;
    assert!(matches!(access.with_connection(|_| Ok(())).await, Err(Error::ShutDown)));
    assert!(matches!(
        DataAccess::initialize(config.clone(), &[INITIAL]).await,
        Err(Error::Generation(_))
    ));
    let reopened = DataAccess::open(config, &[INITIAL]).await.unwrap();
    let fact = reopened
        .with_connection(|connection| {
            Ok(connection.query_row(
                "SELECT text FROM history.main.facts WHERE id = 1",
                [],
                |row| row.get::<_, String>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(fact, "synthetic fact");
    reopened.shutdown().await;
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn current_schema_open_never_applies_pending_migrations() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    DataAccess::initialize(config.clone(), &[]).await.unwrap().shutdown().await;
    assert!(matches!(
        DataAccess::open_current(config.clone(), &[INITIAL]).await,
        Err(Error::Migration(_))
    ));
    let unchanged = DataAccess::open_current(config.clone(), &[]).await.unwrap();
    let counts = unchanged.with_connection(|connection| Ok(connection.query_row(
        "SELECT (SELECT count(*) FROM history.harness_data.migrations), (SELECT count(*) FROM information_schema.tables WHERE table_catalog='history' AND table_schema='main' AND table_name='facts')",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?)).await.unwrap();
    assert_eq!(counts, (0, 0));
    unchanged.shutdown().await;
    let writer = DataAccess::open(config.clone(), &[INITIAL]).await.unwrap();
    writer
        .with_connection(|connection| {
            connection
                .execute_batch("INSERT INTO history.main.facts VALUES (1, 'synthetic fact')")?;
            Ok(())
        })
        .await
        .unwrap();
    writer.shutdown().await;
    let current = DataAccess::open_current(config.clone(), &[INITIAL]).await.unwrap();
    let counts = current.with_connection(|connection| Ok(connection.query_row(
        "SELECT (SELECT count(*) FROM history.harness_data.migrations), (SELECT count(*) FROM history.main.facts)",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?)).await.unwrap();
    assert_eq!(counts, (1, 1));
    current.shutdown().await;
    let changed = Migration { version: 1, sql: "SELECT 1" };
    assert!(matches!(
        DataAccess::open_current(config.clone(), &[changed]).await,
        Err(Error::Migration(_))
    ));
    assert!(matches!(DataAccess::open_current(config, &[]).await, Err(Error::Migration(_))));
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn failed_pending_migrations_roll_back_sql_and_ledger() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    DataAccess::initialize(config.clone(), &[INITIAL]).await.unwrap().shutdown().await;
    let second = Migration {
        version: 2,
        sql: "INSERT INTO history.main.facts VALUES (2, 'rollback'); CREATE TABLE history.main.pending (id BIGINT);",
    };
    let failed = Migration { version: 3, sql: "INSERT INTO history.main.nonexistent VALUES (1)" };
    assert!(DataAccess::open(config.clone(), &[INITIAL, second, failed]).await.is_err());
    let access = DataAccess::open(config.clone(), &[INITIAL]).await.unwrap();
    let state = access.with_connection(|connection| Ok(connection.query_row(
        "SELECT (SELECT count(*) FROM history.main.facts), (SELECT count(*) FROM history.harness_data.migrations), (SELECT count(*) FROM information_schema.tables WHERE table_catalog='history' AND table_name='pending')",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)))?)).await.unwrap();
    assert_eq!(state, (0, 1, 0));
    access.shutdown().await;
    let upgraded = DataAccess::open(config, &[INITIAL, second]).await.unwrap();
    let count = upgraded
        .with_connection(|connection| {
            Ok(connection.query_row("SELECT count(*) FROM history.main.facts", [], |row| {
                row.get::<_, i64>(0)
            })?)
        })
        .await
        .unwrap();
    assert_eq!(count, 1);
    upgraded.shutdown().await;
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn refuses_checksum_version_and_catalog_identity_drift() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    DataAccess::initialize(config.clone(), &[INITIAL]).await.unwrap().shutdown().await;
    let wrong_identity =
        Config::new(root.path(), "wrong-generation", config.extension_directory()).unwrap();
    assert!(matches!(
        DataAccess::open(wrong_identity, &[INITIAL]).await,
        Err(Error::Generation(_))
    ));
    let changed = Migration {
        version: 1,
        sql: "CREATE TABLE history.main.facts (id BIGINT, text VARCHAR); -- changed",
    };
    assert!(matches!(DataAccess::open(config.clone(), &[changed]).await, Err(Error::Migration(_))));
    assert!(matches!(DataAccess::open(config.clone(), &[]).await, Err(Error::Migration(_))));
    let access = DataAccess::open(config.clone(), &[INITIAL]).await.unwrap();
    access
        .with_connection(|connection| {
            connection
                .execute_batch("UPDATE history.harness_data.generation SET identity='different'")?;
            Ok(())
        })
        .await
        .unwrap();
    access.shutdown().await;
    assert!(matches!(DataAccess::open(config, &[INITIAL]).await, Err(Error::Generation(_))));
}

#[tokio::test]
async fn missing_root_after_configuration_is_not_recreated() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("generation");
    std::fs::create_dir(&root).unwrap();
    let config = Config::new(&root, "test", directory.path()).unwrap();
    std::fs::remove_dir(&root).unwrap();
    assert!(matches!(
        DataAccess::initialize(config.clone(), &[]).await,
        Err(Error::Configuration(_))
    ));
    assert!(matches!(DataAccess::open(config, &[]).await, Err(Error::Configuration(_))));
    assert!(!root.exists());
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn unfinished_transactions_are_rolled_back() {
    let root = tempfile::tempdir().unwrap();
    let access = DataAccess::initialize(config(&root), &[INITIAL]).await.unwrap();
    assert!(matches!(
        access
            .with_connection(|connection| {
                connection.execute_batch(
                    "BEGIN; INSERT INTO history.main.facts VALUES (1, 'rollback')",
                )?;
                Ok(())
            })
            .await,
        Err(Error::UnfinishedTransaction)
    ));
    let count = access
        .with_connection(|connection| {
            Ok(connection.query_row("SELECT count(*) FROM history.main.facts", [], |row| {
                row.get::<_, i64>(0)
            })?)
        })
        .await
        .unwrap();
    assert_eq!(count, 0);
    access.shutdown().await;
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn failed_initialization_stays_incomplete() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    let invalid = Migration { version: 1, sql: "INSERT INTO history.main.nonexistent VALUES (1)" };
    assert!(DataAccess::initialize(config.clone(), &[invalid]).await.is_err());
    assert!(root.path().join(".harness-data-initializing").is_file());
    assert!(!root.path().join("harness-data-generation").exists());
    assert!(matches!(DataAccess::open(config.clone(), &[]).await, Err(Error::Generation(_))));
    assert!(matches!(DataAccess::initialize(config, &[]).await, Err(Error::Generation(_))));
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn native_panic_releases_admission_and_rolls_back() {
    let root = tempfile::tempdir().unwrap();
    let access = DataAccess::initialize(config(&root), &[INITIAL]).await.unwrap();
    assert!(matches!(
        access
            .with_connection::<()>(|connection| {
                connection.execute_batch(
                    "BEGIN; INSERT INTO history.main.facts VALUES (1, 'rollback')",
                )?;
                panic!("synthetic operation panic");
            })
            .await,
        Err(Error::Task(_))
    ));
    let count = access
        .with_connection(|connection| {
            Ok(connection.query_row("SELECT count(*) FROM history.main.facts", [], |row| {
                row.get::<_, i64>(0)
            })?)
        })
        .await
        .unwrap();
    assert_eq!(count, 0);
    access.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn cancelled_future_keeps_admission_until_native_work_drains() {
    let root = tempfile::tempdir().unwrap();
    let access = DataAccess::initialize(config(&root), &[INITIAL]).await.unwrap();
    let completed = Arc::new(AtomicBool::new(false));
    let flag = completed.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let operation_access = access.clone();
    let operation = tokio::spawn(async move {
        operation_access
            .with_connection(move |_| {
                started_tx.send(()).unwrap();
                release_rx.blocking_recv().unwrap();
                flag.store(true, Ordering::Release);
                Ok(())
            })
            .await
    });
    started_rx.await.unwrap();
    let queued_access = access.clone();
    let queued = tokio::spawn(async move { queued_access.with_connection(|_| Ok(())).await });
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    let closing_access = access.clone();
    let mut closing = tokio::spawn(async move { closing_access.shutdown().await });
    assert!(tokio::time::timeout(Duration::from_millis(30), &mut closing).await.is_err());
    assert!(matches!(queued.await.unwrap(), Err(Error::ShutDown)));
    assert!(!completed.load(Ordering::Acquire));
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), closing).await.unwrap().unwrap();
    assert!(completed.load(Ordering::Acquire));
    access.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn dropped_future_interrupts_running_sql() {
    let root = tempfile::tempdir().unwrap();
    let access = DataAccess::initialize(config(&root), &[]).await.unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let operation_access = access.clone();
    let operation = tokio::spawn(async move {
        operation_access
            .with_connection(move |connection| {
                started_tx.send(()).unwrap();
                connection.query_row(
                    "SELECT sum(sin(i)) FROM range(10000000000) t(i)",
                    [],
                    |row| row.get::<_, f64>(0),
                )?;
                Ok(())
            })
            .await
    });
    started_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), access.shutdown()).await.unwrap();
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn failed_statement_keeps_original_error_after_rollback() {
    let root = tempfile::tempdir().unwrap();
    let access = DataAccess::initialize(config(&root), &[INITIAL]).await.unwrap();
    let result = access
        .with_connection(|db| {
            db.execute_batch("BEGIN; INSERT INTO history.main.facts VALUES (1, 'rollback')")?;
            db.execute_batch("INSERT INTO history.main.nonexistent VALUES (1)")?;
            Ok(())
        })
        .await;
    assert!(matches!(result, Err(Error::DuckDb(_))), "{result:?}");
    let count = access
        .with_connection(|db| {
            Ok(db.query_row("SELECT count(*) FROM history.main.facts", [], |row| {
                row.get::<_, i64>(0)
            })?)
        })
        .await
        .unwrap();
    assert_eq!(count, 0);
    access.shutdown().await;
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn scratch_settings_bound_spill_inside_configured_directory() {
    for cap in [1_u64, 512] {
        let root = tempfile::tempdir().unwrap();
        let mut config = config(&root);
        config.memory_limit_bytes = std::num::NonZeroU64::new(32 * 1024 * 1024).unwrap();
        config.max_temp_directory_bytes = std::num::NonZeroU64::new(cap * 1024 * 1024).unwrap();
        let scratch = config.scratch_directory.clone();
        let access = DataAccess::initialize(config, &[]).await.unwrap();
        access.with_connection(move |db| {
            let settings: (i64, String, String, String) = db.query_row("SELECT current_setting('threads'), current_setting('memory_limit'), current_setting('temp_directory'), current_setting('max_temp_directory_size')", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
            assert_eq!(settings.0, 2);
            assert_eq!(settings.1, "32.0 MiB");
            assert_eq!(std::path::Path::new(&settings.2).parent(), Some(scratch.as_path()));
            assert_eq!(settings.3, format!("{cap}.0 MiB"));
            let result = db.query_row("SELECT sum(i) FROM (SELECT i FROM range(1000000) t(i) ORDER BY hash(i))", [], |row| row.get::<_, i64>(0));
            if cap == 1 {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("max_temp_directory_size"), "{error}");
            } else { assert_eq!(result?, 499999500000); }
            let bytes: u64 = std::fs::read_dir(&settings.2)?.map(|entry| entry.unwrap().metadata().unwrap().len()).sum();
            assert!(bytes <= cap * 1024 * 1024, "spill exceeded bound: {bytes}");
            Ok(())
        }).await.unwrap();
        access.shutdown().await;
    }
}

#[tokio::test]
#[ignore = "requires preinstalled extensions in HARNESS_DUCKDB_EXTENSION_DIR"]
async fn independent_engines_isolate_scratch_and_teardown() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    let first = DataAccess::initialize(config.clone(), &[]).await.unwrap();
    let second = DataAccess::open_current(config.clone(), &[]).await.unwrap();
    let scratch = |db: &mut harness_data_duckdb::duckdb::Connection| {
        Ok(std::path::PathBuf::from(db.query_row(
            "SELECT current_setting('temp_directory')",
            [],
            |row| row.get::<_, String>(0),
        )?))
    };
    let first_path = first.with_connection(scratch).await.unwrap();
    let second_path = second.with_connection(scratch).await.unwrap();
    assert_ne!(first_path, second_path);
    assert_eq!(first_path.parent(), Some(config.scratch_directory.as_path()));
    assert_eq!(second_path.parent(), Some(config.scratch_directory.as_path()));
    let retained = first_path.join("duckdb_temp_probe.tmp");
    std::fs::write(&retained, b"first engine").unwrap();
    second.shutdown().await;
    assert!(!second_path.exists());
    assert_eq!(std::fs::read(&retained).unwrap(), b"first engine");
    let value = first
        .with_connection(|db| Ok(db.query_row("SELECT 42", [], |row| row.get::<_, i64>(0))?))
        .await
        .unwrap();
    assert_eq!(value, 42);
    first.shutdown().await;
    assert!(!first_path.exists());
}
