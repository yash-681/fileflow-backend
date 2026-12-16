-- Indexes for the screens' heaviest queries (measured on 100K–500K files).
--
-- Sort by modified date had no index, so every page sorted the whole scan
-- (108 ms at 100K files, ~1 s at 500K, plus a large in-memory sort). The
-- listing now orders by `modified_at <dir> NULLS LAST`, which this serves.
CREATE INDEX IF NOT EXISTS files_scan_modified ON files(scan_id, modified_at)
    WHERE removed_at IS NULL;

-- Category totals read every row of the scan. With size in the index (and
-- only live rows), the totals are answered from the index alone.
DROP INDEX IF EXISTS files_scan_kind;
CREATE INDEX files_scan_kind ON files(scan_id, file_kind, size_bytes)
    WHERE removed_at IS NULL;

-- First-64-KB hash (16 hex digits) from the duplicate check's first stage,
-- carried to the next scan with the full hash for unchanged files. Only used
-- to decide which files need a full hash; equality is always decided by the
-- full content_hash.
ALTER TABLE files ADD COLUMN partial_hash TEXT;
