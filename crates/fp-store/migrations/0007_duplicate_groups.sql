-- Duplicate groups (same size and full hash) for the paged Duplicates list.
-- Partial: only hashed, live rows, so it stays small (14 MB for 125K hashed
-- files) and answers the group queries without reading the table. On a real
-- 194K-file scan with 32,618 groups: totals 170 ms -> 17 ms per page.
CREATE INDEX IF NOT EXISTS files_scan_dupes ON files(scan_id, size_bytes, content_hash)
    WHERE removed_at IS NULL AND content_hash IS NOT NULL;
