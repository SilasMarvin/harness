use std::fs;
use std::fs::OpenOptions;
use std::io::Write;

use duckdb::Connection;

use crate::Config;
use crate::Error;
use crate::OpenMode;
use crate::Result;
use crate::migrations;
use crate::migrations::OwnedMigration;
use crate::paths::MARKER;
use crate::paths::literal;
use crate::paths::path_literal;

const ENGINE_VERSION: &str = "v1.5.5";
const INITIALIZING: &str = ".harness-data-initializing";
const EXTENSIONS: [(&str, &str); 3] =
    [("sqlite_scanner", "f79b1db"), ("ducklake", "d8a1881e"), ("lance", "2f167ea")];

pub(crate) struct Engine {
    pub connection: Connection,
    // DuckDB uses fixed spill filenames and cleans its entire temporary directory.
    _scratch: tempfile::TempDir,
}

pub(crate) fn open(
    config: &Config,
    migrations: &[OwnedMigration],
    mode: OpenMode,
) -> Result<Engine> {
    let initialize = mode == OpenMode::Initialize;
    config.validate()?;
    let catalog = config.root.join("catalog.sqlite");
    let parquet = config.root.join("parquet");
    let lance = config.root.join("lance");
    let marker = config.root.join(MARKER);
    let reservation = config.root.join(INITIALIZING);
    if initialize {
        if [&catalog, &parquet, &lance, &marker, &reservation].iter().any(|path| path.exists()) {
            return Err(Error::Generation(
                "generation paths already exist; initialize requires a fresh generation".into(),
            ));
        }
    } else {
        if reservation.exists() || !catalog.is_file() || !parquet.is_dir() || !lance.is_dir() {
            return Err(Error::Generation("generation is missing or incomplete".into()));
        }
        if fs::read_to_string(&marker)? != config.generation {
            return Err(Error::Generation("root marker differs from configured generation".into()));
        }
    }

    fs::create_dir_all(&config.scratch_directory)?;
    let scratch =
        tempfile::Builder::new().prefix("engine-").tempdir_in(&config.scratch_directory)?;
    let settings = duckdb::Config::default()
        .enable_autoload_extension(false)?
        .with("threads", config.threads.to_string())?
        .with("memory_limit", format!("{}B", config.memory_limit_bytes))?
        .with(
            "temp_directory",
            scratch
                .path()
                .to_str()
                .ok_or_else(|| Error::Configuration("UTF-8 paths required".into()))?,
        )?
        .with(
            "extension_directory",
            config
                .extensions
                .to_str()
                .ok_or_else(|| Error::Configuration("UTF-8 paths required".into()))?,
        )?;
    let mut connection = Connection::open_in_memory_with_flags(settings)?;
    // SET updates the pinned engine's spill manager, unlike the native open option.
    connection.execute_batch(&format!(
        "SET max_temp_directory_size = '{}B'",
        config.max_temp_directory_bytes
    ))?;
    let version: String = connection.query_row("SELECT version()", [], |row| row.get(0))?;
    if version != ENGINE_VERSION {
        return Err(Error::Compatibility(format!("expected {ENGINE_VERSION}, loaded {version}")));
    }
    let platform: String = connection.query_row("PRAGMA platform", [], |row| row.get(0))?;
    if platform.contains('/') || platform.contains('\\') || platform == ".." {
        return Err(Error::Compatibility("unexpected engine platform".into()));
    }
    for (name, expected) in EXTENSIONS {
        let path = config
            .extensions
            .join(ENGINE_VERSION)
            .join(&platform)
            .join(format!("{name}.duckdb_extension"));
        if !path.is_file() {
            return Err(Error::Compatibility(format!(
                "preinstalled extension required: {}",
                path.display()
            )));
        }
        connection.execute_batch(&format!("LOAD {}", path_literal(&path)?))?;
        let loaded: String = connection.query_row(
            "SELECT extension_version FROM duckdb_extensions() WHERE extension_name = ? AND loaded",
            [name],
            |row| row.get(0),
        )?;
        if loaded != expected {
            return Err(Error::Compatibility(format!(
                "expected {name} {expected}, loaded {loaded}"
            )));
        }
    }

    if initialize {
        OpenOptions::new().write(true).create_new(true).open(&reservation)?;
        fs::create_dir(&parquet)?;
        fs::create_dir(&lance)?;
    }
    connection.execute_batch(&format!(
        "ATTACH {} AS history (DATA_PATH {}, CREATE_IF_NOT_EXISTS {}, AUTOMATIC_MIGRATION false, OVERRIDE_DATA_PATH false)",
        literal(&format!("ducklake:sqlite:{}", catalog.to_str().ok_or_else(|| Error::Configuration("UTF-8 paths required".into()))?)),
        path_literal(&parquet)?, initialize,
    ))?;
    connection
        .execute_batch(&format!("ATTACH {} AS search (TYPE LANCE)", path_literal(&lance)?))?;
    migrations::apply(&mut connection, &config.generation, migrations, mode)?;
    if initialize {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&marker)?;
        file.write_all(config.generation.as_bytes())?;
        file.sync_all()?;
        fs::remove_file(&reservation)?;
        fs::File::open(&config.root)?.sync_all()?;
    }
    Ok(Engine { connection, _scratch: scratch })
}
