-- Track city synchronization cycles for round-robin background worker & admin portal visibility.
ALTER TABLE cities
    ADD COLUMN IF NOT EXISTS sync_count integer NOT NULL DEFAULT 0 CHECK (sync_count >= 0),
    ADD COLUMN IF NOT EXISTS last_synced_at timestamptz,
    ADD COLUMN IF NOT EXISTS last_sync_status varchar(30)
        CHECK (last_sync_status IS NULL OR last_sync_status IN ('success', 'empty', 'failed')),
    ADD COLUMN IF NOT EXISTS last_sync_source text,
    ADD COLUMN IF NOT EXISTS last_sync_error text;

CREATE INDEX IF NOT EXISTS cities_sync_queue_idx
    ON cities (is_active, sync_count ASC, last_synced_at ASC NULLS FIRST, tier ASC, id ASC);
