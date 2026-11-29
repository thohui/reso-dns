use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use arc_swap::ArcSwap;
use futures::StreamExt;
use tokio::sync::Mutex;

use crate::{
    database::{
        CoreDatabasePool,
        models::{
            Page,
            client::{self, Client},
        },
    },
    metrics::task::MINUTE_MS,
    reverse::{self, HostnameCheck},
    services::ServiceError,
    time::now_millis,
};

const MAX_DISPLAY_NAME_LEN: usize = 255;
const HOSTNAME_RECHECK_AFTER_MS: i64 = 30 * MINUTE_MS;
const HOSTNAME_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Max clients looked up per refresh.
const HOSTNAME_BATCH_SIZE: i64 = 128;
/// Max PTR lookups in flight at the same time.
const HOSTNAME_LOOKUP_CONCURRENCY: usize = 8;

/// Service for everything client related
pub struct ClientService {
    names: ArcSwap<HashMap<String, String>>,
    /// Lock for serializing reloads.
    reload_lock: Mutex<()>,
    connection: Arc<CoreDatabasePool>,
}

impl ClientService {
    pub async fn initialize(connection: Arc<CoreDatabasePool>) -> anyhow::Result<Self> {
        let names = client::all_names(&connection).await?;
        Ok(Self {
            names: ArcSwap::from_pointee(names),
            reload_lock: Mutex::new(()),
            connection,
        })
    }

    pub async fn list(&self, limit: i64, offset: i64, search: Option<String>) -> Result<Page<Client>, ServiceError> {
        let search = search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(client::list(&self.connection, limit, offset, search).await?)
    }

    pub fn names(&self) -> Arc<HashMap<String, String>> {
        self.names.load_full()
    }

    pub async fn record_seen(&self, seen: Vec<(String, i64)>) -> Result<(), ServiceError> {
        client::batch_upsert(&self.connection, seen).await?;
        Ok(())
    }

    /// empty string or `None` clears the name.
    pub async fn set_display_name(&self, ip: String, display_name: Option<String>) -> Result<(), ServiceError> {
        let display_name = display_name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        if let Some(name) = &display_name {
            if name.chars().count() > MAX_DISPLAY_NAME_LEN {
                return Err(ServiceError::BadRequest("Display name is too long".into()));
            }
            if name.chars().any(char::is_control) {
                return Err(ServiceError::BadRequest(
                    "Display name must not contain control characters".into(),
                ));
            }
        }

        if !client::set_display_name(&self.connection, ip, display_name).await? {
            return Err(ServiceError::NotFound("Client not found".into()));
        }
        self.reload().await;
        Ok(())
    }

    pub async fn refresh_hostnames(&self, servers: &[SocketAddr]) -> Result<Vec<(String, String)>, ServiceError> {
        if servers.is_empty() {
            return Ok(vec![]);
        }

        let now = now_millis();
        let checked_before_ms = now - HOSTNAME_RECHECK_AFTER_MS;

        let due = client::due_for_hostname_check(&self.connection, checked_before_ms, HOSTNAME_BATCH_SIZE).await?;
        if due.is_empty() {
            tracing::debug!("no hostnames are due for lookup, skipping");
            return Ok(vec![]);
        }

        let checks: Vec<(String, HostnameCheck)> = futures::stream::iter(due)
            .map(|ip| async move {
                let check = match ip.parse() {
                    Ok(addr) if reverse::is_private_ip(addr) => {
                        reverse::lookup_ptr(servers, addr, HOSTNAME_LOOKUP_TIMEOUT).await
                    }
                    _ => HostnameCheck::Skipped,
                };
                (ip, check)
            })
            .buffer_unordered(HOSTNAME_LOOKUP_CONCURRENCY)
            .collect()
            .await;

        let found = checks
            .iter()
            .filter(|(_, c)| matches!(c, HostnameCheck::Found(_)))
            .count();

        let total = checks.len();

        let changed = client::batch_set_hostnames(&self.connection, checks, now).await?;

        tracing::debug!("resolved {found}/{total} client hostnames, {} changed", changed.len());

        if changed.is_empty() {
            return Ok(vec![]);
        }
        self.reload().await;

        // display_name wins over hostname, clients left without a name drop out
        let names = self.names();
        Ok(changed
            .into_iter()
            .filter_map(|ip| names.get(&ip).map(|name| (ip, name.clone())))
            .collect())
    }

    pub async fn reset_hostname_checks(&self, clear_hostnames: bool) -> Result<usize, ServiceError> {
        let reset = client::reset_hostname_checks(&self.connection, clear_hostnames).await?;
        if clear_hostnames {
            self.reload().await;
        }
        Ok(reset)
    }

    pub async fn prune(&self, cutoff_ms: i64) -> Result<usize, ServiceError> {
        let deleted = client::delete_before(&self.connection, cutoff_ms).await?;
        if deleted > 0 {
            self.reload().await;
        }
        Ok(deleted)
    }

    async fn reload(&self) {
        let _guard = self.reload_lock.lock().await;
        match client::all_names(&self.connection).await {
            Ok(names) => self.names.store(Arc::new(names)),
            Err(e) => tracing::warn!("failed to reload client names: {e:?}"),
        }
    }
}
