//! The connection and the schema: what an instance (or `irisqo migrations run`) does before it works.

use std::{io, str::FromStr, time::Duration};

use sqlx::{
    ConnectOptions, PgConnection, Pool, Postgres,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::time::{self, Instant};

use crate::models::{DB_DEADLINE, DbOptions, Error};

/// The migrations of `sql/migrations`, embedded in the binary; a const, so that each run can
/// add its schema.
const MIGRATOR: Migrator = sqlx::migrate!("./sql/migrations");

/// A pool of `connections` whose connections see the tables of the schema first.
pub async fn connect(db: &DbOptions, connections: u32, app_name: &str) -> Pool<Postgres> {
    open(connect_options(db, app_name), connections).await
}

/// The pool of the background services: also ends a statement after `db.statement_timeout`,
/// which only [`crate::models::Options::validate`] checks, so the state alone connects it.
pub(crate) async fn connect_services(
    db: &DbOptions,
    connections: u32,
    app_name: &str,
) -> ServicePool {
    let timeout = db
        .statement_timeout
        .map(|t| ("statement_timeout", format!("{}ms", t.as_millis())));
    ServicePool(open(connect_options(db, app_name).options(timeout), connections).await)
}

fn connect_options(db: &DbOptions, app_name: &str) -> PgConnectOptions {
    PgConnectOptions::from_str(&db.url)
        .expect("Unable to parse the database URL")
        .application_name(app_name)
        // every statement and every function sees the tables of the schema
        .options([("search_path", db.schema.as_str())])
        // PgBouncer refuses it, and since Postgres 12 the default (1) is exact already
        .extra_float_digits(None)
}

async fn open(conn: PgConnectOptions, connections: u32) -> Pool<Postgres> {
    PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(Duration::from_secs(10))
        .after_connect(|conn, _meta| Box::pin(refuse_read_only(conn)))
        .connect_with(conn)
        .await
        .expect("Unable to connect to Postgres")
}

/// Returns once the database accepts writes: an outage at the start is waited out, not a reason to exit.
/// An error that waiting does not mend (a password, a missing database, a certificate) is returned.
pub async fn wait_until_up(db: &DbOptions, app_name: &str) -> Result<(), Error> {
    let options = connect_options(db, app_name);
    loop {
        let attempt = time::timeout(Duration::from_secs(5), async {
            Ok(is_read_only(&mut options.connect().await?).await?)
        });
        let reason = match attempt.await.unwrap_or(Err(Error::DbDeadline)) {
            Ok(false) => return Ok(()),
            Ok(true) => "the server is read-only".to_owned(),
            // no file of `sslrootcert`; with a Unix socket it is the socket of a stopped server
            Err(Error::DbError(sqlx::Error::Io(err)))
                if err.kind() == io::ErrorKind::NotFound && options.get_socket().is_none() =>
            {
                return Err(err.into());
            }
            Err(err) if passes_with_time(&err) => err.to_string(),
            Err(err) => return Err(err),
        };
        tracing::warn!("waiting for the database: {reason}");
        time::sleep(Duration::from_secs(2)).await;
    }
}

/// [`Error::is_transient`] without the certificates: one that is refused now is refused later too.
fn passes_with_time(err: &Error) -> bool {
    match err {
        Error::DbError(sqlx::Error::Tls(_)) => false,
        // how rustls refuses a certificate
        Error::DbError(sqlx::Error::Io(err)) if err.kind() == io::ErrorKind::InvalidData => false,
        err => err.is_transient(),
    }
}

/// A standby or a demoted primary.
async fn is_read_only(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    let read_only: String = sqlx::query_scalar("SELECT current_setting('transaction_read_only')")
        .fetch_one(conn)
        .await?;
    Ok(read_only == "on")
}

/// Refuses a read-only session, as libpq's `target_session_attrs=read-write`: kept in the pool, it
/// would fail every write.
pub async fn refuse_read_only(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    if is_read_only(conn).await? {
        return Err(sqlx::Error::Configuration("the server is read-only".into()));
    }
    Ok(())
}

/// Refuses a schema without `stats_top` (the latest migration): not migrated, or older.
/// Not `_sqlx_migrations`: `migrations_sql` does not create it.
pub async fn require_schema(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    const SQL: &str = "SELECT to_regclass('stats_top') IS NOT NULL";
    let migrated: bool = sqlx::query_scalar(SQL).fetch_one(conn).await?;
    if !migrated {
        return Err(sqlx::Error::Configuration(
            "the schema has no stats_top: run the migrations".into(),
        ));
    }
    Ok(())
}

/// The pool of the background services, which reach it only through [`bounded`]: a call they
/// add cannot wait without a deadline.
#[derive(Debug, Clone)]
pub struct ServicePool(Pool<Postgres>);

impl ServicePool {
    #[must_use]
    pub(crate) fn new(pool: Pool<Postgres>) -> Self {
        Self(pool)
    }

    /// Runs `query` within [`DB_DEADLINE`].
    pub async fn run<T>(
        &self,
        query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        bounded(&self.0, DB_DEADLINE, query).await
    }

    /// Runs `query` within `limit`: the heartbeat, the probe and the shutdown have their own.
    pub async fn run_within<T>(
        &self,
        limit: Duration,
        query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        bounded(&self.0, limit, query).await
    }

    /// The pool itself, without a deadline: for its metrics and for tests.
    #[must_use]
    pub fn pool(&self) -> &Pool<Postgres> {
        &self.0
    }
}

/// Runs `query` within `limit`, the wait for a connection included: a frozen server would hold it
/// for ever. A timed-out connection is closed: sqlx would ping it back into the pool and hang.
pub async fn bounded<T>(
    pool: &Pool<Postgres>,
    limit: Duration,
    query: impl AsyncFnOnce(&mut PgConnection) -> Result<T, Error>,
) -> Result<T, Error> {
    let deadline = Instant::now() + limit;
    let mut conn = time::timeout_at(deadline, pool.acquire())
        .await
        .map_err(|_| Error::DbDeadline)??;
    let res = time::timeout_at(deadline, query(&mut conn)).await;
    if res.is_err() {
        conn.close_on_drop();
    }
    res.map_err(|_| Error::DbDeadline)?
}

/// Drops the schema with everything in it. The caller checks the environment: this is for
/// development and tests (`irisqo migrations run --recreate`).
pub async fn drop_schema(pool: &Pool<Postgres>, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"
    )))
    .execute(pool)
    .await
    .expect("Unable to drop the schema");
}

/// Creates the schema when missing (unless `db.create_schema` is false), then runs the migrations
/// in it, under the session lock of sqlx: a transaction pooler breaks it (see `docs/migrations.md`).
pub async fn migrate_schema(pool: &Pool<Postgres>, db: &DbOptions) {
    let mut migrator = MIGRATOR;
    // migrations only add: an older binary starts on a newer schema
    migrator.set_ignore_missing(true);
    if db.create_schema {
        // valid (`Options::validate`), quoted all the same: sqlx inserts it as it is
        migrator.create_schema(format!("\"{}\"", db.schema));
    }
    migrator.run(pool).await.expect("Unable to run migrations");
}

/// The SQL of the migrations, in order, as one script for a tool other than `irisqo migrations run`
/// (Flyway, Liquibase, EF, psql). It starts by creating the schema (unless `create_schema` is
/// false) and making it the default one, as the connections of the server do: the migrations
/// name no schema.
///
/// `schema` is quoted into the script, so it must be valid (`Options::validate` checks it).
pub fn migrations_sql(schema: &str, create_schema: bool) -> String {
    let mut sql = if create_schema {
        format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\";\n")
    } else {
        String::new()
    };
    sql += &format!("SET search_path TO \"{schema}\";\n");
    for migration in MIGRATOR
        .iter()
        .filter(|migration| migration.migration_type.is_up_migration())
    {
        let body = migration.sql.as_str();
        sql += &format!(
            "\n-- migration {}: {}\n{body}",
            migration.version, migration.description
        );
        if !body.ends_with('\n') {
            sql.push('\n');
        }
    }
    sql
}

#[test]
fn the_script_has_every_migration_after_the_schema() {
    let sql = migrations_sql("mine", true);
    assert!(
        sql.starts_with("CREATE SCHEMA IF NOT EXISTS \"mine\";\nSET search_path TO \"mine\";\n")
    );
    assert!(sql.contains("\n-- migration 1: init\n"));
    assert!(sql.contains("CREATE TABLE instances ("));
    assert!(sql.ends_with('\n'));
    let existing = migrations_sql("mine", false);
    assert!(existing.starts_with("SET search_path TO \"mine\";\n"));
    assert!(existing.contains("CREATE TABLE instances ("));
}
