pub mod instances;
pub mod jobqueue;
pub mod jobview;
pub mod pool;
pub mod retention;
pub mod setup;
pub mod stats;

/// A transaction for a read of a page that ends after `deadline` (`'5s'`), and plans no JIT:
/// compiling the plan of a short read costs more than running it.
pub async fn begin_read(
    db: &sqlx::PgPool,
    deadline: &str,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT set_config('jit', 'off', true), set_config('statement_timeout', $1, true)")
        .bind(deadline)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// The statement ran past its deadline (`statement_timeout`) or waited too long for a lock (`lock_timeout`).
pub fn is_past_deadline(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(err) if matches!(err.code().as_deref(), Some("57014" | "55P03")))
}

/// `%` and `_` of a search term match themselves in `ILIKE`.
pub(crate) fn like_pattern(term: &str) -> String {
    let escaped = term
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

#[test]
fn like_pattern_escapes() {
    assert_eq!(like_pattern("50%_off"), "%50\\%\\_off%");
}
