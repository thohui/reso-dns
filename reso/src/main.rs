use std::{sync::Arc, time::Duration};
use tokio::runtime::Builder;

use aes_gcm::{AesGcm, KeyInit};
use api::serve_web;
use database::{connect_core_db, run_core_db_migrations};
use env_config::EnvConfig;
use global::{Global, SharedGlobal};
use metrics::{service::MetricsService, task::run_metrics_truncation};
use reso_cache::DnsMessageCache;
use server_builder::{build_dns_server, update_server_state_on_config_changes};
use services::{
    auth::AuthService,
    config::ConfigService,
    domain_rules::{DomainRulesService, run_subscription_sync},
};
use std::io::IsTerminal;
use tokio::signal;
use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking;
use tracing_subscriber::{Layer, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    database::{connect_metrics_db, run_metrics_db_migrations},
    metrics::task::{run_client_hostname_resolution, run_client_pruning, run_metrics_compression},
    services::{api_keys::ApiKeysService, clients::ClientService, local_records::LocalRecordService},
};
mod api;
mod database;
mod env_config;
mod global;
mod local;
mod metrics;
mod middleware;
mod ratelimit;
mod reverse;
mod server_builder;
mod services;
mod time;
mod uuid;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    let worker_threads = std::thread::available_parallelism()?.get();
    let runtime = Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()?;
    runtime.block_on(run())
}

async fn run() -> anyhow::Result<()> {
    print_logo();

    let (nb, _guard) = non_blocking(std::io::stdout());

    let config = EnvConfig::from_env()?;

    tracing_subscriber::registry()
        .with(
            fmt::layer()
                .with_writer(nb)
                .with_target(false)
                .with_filter(LevelFilter::from(config.log_level)),
        )
        .init();

    let core_db_connection = Arc::new(connect_core_db(&config.db_path).await?);
    run_core_db_migrations(&core_db_connection).await?;

    let clients = Arc::new(ClientService::initialize(core_db_connection.clone()).await?);

    let metrics_db_connection = Arc::new(connect_metrics_db(&config.metrics_db_path).await?);
    run_metrics_db_migrations(&metrics_db_connection, clients.names()).await?;

    let config_service = ConfigService::initialize(core_db_connection.clone()).await?;

    let (handle, stats, metrics_service) = MetricsService::new(
        metrics_db_connection.clone(),
        clients.clone(),
        1000,
        config_service.subscribe(),
    )
    .await?;

    let cipher = AesGcm::new(&config.cookie_secret.into());

    let global: SharedGlobal = Arc::new(Global {
        cache: DnsMessageCache::default(),
        domain_rules: DomainRulesService::initialize(core_db_connection.clone()).await?,
        local_records: LocalRecordService::initialize(core_db_connection.clone()).await?,
        clients,
        api_keys: ApiKeysService::new(core_db_connection.clone()),
        config: config_service,
        auth: AuthService::new(core_db_connection.clone()),
        cipher,
        metrics: handle,
        stats,
        core_database: core_db_connection,
        metrics_database: metrics_db_connection.clone(),
    });

    let server = build_dns_server(global.clone()).await?;

    let shutdown = tokio_util::sync::CancellationToken::new();

    let dns_udp_shutdown = shutdown.child_token();
    let dns_tcp_shutdown = shutdown.child_token();
    let metrics_shutdown = shutdown.child_token();
    let web_shutdown = shutdown.child_token();

    let udp_clone = server.clone();
    let tcp_clone = server.clone();

    let dns_udp_handle = tokio::spawn(async move {
        if let Err(e) = udp_clone.serve_udp(config.dns_server_address, dns_udp_shutdown).await {
            tracing::error!("UDP server failed: {}", e);
        }
    });
    let dns_tcp_handle = tokio::spawn(async move {
        if let Err(e) = tcp_clone.serve_tcp(config.dns_server_address, dns_tcp_shutdown).await {
            tracing::error!("TCP server failed: {}", e);
        }
    });

    let metrics_handle = tokio::spawn(metrics_service.run(metrics_shutdown.clone()));

    let truncate_shutdown = shutdown.child_token();
    let truncate_db = metrics_db_connection.clone();
    let truncate_config_rx = global.config.subscribe();
    let truncate_handle = tokio::spawn(run_metrics_truncation(
        truncate_db,
        truncate_config_rx,
        truncate_shutdown,
    ));

    let compression_shutdown = shutdown.child_token();
    let compression_db = metrics_db_connection.clone();
    let compression_handle = tokio::spawn(run_metrics_compression(compression_db, compression_shutdown));

    let client_pruning_shutdown = shutdown.child_token();
    let client_pruning_handle = tokio::spawn(run_client_pruning(global.clients.clone(), client_pruning_shutdown));

    let hostname_shutdown = shutdown.child_token();
    let hostname_handle = tokio::spawn(run_client_hostname_resolution(
        global.clients.clone(),
        global.metrics_database.clone(),
        global.config.subscribe(),
        hostname_shutdown,
    ));

    let web_handle = tokio::spawn(serve_web(
        config.http_server_address,
        global.clone(),
        web_shutdown.clone(),
    ));

    let task_global = global.clone();
    let _config_watch_handle =
        tokio::spawn(async move { update_server_state_on_config_changes(task_global, server).await });

    let subscription_sync_shutdown = shutdown.child_token();
    let subscription_sync_global = global.clone();
    tokio::spawn(async move { run_subscription_sync(subscription_sync_global, subscription_sync_shutdown).await });

    #[cfg(unix)]
    {
        let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        signal::ctrl_c().await?;
    }

    tracing::info!("shutdown signal received");
    shutdown.cancel();

    let drain = async {
        let _ = dns_udp_handle.await;
        let _ = dns_tcp_handle.await;
        let _ = web_handle.await;
        let _ = truncate_handle.await;
        let _ = compression_handle.await;
        let _ = client_pruning_handle.await;
        let _ = hostname_handle.await;
    };

    match tokio::time::timeout(Duration::from_secs(10), drain).await {
        Ok(_) => tracing::info!("all connections drained"),
        Err(_) => tracing::warn!("drain timeout, forcing shutdown"),
    }

    tracing::info!("waiting for metrics service to shut down");
    let _ = metrics_handle.await;
    tracing::info!("metrics service shut down");

    if let Err(e) = &global
        .metrics_database
        .interact(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);"))
        .await
    {
        tracing::error!("failed to checkpoint metrics database: {}", e);
    };

    if let Err(e) = &global
        .core_database
        .interact(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);"))
        .await
    {
        tracing::error!("failed to checkpoint core database: {}", e);
    }

    tracing::info!("shutdown complete");

    Ok(())
}

fn print_logo() {
    // only shown on interactive terminals, so log collectors like docker never see it
    if !std::io::stdout().is_terminal() {
        return;
    }

    const RESO_VERSION: &str = env!("CARGO_PKG_VERSION");

    let pink = "\x1b[38;2;255;0;118m";
    let reset = "\x1b[0m";
    println!(
        r"{pink}
      ▄
   ▄█████▄
  █████▀▀  ██▄▄
  ████     █████
  ████     █████{reset}   ResoDNS v{RESO_VERSION}{pink}
  ███▀     ████▀
  ▀▀   ██▄▄▀▀
       █████▄▄
       ▀▀████▀▀{reset}
"
    );
}
