-- Object identity and element-set provenance.
--
-- * satellites are identified by NORAD catalogue number (unique), not by name.
-- * every element set carries its own epoch, its source and the time it was obtained.
-- * tle_history holds one row per (satellite, epoch), keyed by the TLE epoch.
--
-- Earlier versions keyed satellites by name, truncated catalogue numbers to five digits and
-- stored the ingest time as the history epoch. Existing rows are re-derived from their TLE lines;
-- rows that cannot be attributed to an object are moved to element_set_quarantine, not dropped.

-- Previously created only by the application at startup, never by a migration.
CREATE TABLE IF NOT EXISTS pipeline_sync_history (
    group_name TEXT PRIMARY KEY,
    last_synced_at TIMESTAMPTZ NOT NULL,
    synced_count INT NOT NULL DEFAULT 0
);
ALTER TABLE pipeline_sync_history ENABLE ROW LEVEL SECURITY;

CREATE TABLE element_set_quarantine (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    origin_table TEXT NOT NULL,
    satellite_id UUID NOT NULL,
    name TEXT,
    line_one TEXT NOT NULL,
    line_two TEXT NOT NULL,
    recorded_at TIMESTAMPTZ NOT NULL,
    reason TEXT NOT NULL,
    quarantined_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
ALTER TABLE element_set_quarantine ENABLE ROW LEVEL SECURITY;

ALTER TABLE satellites
    ADD COLUMN norad_cat_id INTEGER,
    ADD COLUMN tle_epoch TIMESTAMPTZ,
    ADD COLUMN tle_source TEXT,
    ADD COLUMN tle_fetched_at TIMESTAMPTZ;

ALTER TABLE tle_history
    ADD COLUMN norad_cat_id INTEGER,
    ADD COLUMN source TEXT,
    ADD COLUMN fetched_at TIMESTAMPTZ;

-- Catalogue number and epoch of a stored pair, or no row if it cannot be attributed to an object.
CREATE FUNCTION astrea_legacy_identity(line_one TEXT, line_two TEXT)
RETURNS TABLE (norad INTEGER, epoch TIMESTAMPTZ) LANGUAGE sql STABLE AS $$
    WITH fields AS (
        SELECT regexp_match(line_one,
                   '^\s*(?:1 )?([ 0-9]{4}[0-9])[UCS] (.{8}) ([0-9]{2})([ 0-9]{2}[0-9]\.[0-9]{8}) ') AS one,
               regexp_match(line_two, '^\s*(?:2 )?([ 0-9]{4}[0-9]) ') AS two
    ), parsed AS (
        SELECT trim(one[1])::INTEGER AS norad,
               trim(two[1])::INTEGER AS norad_two,
               substring(one[2] FROM '^[0-9]{2}')::INTEGER AS launch_yy,
               one[3]::INTEGER AS epoch_yy,
               (trim(one[4])::NUMERIC * 100000000)::BIGINT AS day_units
        FROM fields WHERE one IS NOT NULL AND two IS NOT NULL
    )
    SELECT p.norad,
           -- one unit is 1e-8 day = 864 microseconds, the resolution of the epoch field
           make_timestamptz(CASE WHEN epoch_yy < 57 THEN 2000 ELSE 1900 END + epoch_yy,
                            1, 1, 0, 0, 0, 'UTC')
               + (p.day_units - 100000000) * 864 * INTERVAL '1 microsecond'
    FROM parsed p
    WHERE p.norad > 0
      AND p.norad = p.norad_two
      AND p.day_units >= 100000000
      AND p.day_units < 36700000000
      -- Numbers below 25000 were all assigned before 1998. One with a 2000s launch designator is
      -- a six-digit number that was truncated, and names a different, real object.
      AND NOT (p.norad < 25000 AND COALESCE(p.launch_yy, 57) < 57)
$$;

UPDATE satellites s
SET norad_cat_id = i.norad, tle_epoch = i.epoch,
    tle_source = 'legacy', tle_fetched_at = s.last_modified_date
FROM satellites t CROSS JOIN LATERAL astrea_legacy_identity(t.line_one, t.line_two) i
WHERE t.id = s.id;

UPDATE tle_history h
SET norad_cat_id = i.norad, epoch = i.epoch,
    source = 'legacy', fetched_at = h.created_at
FROM tle_history t CROSS JOIN LATERAL astrea_legacy_identity(t.line_one, t.line_two) i
WHERE t.id = h.id;

-- One record per object: the one with the newest element set.
CREATE TEMP TABLE astrea_kept ON COMMIT DROP AS
SELECT DISTINCT ON (norad_cat_id) id, norad_cat_id
FROM satellites WHERE norad_cat_id IS NOT NULL
ORDER BY norad_cat_id, tle_epoch DESC, last_modified_date DESC, id;

-- Name-keyed records mixed the histories of different objects; each row goes back to its own.
INSERT INTO element_set_quarantine
    (origin_table, satellite_id, name, line_one, line_two, recorded_at, reason)
SELECT 'tle_history', h.satellite_id, s.name, h.line_one, h.line_two, h.created_at,
       CASE WHEN h.norad_cat_id IS NULL THEN 'no usable catalogue number or epoch'
            ELSE 'object is not in the catalogue' END
FROM tle_history h JOIN satellites s ON s.id = h.satellite_id
WHERE NOT EXISTS (SELECT 1 FROM astrea_kept k WHERE k.norad_cat_id = h.norad_cat_id);

DELETE FROM tle_history h
WHERE NOT EXISTS (SELECT 1 FROM astrea_kept k WHERE k.norad_cat_id = h.norad_cat_id);

UPDATE tle_history h SET satellite_id = k.id
FROM astrea_kept k WHERE k.norad_cat_id = h.norad_cat_id;

DELETE FROM tle_history h USING (
    SELECT id, ROW_NUMBER() OVER (
        PARTITION BY satellite_id, epoch ORDER BY created_at DESC, id) AS n
    FROM tle_history
) d WHERE d.id = h.id AND d.n > 1;

INSERT INTO element_set_quarantine
    (origin_table, satellite_id, name, line_one, line_two, recorded_at, reason)
SELECT 'satellites', s.id, s.name, s.line_one, s.line_two, s.last_modified_date,
       CASE WHEN s.norad_cat_id IS NULL THEN 'no usable catalogue number or epoch'
            ELSE 'duplicate catalogue number' END
FROM satellites s WHERE NOT EXISTS (SELECT 1 FROM astrea_kept k WHERE k.id = s.id);

DELETE FROM satellites s WHERE NOT EXISTS (SELECT 1 FROM astrea_kept k WHERE k.id = s.id);

DROP FUNCTION astrea_legacy_identity(TEXT, TEXT);

ALTER TABLE satellites
    ALTER COLUMN norad_cat_id SET NOT NULL,
    ALTER COLUMN tle_epoch SET NOT NULL,
    ALTER COLUMN tle_source SET NOT NULL,
    ALTER COLUMN tle_fetched_at SET NOT NULL,
    ADD CONSTRAINT satellites_norad_cat_id_positive CHECK (norad_cat_id > 0);
CREATE UNIQUE INDEX satellites_norad_cat_id_key ON satellites (norad_cat_id);

ALTER TABLE tle_history
    DROP COLUMN norad_cat_id,
    ALTER COLUMN epoch DROP DEFAULT,
    ALTER COLUMN source SET NOT NULL,
    ALTER COLUMN fetched_at SET NOT NULL;
CREATE UNIQUE INDEX tle_history_satellite_epoch_key ON tle_history (satellite_id, epoch);
DROP INDEX IF EXISTS idx_tle_history_sat_epoch;

-- Whatever becomes current is recorded in the history by the same statement, so no writer
-- (sqlx or PostgREST) can store one without the other.
CREATE FUNCTION astrea_record_tle_history() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO tle_history (satellite_id, line_one, line_two, epoch, source, fetched_at)
    VALUES (NEW.id, NEW.line_one, NEW.line_two, NEW.tle_epoch, NEW.tle_source, NEW.tle_fetched_at)
    ON CONFLICT (satellite_id, epoch) DO UPDATE
    SET line_one = EXCLUDED.line_one, line_two = EXCLUDED.line_two,
        source = EXCLUDED.source, fetched_at = EXCLUDED.fetched_at
    WHERE (tle_history.line_one, tle_history.line_two)
        IS DISTINCT FROM (EXCLUDED.line_one, EXCLUDED.line_two);
    RETURN NULL;
END $$;

CREATE TRIGGER satellites_record_tle_history
    AFTER INSERT OR UPDATE OF line_one, line_two, tle_epoch ON satellites
    FOR EACH ROW EXECUTE FUNCTION astrea_record_tle_history();

INSERT INTO tle_history (satellite_id, line_one, line_two, epoch, source, fetched_at)
SELECT id, line_one, line_two, tle_epoch, tle_source, tle_fetched_at FROM satellites
ON CONFLICT (satellite_id, epoch) DO NOTHING;

-- An unset custom setting reads as '' once any transaction has set it, and ''::json raises an
-- error instead of denying. NULLIF makes the write policies usable for non-owner roles.
DROP POLICY IF EXISTS "Editor and Admin Write Satellites" ON satellites;
CREATE POLICY "Editor and Admin Write Satellites" ON satellites FOR ALL USING (
    current_setting('request.jwt.claim.role', true) IN ('editor', 'admin', 'service_role')
    OR NULLIF(current_setting('request.jwt.claims', true), '')::json->>'role'
        IN ('editor', 'admin', 'service_role')
    OR current_setting('role', true) = 'postgres'
);
DROP POLICY IF EXISTS "Editor and Admin Write TLE History" ON tle_history;
CREATE POLICY "Editor and Admin Write TLE History" ON tle_history FOR ALL USING (
    current_setting('request.jwt.claim.role', true) IN ('editor', 'admin', 'service_role')
    OR NULLIF(current_setting('request.jwt.claims', true), '')::json->>'role'
        IN ('editor', 'admin', 'service_role')
    OR current_setting('role', true) = 'postgres'
);
