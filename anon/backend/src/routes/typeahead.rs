use axum::{
    Json,
    extract::{Query, State},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use utoipa::ToSchema;

use crate::libs::{db::AppState, error::ApiError};

const CACHE_TTL: Duration = Duration::from_secs(60);
const DEFAULT_LIMIT: i64 = 10;
const MAX_LIMIT: i64 = 50;

// ── Request / Response types ────────────────────────────────────────

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
pub struct TypeaheadQuery {
    /// Search prefix (min 1 char)
    pub q: String,
    /// Scope: "companies", "tags", or "all" (default "all")
    pub scope: Option<String>,
    /// Max results (default 10, max 50)
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema, Clone)]
pub struct TypeaheadItem {
    pub value: String,
    pub kind: String, // "company" | "tag"
    pub slug: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TypeaheadResponse {
    pub results: Vec<TypeaheadItem>,
}

// ── In-memory cache ─────────────────────────────────────────────────

struct CacheEntry {
    items: Vec<TypeaheadItem>,
    created_at: Instant,
}

static CACHE: LazyLock<Mutex<HashMap<String, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache_key(q: &str, scope: &str, limit: i64) -> String {
    format!("{}:{}:{}", scope, limit, q.to_lowercase())
}

fn get_cached(key: &str) -> Option<Vec<TypeaheadItem>> {
    let cache = CACHE.lock().ok()?;
    let entry = cache.get(key)?;
    if entry.created_at.elapsed() < CACHE_TTL {
        Some(entry.items.clone())
    } else {
        None
    }
}

fn set_cached(key: String, items: Vec<TypeaheadItem>) {
    if let Ok(mut cache) = CACHE.lock() {
        // Evict stale entries periodically (keep cache bounded)
        if cache.len() > 1000 {
            cache.retain(|_, v| v.created_at.elapsed() < CACHE_TTL);
        }
        cache.insert(
            key,
            CacheEntry {
                items,
                created_at: Instant::now(),
            },
        );
    }
}

// ── Handler ─────────────────────────────────────────────────────────

#[utoipa::path(
    get,
    path = "/typeahead",
    tag = "typeahead",
    params(TypeaheadQuery),
    responses(
        (status = 200, description = "Typeahead suggestions", body = TypeaheadResponse),
        (status = 400, description = "Bad request", body = crate::libs::error::ErrorBody),
        (status = 500, description = "Internal error", body = crate::libs::error::ErrorBody)
    )
)]
pub async fn typeahead(
    State(AppState { pool }): State<AppState>,
    Query(q): Query<TypeaheadQuery>,
) -> Result<Json<TypeaheadResponse>, ApiError> {
    let query_str = q.q.trim();
    if query_str.is_empty() {
        return Err(ApiError::BadRequest("q parameter must not be empty"));
    }

    let scope = q.scope.as_deref().unwrap_or("all");
    if !matches!(scope, "companies" | "tags" | "all") {
        return Err(ApiError::BadRequest(
            "scope must be one of: companies, tags, all",
        ));
    }

    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT).max(1);

    // Check cache
    let key = cache_key(query_str, scope, limit);
    if let Some(cached) = get_cached(&key) {
        return Ok(Json(TypeaheadResponse { results: cached }));
    }

    let pattern = format!("{}%", query_str.to_lowercase());
    let mut results: Vec<TypeaheadItem> = Vec::new();

    if scope == "companies" || scope == "all" {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT company FROM reviews WHERE LOWER(company) LIKE $1 ORDER BY company LIMIT $2",
        )
        .bind(&pattern)
        .bind(limit)
        .fetch_all(&pool)
        .await
        .map_err(|e| {
            tracing::error!("typeahead companies query error: {:?}", e);
            ApiError::Internal("database error")
        })?;

        for (company,) in rows {
            let slug = company.to_lowercase().replace(' ', "-");
            results.push(TypeaheadItem {
                value: company,
                kind: "company".to_string(),
                slug,
            });
        }
    }

    if scope == "tags" || scope == "all" {
        let remaining = (limit - results.len() as i64).max(0);
        if remaining > 0 {
            let rows: Vec<(String,)> = sqlx::query_as(
                "SELECT DISTINCT tag FROM reviews WHERE tag IS NOT NULL AND LOWER(tag) LIKE $1 ORDER BY tag LIMIT $2",
            )
            .bind(&pattern)
            .bind(remaining)
            .fetch_all(&pool)
            .await
            .map_err(|e| {
                tracing::error!("typeahead tags query error: {:?}", e);
                ApiError::Internal("database error")
            })?;

            for (tag,) in rows {
                let slug = tag.to_lowercase().replace(' ', "-");
                results.push(TypeaheadItem {
                    value: tag,
                    kind: "tag".to_string(),
                    slug,
                });
            }
        }
    }

    // Cache the results
    set_cached(key, results.clone());

    Ok(Json(TypeaheadResponse { results }))
}
