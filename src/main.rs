use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use irisqo::{
    AppState,
    cli::Command,
    db::{self, pool::Operation, setup},
    handlers::openapi,
    models::{DbOptions, Options, Role, new_instance_id},
    otel::{self, Telemetry},
    services,
};
use tokio::net::TcpListener;
use tokio::signal;
use tokio_util::sync::CancellationToken;
use utoipa::OpenApi;

/// Time for `kill` at the end of a shutdown; past it the other instances release the jobs.
const KILL_TIMEOUT: Duration = Duration::from_secs(3);

#[tokio::main]
async fn main() {
    match Command::load() {
        Command::Serve(options) => serve(options).await,
        // only the SQL on stdout: no telemetry, which may log there
        Command::MigrationsSql {
            schema,
            create_schema,
        } => print!("{}", setup::migrations_sql(&schema, create_schema)),
        Command::OpenApi => println!(
            "{}",
            openapi::ApiDoc::openapi()
                .to_pretty_json()
                .expect("the description is JSON")
        ),
        Command::MigrationsRun { options, recreate } => {
            let telemetry = Telemetry::init(options.environment, None);
            migrate(&options.db, recreate).await;
            telemetry.shutdown();
        }
    }
}

/// `irisqo migrations run`: creates the schema (dropping it first with `--recreate`) and runs the migrations.
async fn migrate(db: &DbOptions, recreate: bool) {
    let schema = db.schema.as_str();
    let pool = setup::connect(db, 1, "irisqo migrations run").await;
    if recreate {
        tracing::warn!(schema, "--recreate: dropping the schema with all its data");
        setup::drop_schema(&pool, schema).await;
    }
    setup::migrate_schema(&pool, db).await;
    pool.close().await;
    tracing::info!(schema, "migrations applied");
}

async fn serve(options: Options) {
    let instance_id = new_instance_id();
    let telemetry = Telemetry::init(options.environment, Some(&instance_id));

    // one for the whole life: a signal during the start must not be lost
    let mut signal = pin!(shutdown_signal());
    let state = tokio::select! {
        state = AppState::new_as(options, instance_id) => state,
        () = &mut signal => return telemetry.shutdown(),
    };
    let roles = state.options.effective_roles();
    tracing::info!(instance_id = %state.instance_id, environment = %state.options.environment, %roles, "starting");
    if roles.serves_clients()
        && state.options.api_tokens.is_none()
        && !state.options.environment.is_development()
    {
        tracing::warn!(
            "no --api-token (IRISQO_API_TOKEN): the API is open to anyone who reaches it"
        );
    }
    if roles.contains(Role::Worker)
        && state.options.worker.signing_keys.is_none()
        && !state.options.environment.is_development()
    {
        tracing::warn!(
            "no --signing-key (IRISQO_SIGNING_KEY): deliveries go unsigned, and Standard Webhooks libraries refuse the webhooks"
        );
    }
    otel::metrics::register_pool_metrics(vec![
        ("http", state.pool.clone()),
        ("services", state.service_pool.pool().clone()),
    ]);
    // The heartbeat outlives the other services: it stops only once the workers are done.
    let heartbeat_stop = CancellationToken::new();
    let heartbeat = tokio::spawn({
        let state = Arc::clone(&state);
        let stop = heartbeat_stop.clone();
        async move { services::heartbeat::run(&state, stop).await }
    });
    tokio::join!(
        listen(&state),
        stop_on_signal(&state, signal),
        services::run(&state),
    );
    heartbeat_stop.cancel();
    _ = heartbeat
        .await
        .inspect_err(|err| tracing::error!("heartbeat error {:?}", err));

    // All workers have finished their jobs: release whatever is still locked by this instance.
    let killed = state
        .service_pool
        .run_within(Operation::Release, KILL_TIMEOUT, async |conn| {
            db::instances::kill(conn, &state.instance_id).await
        });
    if let Err(err) = killed.await {
        tracing::error!("db::instances::kill error {:?}", err);
    }
    tracing::info!("shutdown");
    // Flush the spans, metrics and logs still in the batches
    telemetry.shutdown();
}

/// Serves what the roles of the instance serve (the probes always) until shutdown.
async fn listen(state: &Arc<AppState>) {
    let addr: SocketAddr = SocketAddr::from(([0, 0, 0, 0], state.options.port));
    let listener = TcpListener::bind(addr).await.expect("Failed to bind");
    tracing::info!("listen {:?}", addr);
    irisqo::serve(state, listener)
        .await
        .expect("Failed to run axum::serve");
}

/// The signal, not the end of the server, starts the shutdown: an instance without the
/// API and the UI has nothing else to tell it.
async fn stop_on_signal(state: &AppState, signal: impl Future<Output = ()>) {
    signal.await;
    state.shutdown_token.cancel();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::warn!("signal received, starting graceful shutdown");
}
