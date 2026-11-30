use crate::{database::models::client::Client, global::SharedGlobal};
use axum::{
    Json, Router,
    extract::State,
    middleware,
    routing::{get, put},
};
use serde::Deserialize;

use super::{
    auth::{AllowedAuthMethods, auth_middleware},
    error::ApiError,
    extract::{ApiJson, ApiPath, ApiQuery},
    pagination::{PagedQuery, PagedResponse},
};

pub fn create_clients_router(global: SharedGlobal) -> Router<SharedGlobal> {
    Router::new()
        .route("/", get(list))
        .route("/{ip}", put(update))
        .layer(middleware::from_fn_with_state(
            (global, AllowedAuthMethods::Session | AllowedAuthMethods::ApiKey),
            auth_middleware,
        ))
}

pub async fn list(
    query: ApiQuery<PagedQuery>,
    global: State<SharedGlobal>,
) -> Result<Json<PagedResponse<Client>>, ApiError> {
    let top = query.top();
    let skip = query.skip();

    let db_top: i64 = top.try_into().map_err(|_| ApiError::bad_request())?;
    let db_skip: i64 = skip.try_into().map_err(|_| ApiError::bad_request())?;

    let page = global.clients.list(db_top, db_skip, query.search.clone()).await?;
    let total: Option<u64> = page
        .total
        .map(u64::try_from)
        .transpose()
        .map_err(|_| ApiError::server_error())?;

    Ok(Json(PagedResponse::new(page.items, total, top, skip)))
}

#[derive(Deserialize)]
pub struct UpdatePayload {
    /// empty string or `None` clears the name.
    #[serde(deserialize_with = "Option::deserialize")]
    display_name: Option<String>,
}

pub async fn update(
    global: State<SharedGlobal>,
    ApiPath(ip): ApiPath<String>,
    ApiJson(payload): ApiJson<UpdatePayload>,
) -> Result<(), ApiError> {
    global.clients.set_display_name(ip, payload.display_name).await?;
    Ok(())
}
