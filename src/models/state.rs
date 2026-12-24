use bytes::Bytes;
use http_body_util::Full;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use sqlx::{Pool, Postgres};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{Held, Options, TargetPolicy, targets::GuardedResolver};
use crate::db::{
    jobqueue::{ActionOutcome, Moved},
    pool::ServicePool,
    setup,
};
use crate::features::kafka::Kafka;
use crate::features::stats::Stats;

#[cfg(not(any(feature = "rustls", feature = "native-tls")))]
compile_error!("enable a TLS backend: feature `rustls` (default) or `native-tls`");

/// The TLS of the HTTP client; `rustls` wins when both features are on (e.g. `--all-features`).
#[cfg(feature = "rustls")]
type HttpsConnector<C> = hyper_rustls::HttpsConnector<C>;
#[cfg(all(feature = "native-tls", not(feature = "rustls")))]
type HttpsConnector<C> = hyper_tls::HttpsConnector<C>;

/// # Panics
/// With `rustls`, when `ca_file` is unreadable or holds no certificate, or when no root at all is found.
fn https_connector(
    http: HttpConnector<GuardedResolver>,
    ca_file: Option<&std::path::Path>,
) -> HttpsConnector<HttpConnector<GuardedResolver>> {
    #[cfg(feature = "rustls")]
    {
        // the system store (rustls-native-certs honours SSL_CERT_FILE / SSL_CERT_DIR) and --ca-file
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for err in &native.errors {
            tracing::warn!("system CA certificates: {err}");
        }
        roots.add_parsable_certificates(native.certs);
        if let Some(path) = ca_file {
            std::fs::read(path)
                .map_err(|e| e.to_string())
                .and_then(|pem| add_ca_pem(&mut roots, &pem))
                .unwrap_or_else(|e| panic!("--ca-file {}: {e}", path.display()));
        }
        assert!(
            !roots.is_empty(),
            "no trusted CA certificates: set SSL_CERT_FILE or --ca-file; the system store: {:?}",
            native.errors
        );
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(config)
            .https_or_http()
            .enable_http1()
            .wrap_connector(http)
    }
    #[cfg(all(feature = "native-tls", not(feature = "rustls")))]
    {
        // `Options::validate` refuses a `ca_file` here
        let _ = ca_file;
        HttpsConnector::new_with_connector(http)
    }
}

/// Adds the certificates of `pem` (`--ca-file`): at least one, and every one usable.
#[cfg(feature = "rustls")]
fn add_ca_pem(roots: &mut rustls::RootCertStore, pem: &[u8]) -> Result<(), String> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let certs: Vec<_> = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let found = certs.len();
    let (added, _) = roots.add_parsable_certificates(certs);
    if found == 0 || added < found {
        return Err(format!("{added} of {found} certificates usable"));
    }
    Ok(())
}

#[cfg(all(test, feature = "rustls"))]
mod tests {
    use super::*;

    #[test]
    fn a_ca_file_must_hold_only_usable_certificates() {
        let usable = |pem: &str| {
            let mut roots = rustls::RootCertStore::empty();
            add_ca_pem(&mut roots, pem.as_bytes()).map(|()| roots.len())
        };
        let ca = rcgen::generate_simple_self_signed(["ca.test".to_owned()]).expect("cert");
        let ca = ca.cert.pem();
        assert_eq!(usable(&ca), Ok(1));
        // a PEM block that is no certificate
        let junk = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert_eq!(
            usable(&format!("{ca}{junk}")),
            Err("1 of 2 certificates usable".into())
        );
        assert_eq!(usable(""), Err("0 of 0 certificates usable".into()));
    }

    #[tokio::test]
    async fn a_failed_tls_handshake_says_why() {
        let cert = rcgen::generate_simple_self_signed(["localhost".to_owned()]).expect("cert");
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .expect("server config");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("address").port();
        let server = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().expect("accept");
            let mut tls = rustls::ServerConnection::new(Arc::new(config)).expect("server");
            tls.complete_io(&mut tcp).is_err()
        });

        let policy = Arc::new(TargetPolicy::allow_all());
        let mut http = HttpConnector::new_with_resolver(GuardedResolver::new(policy));
        http.enforce_http(false);
        let client: Client<_, Full<Bytes>> =
            Client::builder(TokioExecutor::new()).build(https_connector(http, None));
        let url = format!("https://127.0.0.1:{port}/").parse().expect("url");
        let err = client.get(url).await.expect_err("an unknown issuer");
        assert_eq!(
            crate::models::Error::from(err).to_string(),
            "client error (Connect): invalid peer certificate: UnknownIssuer"
        );
        assert!(server.join().expect("server thread"));
    }
}

#[derive(Debug)]
pub struct AppState {
    /// What the instance was started with; it does not change.
    pub options: Options,
    pub instance_id: String,
    /// API, UI and probes: whatever `db.connections` leaves to them.
    pub pool: Pool<Postgres>,
    /// Background services (heartbeat, worker, scheduler, retention): sized by
    /// [`Options::service_connections`], so that HTTP cannot starve them.
    pub service_pool: ServicePool,
    pub client: Client<HttpsConnector<HttpConnector<GuardedResolver>>, Full<Bytes>>,
    /// The addresses a job may call, from `options.environment` and `options.allow_targets`;
    /// the resolver of `client` holds the same policy.
    pub targets: Arc<TargetPolicy>,
    /// The clients of `options.kafka`.
    pub kafka: Kafka,
    pub shutdown_token: CancellationToken,
    /// Ends the pause of the worker loader of this process: see [`AppState::wake_workers`].
    pub wake: Notify,
    /// The claimed jobs the worker holds: the heartbeat renews their leases.
    pub held: Held,
    /// Flows that lost or got a job, for the promoter of this process.
    promote_keys: Mutex<HashSet<String>>,
    promote_wake: Notify,
    /// The statistics for the API and the UI, read at most once a second.
    pub stats: Stats,
}

/// More keys than this are left to the pass of the scheduler.
const PROMOTE_KEYS_MAX: usize = 100_000;

impl AppState {
    /// Waits for the database of `options` and connects to it, creates the schema (`irisqo` by default) and
    /// runs the migrations in it, unless `options.no_migrate`.
    ///
    /// # Panics
    /// On options that [`Options::validate`] refuses, and when the database refuses the connection.
    #[must_use]
    pub async fn new(options: Options) -> Arc<AppState> {
        Self::new_as(options, new_instance_id()).await
    }

    /// [`AppState::new`] for `instance_id`, which the telemetry was given before.
    ///
    /// # Panics
    /// As [`AppState::new`].
    #[must_use]
    pub async fn new_as(options: Options, instance_id: String) -> Arc<AppState> {
        options.validate().expect("invalid options");
        setup::wait_until_up(&options.db, &instance_id)
            .await
            .expect("Unable to connect to Postgres");
        let pool = setup::connect(&options.db, options.http_connections(), &instance_id).await;
        // with --no-migrate the schema and the migrations are `irisqo migrations run`'s job
        if !options.no_migrate {
            setup::migrate_schema(&pool, &options.db).await;
        }
        warn_on_schema(&pool).await;
        warn_on_clock_skew(&pool).await;
        // the migrations above run on `pool`: only the services' statements are timed out
        let service_pool =
            setup::connect_services(&options.db, options.service_connections(), &instance_id).await;

        Self::with_pools(pool, service_pool, instance_id, options)
    }

    /// Builds the state on top of an already connected (and migrated) pool, shared by HTTP and
    /// the services.
    ///
    /// # Panics
    /// On options that [`Options::validate`] refuses.
    #[must_use]
    pub fn with_pool(pool: Pool<Postgres>, instance_id: String, options: Options) -> Arc<AppState> {
        options.validate().expect("invalid options");
        Self::with_pools(pool.clone(), ServicePool::new(pool), instance_id, options)
    }

    /// Builds the state on top of already connected (and migrated) pools.
    #[must_use]
    fn with_pools(
        pool: Pool<Postgres>,
        service_pool: ServicePool,
        instance_id: String,
        options: Options,
    ) -> Arc<AppState> {
        let targets = Arc::new(
            TargetPolicy::new(options.environment, options.allow_targets.clone())
                .with_clusters(options.kafka.keys().map(String::as_str)),
        );
        let kafka = Kafka::new(&options.kafka);
        // host names resolve only to the allowed addresses
        let mut http = HttpConnector::new_with_resolver(GuardedResolver::new(Arc::clone(&targets)));
        http.enforce_http(false);
        let https = https_connector(http, options.ca_file.as_deref());
        Arc::new(AppState {
            options,
            instance_id,
            pool,
            service_pool,
            client: Client::builder(TokioExecutor::new()).build::<_, Full<Bytes>>(https),
            targets,
            kafka,
            shutdown_token: CancellationToken::new(),
            wake: Notify::new(),
            held: Held::default(),
            promote_keys: Mutex::default(),
            promote_wake: Notify::new(),
            stats: Stats::default(),
        })
    }

    /// Hands `keys` (a free place or a new job) to the promoter and wakes it while a key waits.
    pub fn wake_promoter(&self, keys: impl IntoIterator<Item = impl Into<String>>) {
        let mut set = self
            .promote_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in keys {
            if set.len() >= PROMOTE_KEYS_MAX {
                break;
            }
            set.insert(key.into());
        }
        let pending = !set.is_empty();
        drop(set);
        if pending {
            self.promote_wake.notify_one();
        }
    }

    /// Up to `max` collected flow keys, which leave the set.
    pub fn take_promote_keys(&self, max: usize) -> Vec<String> {
        let mut set = self
            .promote_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        set.extract_if(|_| true).take(max).collect()
    }

    /// Resolves when [`AppState::wake_promoter`] was called since the last wait.
    pub async fn promoter_woken(&self) {
        self.promote_wake.notified().await;
    }

    /// Wakes what a user action on a job gave work to: the job queued again or a callback of its
    /// cancel, a freed place of the flow.
    #[must_use]
    pub fn wake_after(&self, (outcome, flows): (ActionOutcome, Vec<String>)) -> ActionOutcome {
        if outcome == ActionOutcome::Done {
            self.wake_workers();
            self.wake_promoter(flows);
        }
        outcome
    }

    /// [`AppState::wake_after`] of an action on several jobs, once for all; how many it moved.
    pub fn wake_moved(&self, Moved { count, flows }: Moved) -> u64 {
        if count > 0 {
            self.wake_workers();
            self.wake_promoter(flows);
        }
        count
    }

    /// A job was queued by the API, the UI or the scheduler: the worker of this process polls
    /// at once (off with `--no-wake`). The worker itself notifies `wake` directly.
    pub fn wake_workers(&self) {
        if self.options.worker.wake {
            self.wake.notify_one();
        }
    }
}

/// Only `/ready` refuses a schema that is not migrated, and nobody may ask it: says it once at the
/// start too. The instance still starts: the migrations may come later (`--no-migrate`).
async fn warn_on_schema(pool: &Pool<Postgres>) {
    let checked = match pool.acquire().await {
        Ok(mut conn) => setup::require_schema(&mut conn).await,
        Err(err) => Err(err),
    };
    if let Err(err) = checked {
        tracing::warn!("the schema is not ready: {err}");
    }
}

/// Job times come from the clock of the service but are compared with `now()` of the database:
/// warns once at the start when the clocks differ.
async fn warn_on_clock_skew(pool: &Pool<Postgres>) {
    const MAX_SKEW: chrono::TimeDelta = chrono::TimeDelta::seconds(1);
    let Ok(db_now) = sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT now()")
        .fetch_one(pool)
        .await
    else {
        return;
    };
    let skew = db_now - chrono::Utc::now();
    if skew.abs() > MAX_SKEW {
        tracing::warn!(
            "the clock of the database differs from this host by {} s: delays and schedules are off by that much",
            skew.num_seconds()
        );
    }
}

/// A unique name that sorts by time: a lower case ULID.
#[must_use]
pub fn new_ulid() -> String {
    ulid::Ulid::generate().to_string().to_lowercase()
}

/// `hostname:ulid`, also used as the Postgres `application_name`.
#[must_use]
pub fn new_instance_id() -> String {
    // a valid name: lower case, a-z 0-9 . _ : -
    let hostname = whoami::hostname()
        .unwrap_or_else(|_| "unknown".into())
        .to_lowercase()
        .replace(
            |c: char| !(c.is_ascii_alphanumeric() || ".-_".contains(c)),
            "-",
        );
    format!(
        "{}:{}",
        hostname.trim_start_matches(['.', '_', '-']),
        new_ulid()
    )
}
