//! Shared helpers for building lightweight `db_init` binaries around SQLx migrations.
//!
//! This crate is intended for application repositories that want a tiny local
//! `db_init` binary while reusing the common pieces:
//!
//! - optional `.env` loading
//! - database URL resolution with explicit priority
//! - PostgreSQL connection setup
//! - SQLx migration execution
//! - optional post-migration hooks

use std::{env, future::Future, path::Path};

use anyhow::{Context, Result, anyhow};
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbInitOptions {
    pub max_connections: u32,
}

impl Default for DbInitOptions {
    fn default() -> Self {
        Self { max_connections: 5 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseUrlSource {
    CliArgument,
    EnvVar(String),
    ConfigValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseUrlResolution {
    pub database_url: String,
    pub source: DatabaseUrlSource,
}

pub fn load_dotenv_if_exists(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(());
    }
    dotenvy::from_path(path).with_context(|| format!("failed to load {}", path.display()))?;
    Ok(())
}

pub fn resolve_database_url<F>(
    cli_database_url: Option<String>,
    env_keys: &[&str],
    load_config_database_url: F,
) -> Result<DatabaseUrlResolution>
where
    F: FnOnce() -> Result<Option<String>>,
{
    if let Some(database_url) = sanitize(cli_database_url) {
        return Ok(DatabaseUrlResolution {
            database_url,
            source: DatabaseUrlSource::CliArgument,
        });
    }

    for key in env_keys {
        if let Some(database_url) = sanitize(env::var(key).ok()) {
            return Ok(DatabaseUrlResolution {
                database_url,
                source: DatabaseUrlSource::EnvVar((*key).to_string()),
            });
        }
    }

    if let Some(database_url) = sanitize(load_config_database_url()?) {
        return Ok(DatabaseUrlResolution {
            database_url,
            source: DatabaseUrlSource::ConfigValue,
        });
    }

    let mut resolution_hints = vec!["--database-url".to_string()];
    if !env_keys.is_empty() {
        resolution_hints.push(format!("env vars [{}]", env_keys.join(", ")));
    }
    resolution_hints.push("config database URL".to_string());

    Err(anyhow!(
        "missing database URL; provide one via {}",
        resolution_hints.join(", ")
    ))
}

pub async fn connect_pool(database_url: &str, options: DbInitOptions) -> Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(options.max_connections)
        .connect(database_url)
        .await
        .context("failed to connect postgres")
}

pub async fn run_migrations(pool: &PgPool, migrator: &'static Migrator) -> Result<()> {
    migrator
        .run(pool)
        .await
        .context("failed to run database migrations")
}

pub async fn init_database(
    database_url: &str,
    migrator: &'static Migrator,
    options: DbInitOptions,
) -> Result<PgPool> {
    init_database_with_hook(database_url, migrator, options, |_pool| async { Ok(()) }).await
}

pub async fn init_database_with_hook<F, Fut>(
    database_url: &str,
    migrator: &'static Migrator,
    options: DbInitOptions,
    after_migrate: F,
) -> Result<PgPool>
where
    F: FnOnce(&PgPool) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let pool = connect_pool(database_url, options).await?;
    run_migrations(&pool, migrator).await?;
    after_migrate(&pool).await?;
    Ok(pool)
}

fn sanitize(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{
        DatabaseUrlResolution, DatabaseUrlSource, load_dotenv_if_exists, resolve_database_url,
    };
    use anyhow::Result;
    use std::{
        env, fs,
        path::PathBuf,
        sync::{Mutex, OnceLock},
        time::{SystemTime, UNIX_EPOCH},
    };

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn unique_temp_path(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time after epoch")
            .as_nanos();
        env::temp_dir().join(format!("cloudiful-db-init-{name}-{unique}.env"))
    }

    fn clear_env(keys: &[&str]) {
        for key in keys {
            unsafe { env::remove_var(key) };
        }
    }

    #[test]
    fn resolve_database_url_prefers_cli_then_env_then_config() -> Result<()> {
        let _guard = env_lock().lock().expect("env lock");
        clear_env(&["PRIMARY_DB_URL", "DATABASE_URL"]);
        unsafe { env::set_var("PRIMARY_DB_URL", "postgres://env") };

        let cli = resolve_database_url(
            Some(" postgres://cli ".to_string()),
            &["PRIMARY_DB_URL", "DATABASE_URL"],
            || Ok(Some("postgres://config".to_string())),
        )?;
        assert_eq!(
            cli,
            DatabaseUrlResolution {
                database_url: "postgres://cli".to_string(),
                source: DatabaseUrlSource::CliArgument,
            }
        );

        let env_value = resolve_database_url(None, &["PRIMARY_DB_URL", "DATABASE_URL"], || {
            Ok(Some("postgres://config".to_string()))
        })?;
        assert_eq!(
            env_value,
            DatabaseUrlResolution {
                database_url: "postgres://env".to_string(),
                source: DatabaseUrlSource::EnvVar("PRIMARY_DB_URL".to_string()),
            }
        );

        clear_env(&["PRIMARY_DB_URL", "DATABASE_URL"]);
        let config = resolve_database_url(None, &["PRIMARY_DB_URL", "DATABASE_URL"], || {
            Ok(Some(" postgres://config ".to_string()))
        })?;
        assert_eq!(
            config,
            DatabaseUrlResolution {
                database_url: "postgres://config".to_string(),
                source: DatabaseUrlSource::ConfigValue,
            }
        );
        Ok(())
    }

    #[test]
    fn resolve_database_url_reports_missing_input() {
        let _guard = env_lock().lock().expect("env lock");
        clear_env(&["PRIMARY_DB_URL", "DATABASE_URL"]);
        let error = resolve_database_url(None, &["PRIMARY_DB_URL", "DATABASE_URL"], || Ok(None))
            .expect_err("missing database URL should fail");
        assert!(error.to_string().contains("PRIMARY_DB_URL"));
        assert!(error.to_string().contains("DATABASE_URL"));
        assert!(error.to_string().contains("--database-url"));
    }

    #[test]
    fn load_dotenv_if_exists_loads_variables_and_ignores_missing_files() -> Result<()> {
        let _guard = env_lock().lock().expect("env lock");
        clear_env(&["DB_INIT_TEST_URL"]);

        let path = unique_temp_path("dotenv");
        fs::write(&path, "DB_INIT_TEST_URL=postgres://dotenv\n")?;
        load_dotenv_if_exists(&path)?;
        assert_eq!(
            env::var("DB_INIT_TEST_URL").ok().as_deref(),
            Some("postgres://dotenv")
        );

        clear_env(&["DB_INIT_TEST_URL"]);
        let missing = path.with_extension("missing");
        load_dotenv_if_exists(&missing)?;
        assert!(env::var("DB_INIT_TEST_URL").is_err());

        let _ = fs::remove_file(path);
        Ok(())
    }
}
