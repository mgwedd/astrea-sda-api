use crate::cache::TieredCache;
use crate::config::{supabase_pair, ServerConfig};
use crate::error::AppError;
use crate::models::{CreateSatelliteDto, Satellite, Tle, UpdateSatelliteDto};
use crate::pagination::{
    CheckpointCursor, IdentifiableCheckpoint, PaginatedResponse, PaginationMeta, PaginationQuery,
};
use crate::repository::data_provider::{
    DataProvider, MemoryDataProvider, PostgresDataProvider, SupabaseDataProvider,
};
use crate::repository::element_set::{
    validate_name, ElementSet, NamedElementSet, Provenance, UpsertOutcome,
};
use crate::services::compute::AstreaComputeEngine;
use moka::future::Cache;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Provenance of element sets written through the REST API.
pub const API_SOURCE: &str = "api";

/// Longest time a process may serve satellites that another process has changed. Its own writes
/// are visible at once.
pub const CATALOGUE_TTL: Duration = Duration::from_secs(10);

/// Upper bound on satellites cached one by one.
const SATELLITE_CACHE_CAPACITY: u64 = 10_000;

/// Decoded satellites, cached in this process only.
///
/// Keys carry the number of writes this process has made. A read that started before a write
/// therefore fills an entry that no later read looks at, and cannot bring old data back.
#[derive(Clone)]
struct CatalogueCache {
    writes: Arc<AtomicU64>,
    all: Cache<u64, Arc<[Satellite]>>,
    by_id: Cache<(u64, Uuid), Satellite>,
}

impl CatalogueCache {
    fn new() -> Self {
        Self {
            writes: Arc::default(),
            all: Cache::builder()
                .max_capacity(1)
                .time_to_live(CATALOGUE_TTL)
                .build(),
            by_id: Cache::builder()
                .max_capacity(SATELLITE_CACHE_CAPACITY)
                .time_to_live(CATALOGUE_TTL)
                .build(),
        }
    }

    fn version(&self) -> u64 {
        self.writes.load(Ordering::SeqCst)
    }

    /// Call after a write has been committed.
    fn written(&self) {
        self.writes.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct SatelliteRepository {
    pub provider: Arc<dyn DataProvider>,
    /// Results computed from satellites, shared between processes. Not satellites themselves.
    pub cache: TieredCache,
    pub compute: AstreaComputeEngine,
    catalogue: CatalogueCache,
}

impl SatelliteRepository {
    /// Storage chosen by the environment: Supabase, else PostgreSQL, else (development only)
    /// memory. A configured backend that cannot be reached is an error, never a silent switch
    /// to an empty in-memory catalogue.
    pub async fn connect(config: &ServerConfig) -> Result<Self, String> {
        let cache = TieredCache::new(config.redis_url.as_deref(), Duration::from_secs(300)).await;
        let set = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());

        let provider: Arc<dyn DataProvider> = if let Some((url, key)) = supabase_pair(set)? {
            // Row-level security lets the anon key read only; writes need the service role.
            let key = set("SUPABASE_SERVICE_ROLE_KEY").unwrap_or_else(|| {
                tracing::warn!(
                    "SUPABASE_SERVICE_ROLE_KEY is not set: the shipped row-level security \
                     policies refuse every write made with SUPABASE_ANON_KEY"
                );
                key
            });
            Arc::new(SupabaseDataProvider::new(url, key))
        } else if let Some(url) = set("POSTGRES_URI").or_else(|| set("DATABASE_URL")) {
            let pg = PostgresDataProvider::connect(&url)
                .await
                .map_err(|e| format!("PostgreSQL storage is configured but unusable: {e}"))?;
            Arc::new(pg)
        } else if config.environment.is_production() {
            return Err(
                    "no durable storage configured: set POSTGRES_URI (or DATABASE_URL), or \
                     SUPABASE_URL and SUPABASE_ANON_KEY. In-memory storage needs ASTREA_ENV=development"
                        .to_string(),
                );
        } else {
            tracing::warn!("ASTREA_ENV=development: using in-memory storage; data is lost on exit");
            Arc::new(MemoryDataProvider::new())
        };

        Ok(Self {
            provider,
            cache,
            compute: Self::compute_engine(config),
            catalogue: CatalogueCache::new(),
        })
    }

    /// Test and tooling entry point: `connect` with the process environment. Panics on a
    /// configuration error, which the server binary reports and exits on instead.
    pub async fn new(redis_url: Option<&str>) -> Self {
        let mut config = ServerConfig::from_env().expect("invalid server configuration");
        if redis_url.is_some() {
            config.redis_url = redis_url.map(String::from);
        }
        Self::connect(&config).await.expect("storage unavailable")
    }

    /// The engine's own Redis pool is only used by `execute_compute`; views cache via `TieredCache`.
    fn compute_engine(config: &ServerConfig) -> AstreaComputeEngine {
        AstreaComputeEngine::new(&ServerConfig {
            redis_url: None,
            ..config.clone()
        })
    }

    pub fn with_provider(provider: Arc<dyn DataProvider>, cache: TieredCache) -> Self {
        Self {
            provider,
            cache,
            compute: Self::compute_engine(
                &ServerConfig::from_env().expect("invalid server configuration"),
            ),
            catalogue: CatalogueCache::new(),
        }
    }

    pub async fn create_satellite(&self, dto: CreateSatelliteDto) -> Result<Satellite, AppError> {
        let name = validate_name(&dto.name).map_err(AppError::BadRequest)?;
        let elements =
            ElementSet::parse(&dto.line_one, &dto.line_two).map_err(AppError::BadRequest)?;
        let sat = self
            .provider
            .create_satellite(name, elements, &Provenance::now(API_SOURCE))
            .await?;
        self.catalogue.written();
        Ok(sat)
    }

    /// The whole catalogue in checkpoint order.
    pub async fn list_satellites(&self) -> Result<Arc<[Satellite]>, AppError> {
        self.catalogue
            .all
            .try_get_with(self.catalogue.version(), async {
                let mut all = self.provider.list_satellites().await?;
                all.sort_by_key(|s| (s.checkpoint_timestamp(), s.checkpoint_id()));
                Ok(all.into())
            })
            .await
            .map_err(|e: Arc<AppError>| e.as_ref().clone())
    }

    pub async fn list_satellites_paginated(
        &self,
        query: PaginationQuery,
    ) -> Result<PaginatedResponse<Satellite>, AppError> {
        let limit = query.limit(20, 100);
        let cursor_filter =
            match &query.cursor {
                Some(c) => Some(CheckpointCursor::decode(c).map_err(|e| {
                    AppError::BadRequest(format!("Invalid pagination cursor: {}", e))
                })?),
                None => None,
            };

        let all = self.list_satellites().await?;
        let start = cursor_filter.map_or(0, |cursor| {
            all.partition_point(|s| {
                (s.checkpoint_timestamp(), s.checkpoint_id())
                    <= (cursor.checkpoint_timestamp, cursor.last_id)
            })
        });
        let total_count = all.len();
        let has_more = total_count - start > limit;
        let page_data: Vec<Satellite> = all[start..].iter().take(limit).cloned().collect();

        let next_cursor = if has_more && !page_data.is_empty() {
            let last_item = page_data.last().unwrap();
            let checkpoint =
                CheckpointCursor::new(last_item.checkpoint_id(), last_item.checkpoint_timestamp());
            checkpoint.encode().ok()
        } else {
            None
        };

        Ok(PaginatedResponse {
            data: page_data,
            pagination: PaginationMeta {
                next_cursor,
                has_more,
                limit,
                total_count,
            },
        })
    }

    pub async fn get_satellite_by_id(&self, id: Uuid) -> Result<Satellite, AppError> {
        self.catalogue
            .by_id
            .try_get_with(
                (self.catalogue.version(), id),
                self.provider.get_satellite(id),
            )
            .await
            .map_err(|e: Arc<AppError>| e.as_ref().clone())
    }

    pub async fn update_satellite_by_id(
        &self,
        id: Uuid,
        dto: UpdateSatelliteDto,
    ) -> Result<Satellite, AppError> {
        let updated = self
            .provider
            .update_satellite(id, dto, &Provenance::now(API_SOURCE))
            .await?;
        self.catalogue.written();
        Ok(updated)
    }

    pub async fn delete_satellite_by_id(&self, id: Uuid) -> Result<Satellite, AppError> {
        let sat = self.provider.get_satellite(id).await?;
        self.provider.delete_satellite(id).await?;
        self.catalogue.written();
        Ok(sat)
    }

    pub async fn list_tle_history(&self, satellite_id: Uuid) -> Result<Vec<Tle>, AppError> {
        self.provider.list_tle_history(satellite_id).await
    }

    /// Adds a past element set to an object's history without changing its current one.
    pub async fn add_tle_history(&self, satellite_id: Uuid, tle: Tle) -> Result<(), AppError> {
        let elements =
            ElementSet::parse(&tle.line_one, &tle.line_two).map_err(AppError::BadRequest)?;
        let satellite = self.provider.get_satellite(satellite_id).await?;
        if elements.norad_cat_id != satellite.norad_cat_id {
            return Err(AppError::BadRequest(format!(
                "Element set is for catalogue number {}, but this satellite is {}",
                elements.norad_cat_id, satellite.norad_cat_id
            )));
        }
        self.provider
            .add_tle_history(satellite_id, elements, &Provenance::now(API_SOURCE))
            .await
    }

    pub async fn batch_upsert_satellites(
        &self,
        records: Vec<NamedElementSet>,
        provenance: &Provenance,
        chunk_size: usize,
    ) -> Result<UpsertOutcome, AppError> {
        let mut total = UpsertOutcome::default();
        let batch_size = if chunk_size == 0 { 500 } else { chunk_size };
        for chunk in records.chunks(batch_size) {
            let outcome = self
                .provider
                .batch_upsert_satellites(chunk.to_vec(), provenance)
                .await?;
            if outcome.changed() > 0 {
                self.catalogue.written();
            }
            total.merge(outcome);
        }
        Ok(total)
    }

    /// When `group` was last synchronised by any process.
    pub async fn get_pipeline_last_sync(
        &self,
        group: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, AppError> {
        self.provider.get_pipeline_sync_time(group).await
    }

    pub async fn record_pipeline_sync(&self, group: &str, count: usize) -> Result<(), AppError> {
        self.provider.record_pipeline_sync_time(group, count).await
    }
}
