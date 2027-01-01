//! DataProvider Abstraction Layer
//!
//! Separates generic storage drivers from cloud-specific providers:
//! - **Generic Drivers**: `MemoryDataProvider` (dev/testing), `PostgresDataProvider` (`sqlx` / `tokio-postgres`)
//! - **Cloud Providers**: `SupabaseDataProvider` (`postgrest-rs` official SDK)

use crate::error::AppError;
use crate::models::{Satellite, Tle, UpdateSatelliteDto};
use crate::repository::element_set::{
    apply_elements, duplicate_object, new_satellite, plan_update, upsert_action, ElementSet,
    NamedElementSet, Provenance, UpsertAction, UpsertOutcome,
};
use axum::async_trait;
use chrono::{DateTime, Utc};
use sqlx::Row;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use uuid::Uuid;

/// Proof of holding a feed group's lock.
pub type GroupLock = Box<dyn std::any::Any + Send>;

#[async_trait]
pub trait DataProvider: Send + Sync {
    /// Stores a new object. Fails if its catalogue number is already present.
    async fn create_satellite(
        &self,
        name: String,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError>;
    async fn get_satellite(&self, id: Uuid) -> Result<Satellite, AppError>;
    async fn list_satellites(&self) -> Result<Vec<Satellite>, AppError>;
    /// Applies a PATCH under the rules of `plan_update`.
    async fn update_satellite(
        &self,
        id: Uuid,
        dto: UpdateSatelliteDto,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError>;
    async fn delete_satellite(&self, id: Uuid) -> Result<(), AppError>;
    /// Every stored element set of an object, oldest first, one per epoch.
    async fn list_tle_history(&self, satellite_id: Uuid) -> Result<Vec<Tle>, AppError>;
    async fn add_tle_history(
        &self,
        satellite_id: Uuid,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<(), AppError>;
    /// Upserts by catalogue number. An older element set never replaces a newer one.
    async fn batch_upsert_satellites(
        &self,
        records: Vec<NamedElementSet>,
        provenance: &Provenance,
    ) -> Result<UpsertOutcome, AppError>;
    async fn get_pipeline_sync_time(
        &self,
        _group: &str,
    ) -> Result<Option<chrono::DateTime<Utc>>, AppError> {
        Ok(None)
    }
    async fn record_pipeline_sync_time(
        &self,
        _group: &str,
        _synced_count: usize,
    ) -> Result<(), AppError> {
        Ok(())
    }
    /// Takes the right to synchronise a feed group, held until the guard is dropped, or `None`
    /// while another process holds it. Storage without a shared lock always grants it.
    async fn lock_group(&self, _group: &str) -> Result<Option<GroupLock>, AppError> {
        Ok(Some(Box::new(())))
    }
    /// Cheapest round trip that proves the backing store answers; drives `GET /ready`.
    /// The default suits storage that lives in this process.
    async fn ping(&self) -> Result<(), AppError> {
        Ok(())
    }
}

#[derive(Default)]
struct MemoryCatalogue {
    satellites: HashMap<Uuid, Satellite>,
    by_norad: HashMap<u32, Uuid>,
    tle_history: HashMap<Uuid, BTreeMap<DateTime<Utc>, Tle>>,
}

impl MemoryCatalogue {
    /// Stores a record and, like the Postgres trigger, its element set in the history.
    fn put(&mut self, satellite: Satellite) {
        self.by_norad.insert(satellite.norad_cat_id, satellite.id);
        self.tle_history
            .entry(satellite.id)
            .or_default()
            .insert(satellite.tle_epoch, satellite.tle.clone());
        self.satellites.insert(satellite.id, satellite);
    }
}

/// In-memory DataProvider fallback for offline testing and fast development.
pub struct MemoryDataProvider {
    /// One lock for records, index and history, so each write is atomic.
    catalogue: RwLock<MemoryCatalogue>,
    sync_history: Arc<RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
}

impl MemoryDataProvider {
    pub fn new() -> Self {
        Self {
            catalogue: RwLock::new(MemoryCatalogue::default()),
            sync_history: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for MemoryDataProvider {
    fn default() -> Self {
        Self::new()
    }
}

fn internal(e: impl std::fmt::Display) -> AppError {
    AppError::InternalServerError(e.to_string())
}

/// Longest wait for a database connection. An outage is reported after this, not after a minute.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);
/// The database cancels any statement of the service that runs longer.
const STATEMENT_TIMEOUT: &str = "SET statement_timeout = '15s'";

/// A connection pool with the limits every use of the database shares.
pub(crate) async fn connect_pool(
    url: &str,
    max_connections: u32,
) -> Result<sqlx::PgPool, sqlx::Error> {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::Executor::execute(conn, STATEMENT_TIMEOUT).await?;
                Ok(())
            })
        })
        .connect(url)
        .await
}

/// A database that cannot be reached or is overloaded is a 503: the same request can succeed
/// later. Everything else is a fault of this service.
fn database(e: sqlx::Error) -> AppError {
    let unavailable = match &e {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_) => true,
        // 08 connection, 53 resources, 57 operator intervention (shutdown, statement timeout),
        // 40 serialisation failure or deadlock.
        sqlx::Error::Database(db) => db.code().is_some_and(|c| {
            ["08", "40", "53", "57"]
                .iter()
                .any(|class| c.starts_with(class))
        }),
        _ => false,
    };
    if unavailable {
        tracing::error!("PostgreSQL is unavailable: {e}");
        AppError::ServiceUnavailable("Storage is temporarily unavailable".into())
    } else {
        internal(e)
    }
}

#[async_trait]
impl DataProvider for MemoryDataProvider {
    async fn create_satellite(
        &self,
        name: String,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError> {
        let mut catalogue = self.catalogue.write().map_err(internal)?;
        if catalogue.by_norad.contains_key(&elements.norad_cat_id) {
            return Err(duplicate_object(elements.norad_cat_id));
        }
        let satellite = new_satellite(name, elements, provenance);
        catalogue.put(satellite.clone());
        Ok(satellite)
    }

    async fn get_satellite(&self, id: Uuid) -> Result<Satellite, AppError> {
        let catalogue = self.catalogue.read().map_err(internal)?;
        catalogue
            .satellites
            .get(&id)
            .cloned()
            .ok_or(AppError::NotFound)
    }

    async fn list_satellites(&self) -> Result<Vec<Satellite>, AppError> {
        let catalogue = self.catalogue.read().map_err(internal)?;
        Ok(catalogue.satellites.values().cloned().collect())
    }

    async fn update_satellite(
        &self,
        id: Uuid,
        dto: UpdateSatelliteDto,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError> {
        let mut catalogue = self.catalogue.write().map_err(internal)?;
        let current = catalogue.satellites.get(&id).ok_or(AppError::NotFound)?;
        match plan_update(current, dto, provenance)? {
            Some(updated) => {
                catalogue.put(updated.clone());
                Ok(updated)
            }
            None => Ok(current.clone()),
        }
    }

    async fn delete_satellite(&self, id: Uuid) -> Result<(), AppError> {
        let mut catalogue = self.catalogue.write().map_err(internal)?;
        let removed = catalogue.satellites.remove(&id).ok_or(AppError::NotFound)?;
        catalogue.by_norad.remove(&removed.norad_cat_id);
        catalogue.tle_history.remove(&id);
        Ok(())
    }

    async fn list_tle_history(&self, satellite_id: Uuid) -> Result<Vec<Tle>, AppError> {
        let catalogue = self.catalogue.read().map_err(internal)?;
        catalogue
            .tle_history
            .get(&satellite_id)
            .map(|sets| sets.values().cloned().collect())
            .ok_or(AppError::NotFound)
    }

    async fn add_tle_history(
        &self,
        satellite_id: Uuid,
        elements: ElementSet,
        _provenance: &Provenance,
    ) -> Result<(), AppError> {
        let mut catalogue = self.catalogue.write().map_err(internal)?;
        catalogue
            .tle_history
            .get_mut(&satellite_id)
            .ok_or(AppError::NotFound)?
            .insert(elements.epoch, elements.tle);
        Ok(())
    }

    async fn batch_upsert_satellites(
        &self,
        records: Vec<NamedElementSet>,
        provenance: &Provenance,
    ) -> Result<UpsertOutcome, AppError> {
        let mut catalogue = self.catalogue.write().map_err(internal)?;
        let mut outcome = UpsertOutcome::default();
        for record in records {
            let current = catalogue
                .by_norad
                .get(&record.elements.norad_cat_id)
                .and_then(|id| catalogue.satellites.get(id))
                .cloned();
            let changed = match current {
                None => {
                    outcome.inserted += 1;
                    new_satellite(record.name_or_default(), record.elements, provenance)
                }
                Some(current) => match upsert_action(&current, &record) {
                    UpsertAction::Update => {
                        outcome.updated += 1;
                        apply_elements(&current, record.name, record.elements, provenance)
                    }
                    UpsertAction::Unchanged => {
                        outcome.unchanged += 1;
                        continue;
                    }
                    UpsertAction::Stale => {
                        outcome.stale += 1;
                        catalogue
                            .tle_history
                            .entry(current.id)
                            .or_default()
                            .insert(record.elements.epoch, record.elements.tle);
                        continue;
                    }
                },
            };
            outcome.changed_ids.push(changed.id);
            catalogue.put(changed);
        }
        Ok(outcome)
    }

    async fn get_pipeline_sync_time(
        &self,
        group: &str,
    ) -> Result<Option<chrono::DateTime<Utc>>, AppError> {
        let history = self
            .sync_history
            .read()
            .map_err(|e| AppError::InternalServerError(e.to_string()))?;
        Ok(history.get(group).copied())
    }

    async fn record_pipeline_sync_time(
        &self,
        group: &str,
        _synced_count: usize,
    ) -> Result<(), AppError> {
        let mut history = self
            .sync_history
            .write()
            .map_err(|e| AppError::InternalServerError(e.to_string()))?;
        history.insert(group.to_string(), Utc::now());
        Ok(())
    }
}

/// Native PostgreSQL DataProvider utilizing SQLx connection pool and Row-Level Security (RLS).
pub struct PostgresDataProvider {
    pool: sqlx::PgPool,
}

pub type SupabasePostgresDataProvider = PostgresDataProvider;

impl PostgresDataProvider {
    pub async fn connect(db_url: &str) -> Result<Self, AppError> {
        let failed = |what: &str, e: &dyn std::fmt::Display| {
            AppError::InternalServerError(format!("Database {what} failed: {e}"))
        };
        let pool = connect_pool(db_url, 10)
            .await
            .map_err(|e| failed("connection", &e))?;

        // `migrations/` is the only definition of the schema; without it the service cannot run.
        // A migration may take longer than any statement of the service, so it gets a connection
        // of its own without the time limit.
        let mut conn = pool
            .acquire()
            .await
            .map_err(|e| failed("connection", &e))?
            .detach();
        sqlx::Executor::execute(&mut conn, "SET statement_timeout = 0")
            .await
            .map_err(|e| failed("connection", &e))?;
        sqlx::migrate!("./migrations")
            .run(&mut conn)
            .await
            .map_err(|e| failed("migration", &e))?;

        Ok(Self { pool })
    }

    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

const SATELLITE_COLUMNS: &str = "id, norad_cat_id, name, line_one, line_two, tle_epoch, \
     tle_source, tle_fetched_at, created_date, last_modified_date";

/// Upserts one row per array element. The database orders element sets itself, so concurrent
/// writers cannot interleave: a row is returned only if the statement inserted or changed it.
/// `$10` lists the objects whose feed gave no name; those keep the stored one.
const UPSERT_SQL: &str = "INSERT INTO satellites AS s \
     (id, norad_cat_id, name, line_one, line_two, tle_epoch, tle_source, tle_fetched_at, \
      created_date, last_modified_date) \
     SELECT i.id, i.norad, i.name, i.line_one, i.line_two, i.epoch, $7, $8, $9, $9 \
     FROM unnest($1::uuid[], $2::int[], $3::text[], $4::text[], $5::text[], $6::timestamptz[]) \
      AS i(id, norad, name, line_one, line_two, epoch) \
     ORDER BY i.norad \
     ON CONFLICT (norad_cat_id) DO UPDATE SET \
      name = CASE WHEN s.norad_cat_id = ANY($10) THEN s.name ELSE EXCLUDED.name END, \
      line_one = EXCLUDED.line_one, line_two = EXCLUDED.line_two, \
      tle_epoch = EXCLUDED.tle_epoch, tle_source = EXCLUDED.tle_source, \
      tle_fetched_at = EXCLUDED.tle_fetched_at, last_modified_date = EXCLUDED.last_modified_date \
     WHERE EXCLUDED.tle_epoch > s.tle_epoch \
      OR (EXCLUDED.tle_epoch = s.tle_epoch \
          AND ((EXCLUDED.line_one, EXCLUDED.line_two) \
                IS DISTINCT FROM (s.line_one, s.line_two) \
               OR (EXCLUDED.name <> s.name AND s.norad_cat_id <> ALL($10)))) \
     RETURNING s.id, s.norad_cat_id, (xmax = 0) AS inserted";

/// One history row per array element.
const HISTORY_SQL: &str = "INSERT INTO tle_history \
     (satellite_id, line_one, line_two, epoch, source, fetched_at) \
     SELECT i.id, i.line_one, i.line_two, i.epoch, $5, $6 \
     FROM unnest($1::uuid[], $2::text[], $3::text[], $4::timestamptz[]) \
      AS i(id, line_one, line_two, epoch) \
     ON CONFLICT (satellite_id, epoch) DO UPDATE SET \
      line_one = EXCLUDED.line_one, line_two = EXCLUDED.line_two, \
      source = EXCLUDED.source, fetched_at = EXCLUDED.fetched_at \
     WHERE (tle_history.line_one, tle_history.line_two) \
      IS DISTINCT FROM (EXCLUDED.line_one, EXCLUDED.line_two)";

fn satellite_from_row(r: &sqlx::postgres::PgRow) -> Result<Satellite, AppError> {
    let norad: i32 = r.try_get("norad_cat_id").map_err(internal)?;
    Ok(Satellite {
        id: r.try_get("id").map_err(internal)?,
        norad_cat_id: u32::try_from(norad).map_err(internal)?,
        name: r.try_get("name").map_err(internal)?,
        tle: Tle {
            line_one: r.try_get("line_one").map_err(internal)?,
            line_two: r.try_get("line_two").map_err(internal)?,
        },
        tle_epoch: r.try_get("tle_epoch").map_err(internal)?,
        tle_source: r.try_get("tle_source").map_err(internal)?,
        tle_fetched_at: r.try_get("tle_fetched_at").map_err(internal)?,
        created_date: r.try_get("created_date").map_err(internal)?,
        last_modified_date: r.try_get("last_modified_date").map_err(internal)?,
    })
}

fn norad_column(norad_cat_id: u32) -> Result<i32, AppError> {
    i32::try_from(norad_cat_id).map_err(internal)
}

async fn insert_history<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    rows: &[(Uuid, &ElementSet)],
    provenance: &Provenance,
) -> Result<(), sqlx::Error> {
    let column = |f: fn(&Tle) -> &String| -> Vec<&str> {
        rows.iter().map(|(_, e)| f(&e.tle).as_str()).collect()
    };
    sqlx::query(HISTORY_SQL)
        .bind(rows.iter().map(|(id, _)| *id).collect::<Vec<_>>())
        .bind(column(|t| &t.line_one))
        .bind(column(|t| &t.line_two))
        .bind(rows.iter().map(|(_, e)| e.epoch).collect::<Vec<_>>())
        .bind(&provenance.source)
        .bind(provenance.fetched_at)
        .execute(executor)
        .await?;
    Ok(())
}

/// Upserts records of distinct objects and adds what happened to `outcome`.
async fn upsert_distinct(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    records: &[NamedElementSet],
    provenance: &Provenance,
    outcome: &mut UpsertOutcome,
) -> Result<(), AppError> {
    let elements = || records.iter().map(|r| &r.elements);
    let norads = elements()
        .map(|e| norad_column(e.norad_cat_id))
        .collect::<Result<Vec<_>, _>>()?;
    let unnamed: Vec<i32> = records
        .iter()
        .zip(&norads)
        .filter(|(r, _)| r.name.is_none())
        .map(|(_, norad)| *norad)
        .collect();
    let changed = sqlx::query(UPSERT_SQL)
        .bind(records.iter().map(|_| Uuid::new_v4()).collect::<Vec<_>>())
        .bind(&norads)
        .bind(
            records
                .iter()
                .map(NamedElementSet::name_or_default)
                .collect::<Vec<_>>(),
        )
        .bind(
            elements()
                .map(|e| e.tle.line_one.as_str())
                .collect::<Vec<_>>(),
        )
        .bind(
            elements()
                .map(|e| e.tle.line_two.as_str())
                .collect::<Vec<_>>(),
        )
        .bind(elements().map(|e| e.epoch).collect::<Vec<_>>())
        .bind(&provenance.source)
        .bind(provenance.fetched_at)
        .bind(Utc::now())
        .bind(unnamed)
        .fetch_all(&mut **tx)
        .await
        .map_err(database)?;

    let mut changed_norads = HashSet::new();
    for row in &changed {
        if row.try_get("inserted").map_err(internal)? {
            outcome.inserted += 1;
        } else {
            outcome.updated += 1;
        }
        outcome
            .changed_ids
            .push(row.try_get("id").map_err(internal)?);
        changed_norads.insert(row.try_get::<i32, _>("norad_cat_id").map_err(internal)?);
    }
    let rest: HashMap<i32, &ElementSet> = norads
        .iter()
        .copied()
        .zip(elements())
        .filter(|(norad, _)| !changed_norads.contains(norad))
        .collect();
    if rest.is_empty() {
        return Ok(());
    }

    // Not changed: the upsert locked the conflicting rows, so they still exist.
    let current = sqlx::query(
        "SELECT id, norad_cat_id, tle_epoch FROM satellites WHERE norad_cat_id = ANY($1)",
    )
    .bind(rest.keys().copied().collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await
    .map_err(database)?;
    let mut stale = Vec::new();
    for row in &current {
        let norad: i32 = row.try_get("norad_cat_id").map_err(internal)?;
        let epoch: DateTime<Utc> = row.try_get("tle_epoch").map_err(internal)?;
        if let Some(elements) = rest.get(&norad).filter(|e| e.epoch < epoch) {
            stale.push((row.try_get("id").map_err(internal)?, *elements));
        }
    }
    outcome.stale += stale.len();
    outcome.unchanged += current.len() - stale.len();
    if !stale.is_empty() {
        insert_history(&mut **tx, &stale, provenance)
            .await
            .map_err(database)?;
    }
    Ok(())
}

// A trigger (see migrations/) records every current element set in `tle_history` within the same
// statement, so creating and updating a satellite are single atomic writes.
#[async_trait]
impl DataProvider for PostgresDataProvider {
    async fn ping(&self) -> Result<(), AppError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(database)
    }

    async fn create_satellite(
        &self,
        name: String,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError> {
        let satellite = new_satellite(name, elements, provenance);
        let inserted = sqlx::query(&format!(
            "INSERT INTO satellites ({SATELLITE_COLUMNS}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (norad_cat_id) DO NOTHING RETURNING {SATELLITE_COLUMNS}"
        ))
        .bind(satellite.id)
        .bind(norad_column(satellite.norad_cat_id)?)
        .bind(&satellite.name)
        .bind(&satellite.tle.line_one)
        .bind(&satellite.tle.line_two)
        .bind(satellite.tle_epoch)
        .bind(&satellite.tle_source)
        .bind(satellite.tle_fetched_at)
        .bind(satellite.created_date)
        .bind(satellite.last_modified_date)
        .fetch_optional(&self.pool)
        .await
        .map_err(database)?;

        match inserted {
            Some(row) => satellite_from_row(&row),
            None => Err(duplicate_object(satellite.norad_cat_id)),
        }
    }

    async fn get_satellite(&self, id: Uuid) -> Result<Satellite, AppError> {
        let row = sqlx::query(&format!(
            "SELECT {SATELLITE_COLUMNS} FROM satellites WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(database)?;
        satellite_from_row(&row.ok_or(AppError::NotFound)?)
    }

    async fn list_satellites(&self) -> Result<Vec<Satellite>, AppError> {
        let rows = sqlx::query(&format!("SELECT {SATELLITE_COLUMNS} FROM satellites"))
            .fetch_all(&self.pool)
            .await
            .map_err(database)?;
        rows.iter().map(satellite_from_row).collect()
    }

    async fn update_satellite(
        &self,
        id: Uuid,
        dto: UpdateSatelliteDto,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError> {
        let mut tx = self.pool.begin().await.map_err(database)?;
        let row = sqlx::query(&format!(
            "SELECT {SATELLITE_COLUMNS} FROM satellites WHERE id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(database)?;
        let current = satellite_from_row(&row.ok_or(AppError::NotFound)?)?;

        let Some(updated) = plan_update(&current, dto, provenance)? else {
            return Ok(current);
        };
        let row = sqlx::query(&format!(
            "UPDATE satellites SET name = $2, line_one = $3, line_two = $4, tle_epoch = $5, \
             tle_source = $6, tle_fetched_at = $7, last_modified_date = $8 \
             WHERE id = $1 RETURNING {SATELLITE_COLUMNS}"
        ))
        .bind(id)
        .bind(&updated.name)
        .bind(&updated.tle.line_one)
        .bind(&updated.tle.line_two)
        .bind(updated.tle_epoch)
        .bind(&updated.tle_source)
        .bind(updated.tle_fetched_at)
        .bind(updated.last_modified_date)
        .fetch_one(&mut *tx)
        .await
        .map_err(database)?;
        tx.commit().await.map_err(database)?;
        satellite_from_row(&row)
    }

    async fn delete_satellite(&self, id: Uuid) -> Result<(), AppError> {
        let res = sqlx::query("DELETE FROM satellites WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(database)?;

        if res.rows_affected() == 0 {
            Err(AppError::NotFound)
        } else {
            Ok(())
        }
    }

    async fn list_tle_history(&self, satellite_id: Uuid) -> Result<Vec<Tle>, AppError> {
        let rows = sqlx::query(
            "SELECT line_one, line_two FROM tle_history WHERE satellite_id = $1 ORDER BY epoch ASC",
        )
        .bind(satellite_id)
        .fetch_all(&self.pool)
        .await
        .map_err(database)?;

        // Every satellite has at least its current element set in the history.
        if rows.is_empty() {
            return Err(AppError::NotFound);
        }
        rows.iter()
            .map(|r| {
                Ok(Tle {
                    line_one: r.try_get("line_one").map_err(internal)?,
                    line_two: r.try_get("line_two").map_err(internal)?,
                })
            })
            .collect()
    }

    async fn add_tle_history(
        &self,
        satellite_id: Uuid,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<(), AppError> {
        insert_history(&self.pool, &[(satellite_id, &elements)], provenance)
            .await
            .map_err(database)
    }

    async fn batch_upsert_satellites(
        &self,
        mut records: Vec<NamedElementSet>,
        provenance: &Provenance,
    ) -> Result<UpsertOutcome, AppError> {
        // One lock order for all writers: concurrent batches wait for each other, not deadlock.
        // The sort is stable, so several sets of one object stay in the order delivered.
        records.sort_by_key(|r| r.elements.norad_cat_id);
        let mut tx = self.pool.begin().await.map_err(database)?;
        let mut outcome = UpsertOutcome::default();
        while !records.is_empty() {
            // A statement can touch a row once, so repeats of an object go to the next round.
            let mut previous = None;
            let (round, repeats): (Vec<_>, Vec<_>) =
                records.into_iter().partition(|r: &NamedElementSet| {
                    previous.replace(r.elements.norad_cat_id) != Some(r.elements.norad_cat_id)
                });
            upsert_distinct(&mut tx, &round, provenance, &mut outcome).await?;
            records = repeats;
        }
        tx.commit().await.map_err(database)?;
        Ok(outcome)
    }

    /// An advisory lock bound to a transaction, so that losing the guard or the connection in
    /// any way releases it.
    async fn lock_group(&self, group: &str) -> Result<Option<GroupLock>, AppError> {
        let mut tx = self.pool.begin().await.map_err(database)?;
        let locked: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtextextended('astrea:sync:' || $1, 0))",
        )
        .bind(group)
        .fetch_one(&mut *tx)
        .await
        .map_err(database)?;
        Ok(locked.then(|| Box::new(tx) as GroupLock))
    }

    async fn get_pipeline_sync_time(
        &self,
        group: &str,
    ) -> Result<Option<chrono::DateTime<Utc>>, AppError> {
        let row =
            sqlx::query("SELECT last_synced_at FROM pipeline_sync_history WHERE group_name = $1")
                .bind(group)
                .fetch_optional(&self.pool)
                .await
                .map_err(database)?;

        if let Some(r) = row {
            let dt: chrono::DateTime<Utc> = r
                .try_get("last_synced_at")
                .map_err(|e| AppError::InternalServerError(e.to_string()))?;
            Ok(Some(dt))
        } else {
            Ok(None)
        }
    }

    async fn record_pipeline_sync_time(
        &self,
        group: &str,
        synced_count: usize,
    ) -> Result<(), AppError> {
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO pipeline_sync_history (group_name, last_synced_at, synced_count) VALUES ($1, $2, $3)
             ON CONFLICT (group_name) DO UPDATE SET last_synced_at = EXCLUDED.last_synced_at, synced_count = EXCLUDED.synced_count"
        )
        .bind(group)
        .bind(now)
        .bind(synced_count as i32)
        .execute(&self.pool)
        .await
        .map_err(database)?;

        Ok(())
    }
}

/// Supabase Cloud DataProvider utilizing the official Supabase PostgREST client library (`postgrest`).
pub struct SupabaseDataProvider {
    client: postgrest::Postgrest,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct SupabaseSatelliteRow {
    id: Uuid,
    norad_cat_id: u32,
    name: String,
    line_one: String,
    line_two: String,
    tle_epoch: DateTime<Utc>,
    tle_source: String,
    tle_fetched_at: DateTime<Utc>,
    created_date: DateTime<Utc>,
    last_modified_date: DateTime<Utc>,
}

impl From<SupabaseSatelliteRow> for Satellite {
    fn from(r: SupabaseSatelliteRow) -> Self {
        Satellite {
            id: r.id,
            norad_cat_id: r.norad_cat_id,
            name: r.name,
            tle: Tle {
                line_one: r.line_one,
                line_two: r.line_two,
            },
            tle_epoch: r.tle_epoch,
            tle_source: r.tle_source,
            tle_fetched_at: r.tle_fetched_at,
            created_date: r.created_date,
            last_modified_date: r.last_modified_date,
        }
    }
}

impl From<&Satellite> for SupabaseSatelliteRow {
    fn from(s: &Satellite) -> Self {
        SupabaseSatelliteRow {
            id: s.id,
            norad_cat_id: s.norad_cat_id,
            name: s.name.clone(),
            line_one: s.tle.line_one.clone(),
            line_two: s.tle.line_two.clone(),
            tle_epoch: s.tle_epoch,
            tle_source: s.tle_source.clone(),
            tle_fetched_at: s.tle_fetched_at,
            created_date: s.created_date,
            last_modified_date: s.last_modified_date,
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct SupabaseTleRow {
    line_one: String,
    line_two: String,
    epoch: DateTime<Utc>,
}

const SUPABASE_PAGE_SIZE: usize = 1000;
/// Catalogue numbers per lookup, bounded by URL length.
const SUPABASE_LOOKUP_SIZE: usize = 200;

impl SupabaseDataProvider {
    pub fn new(supabase_url: String, apikey: String) -> Self {
        let endpoint = format!("{}/rest/v1", supabase_url.trim_end_matches('/'));
        let client = postgrest::Postgrest::new(endpoint)
            .insert_header("apikey", &apikey)
            .insert_header("Authorization", format!("Bearer {}", apikey));
        Self { client }
    }

    /// Runs a request and decodes the returned rows. Anything but a 2xx with rows is an error:
    /// an outage must never read as an empty catalogue or a missing satellite.
    async fn rows<T: serde::de::DeserializeOwned>(
        request: postgrest::Builder,
        action: &str,
    ) -> Result<Vec<T>, AppError> {
        let resp = request.execute().await.map_err(|e| {
            tracing::error!("Supabase {} failed: {}", action, e);
            AppError::ServiceUnavailable(format!("Supabase {action} failed: no response"))
        })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|e| {
            tracing::error!("Supabase {} failed: {}", action, e);
            AppError::ServiceUnavailable(format!("Supabase {action} failed: incomplete response"))
        })?;
        if !status.is_success() {
            tracing::error!("Supabase {} returned {}: {}", action, status, body);
            return Err(AppError::ServiceUnavailable(format!(
                "Supabase {action} failed with status {}",
                status.as_u16()
            )));
        }
        serde_json::from_str(&body).map_err(|e| {
            AppError::InternalServerError(format!("Invalid Supabase payload for {action}: {e}"))
        })
    }

    async fn find_by_norad(&self, norad_cat_ids: &[u32]) -> Result<Vec<Satellite>, AppError> {
        let rows: Vec<SupabaseSatelliteRow> = Self::rows(
            self.client
                .from("satellites")
                .select("*")
                .in_("norad_cat_id", norad_cat_ids.iter().map(u32::to_string)),
            "satellite lookup",
        )
        .await?;
        Ok(rows.into_iter().map(Satellite::from).collect())
    }

    /// Writes a changed record unless a newer element set was stored since it was read.
    async fn replace(&self, satellite: &Satellite) -> Result<Option<Satellite>, AppError> {
        let body =
            serde_json::to_string(&SupabaseSatelliteRow::from(satellite)).map_err(internal)?;
        let rows: Vec<SupabaseSatelliteRow> = Self::rows(
            self.client
                .from("satellites")
                .eq("id", satellite.id.to_string())
                .lte("tle_epoch", satellite.tle_epoch.to_rfc3339())
                .update(body),
            "satellite update",
        )
        .await?;
        Ok(rows.into_iter().next().map(Satellite::from))
    }
}

// As with Postgres, the history row is written by the database trigger in the same statement.
#[async_trait]
impl DataProvider for SupabaseDataProvider {
    async fn ping(&self) -> Result<(), AppError> {
        let request = self.client.from("satellites").select("id").limit(1);
        Self::rows::<serde_json::Value>(request, "ping")
            .await
            .map(|_| ())
    }

    async fn create_satellite(
        &self,
        name: String,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError> {
        if !self
            .find_by_norad(&[elements.norad_cat_id])
            .await?
            .is_empty()
        {
            return Err(duplicate_object(elements.norad_cat_id));
        }
        let satellite = new_satellite(name, elements, provenance);
        let body =
            serde_json::to_string(&SupabaseSatelliteRow::from(&satellite)).map_err(internal)?;
        let rows: Vec<SupabaseSatelliteRow> = Self::rows(
            self.client.from("satellites").insert(body),
            "satellite insert",
        )
        .await?;
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| internal("Supabase stored no satellite"))?;
        Ok(row.into())
    }

    async fn get_satellite(&self, id: Uuid) -> Result<Satellite, AppError> {
        let rows: Vec<SupabaseSatelliteRow> = Self::rows(
            self.client
                .from("satellites")
                .select("*")
                .eq("id", id.to_string()),
            "satellite lookup",
        )
        .await?;
        rows.into_iter()
            .next()
            .map(Satellite::from)
            .ok_or(AppError::NotFound)
    }

    async fn list_satellites(&self) -> Result<Vec<Satellite>, AppError> {
        // Keyset paging until a page comes back empty: the server may cap pages below the
        // requested size, so a short page does not mean the last one.
        let mut satellites: Vec<Satellite> = Vec::new();
        loop {
            let mut request = self
                .client
                .from("satellites")
                .select("*")
                .order("id.asc")
                .limit(SUPABASE_PAGE_SIZE);
            if let Some(last) = satellites.last() {
                request = request.gt("id", last.id.to_string());
            }
            let page: Vec<SupabaseSatelliteRow> = Self::rows(request, "satellite list").await?;
            if page.is_empty() {
                return Ok(satellites);
            }
            satellites.extend(page.into_iter().map(Satellite::from));
        }
    }

    async fn update_satellite(
        &self,
        id: Uuid,
        dto: UpdateSatelliteDto,
        provenance: &Provenance,
    ) -> Result<Satellite, AppError> {
        let current = self.get_satellite(id).await?;
        let Some(updated) = plan_update(&current, dto, provenance)? else {
            return Ok(current);
        };
        self.replace(&updated).await?.ok_or_else(|| {
            AppError::ServiceUnavailable(
                "Satellite was not updated: it changed concurrently or the write was denied"
                    .to_string(),
            )
        })
    }

    async fn delete_satellite(&self, id: Uuid) -> Result<(), AppError> {
        let deleted: Vec<SupabaseSatelliteRow> = Self::rows(
            self.client
                .from("satellites")
                .eq("id", id.to_string())
                .delete(),
            "satellite delete",
        )
        .await?;
        if deleted.is_empty() {
            Err(AppError::NotFound)
        } else {
            Ok(())
        }
    }

    async fn list_tle_history(&self, satellite_id: Uuid) -> Result<Vec<Tle>, AppError> {
        let mut history: Vec<SupabaseTleRow> = Vec::new();
        loop {
            let mut request = self
                .client
                .from("tle_history")
                .select("line_one,line_two,epoch")
                .eq("satellite_id", satellite_id.to_string())
                .order("epoch.asc")
                .limit(SUPABASE_PAGE_SIZE);
            if let Some(last) = history.last() {
                request = request.gt("epoch", last.epoch.to_rfc3339());
            }
            let page: Vec<SupabaseTleRow> = Self::rows(request, "TLE history list").await?;
            if page.is_empty() {
                break;
            }
            history.extend(page);
        }
        if history.is_empty() {
            return Err(AppError::NotFound);
        }
        Ok(history
            .into_iter()
            .map(|r| Tle {
                line_one: r.line_one,
                line_two: r.line_two,
            })
            .collect())
    }

    async fn add_tle_history(
        &self,
        satellite_id: Uuid,
        elements: ElementSet,
        provenance: &Provenance,
    ) -> Result<(), AppError> {
        let body = serde_json::json!({
            "satellite_id": satellite_id,
            "line_one": elements.tle.line_one,
            "line_two": elements.tle.line_two,
            "epoch": elements.epoch,
            "source": provenance.source,
            "fetched_at": provenance.fetched_at,
        });
        let _: Vec<serde_json::Value> = Self::rows(
            self.client
                .from("tle_history")
                .upsert(body.to_string())
                .on_conflict("satellite_id,epoch"),
            "TLE history insert",
        )
        .await?;
        Ok(())
    }

    async fn batch_upsert_satellites(
        &self,
        records: Vec<NamedElementSet>,
        provenance: &Provenance,
    ) -> Result<UpsertOutcome, AppError> {
        let ids: Vec<u32> = records.iter().map(|r| r.elements.norad_cat_id).collect();
        let mut known: HashMap<u32, Satellite> = HashMap::new();
        for chunk in ids.chunks(SUPABASE_LOOKUP_SIZE) {
            let found = self.find_by_norad(chunk).await?;
            known.extend(found.into_iter().map(|s| (s.norad_cat_id, s)));
        }
        let mut outcome = UpsertOutcome::default();
        let mut new_ids = Vec::new();

        for record in records {
            let norad = record.elements.norad_cat_id;
            let Some(current) = known.get(&norad) else {
                let satellite =
                    new_satellite(record.name_or_default(), record.elements, provenance);
                new_ids.push(norad);
                known.insert(norad, satellite);
                continue;
            };
            let pending_insert = new_ids.contains(&norad);
            match upsert_action(current, &record) {
                UpsertAction::Unchanged => outcome.unchanged += 1,
                // Not stored yet, so there is no row to attach history to; the newest set wins.
                UpsertAction::Stale if pending_insert => outcome.stale += 1,
                UpsertAction::Stale => {
                    self.add_tle_history(current.id, record.elements, provenance)
                        .await?;
                    outcome.stale += 1;
                }
                UpsertAction::Update => {
                    let updated = apply_elements(current, record.name, record.elements, provenance);
                    if pending_insert {
                        known.insert(norad, updated);
                    } else if let Some(stored) = self.replace(&updated).await? {
                        outcome.updated += 1;
                        outcome.changed_ids.push(stored.id);
                        known.insert(norad, stored);
                    } else {
                        // Zero rows: superseded by a concurrent writer, or hidden by RLS.
                        match self.find_by_norad(&[norad]).await?.first() {
                            Some(s) if s.tle_epoch > updated.tle_epoch => outcome.stale += 1,
                            _ => {
                                return Err(AppError::ServiceUnavailable(format!(
                                    "Supabase did not store the update for object {norad}"
                                )))
                            }
                        }
                    }
                }
            }
        }

        let inserts: Vec<SupabaseSatelliteRow> = new_ids
            .iter()
            .filter_map(|norad| known.get(norad).map(SupabaseSatelliteRow::from))
            .collect();
        if !inserts.is_empty() {
            let body = serde_json::to_string(&inserts).map_err(internal)?;
            let stored: Vec<SupabaseSatelliteRow> = Self::rows(
                self.client.from("satellites").insert(body),
                "satellite insert",
            )
            .await?;
            if stored.len() != inserts.len() {
                return Err(AppError::ServiceUnavailable(
                    "Supabase stored only part of the batch".to_string(),
                ));
            }
            outcome.inserted += stored.len();
            outcome.changed_ids.extend(stored.iter().map(|s| s.id));
        }
        Ok(outcome)
    }
}
