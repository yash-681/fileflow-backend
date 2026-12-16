-- Smaller database: every file row was written into 8 b-trees.
-- files_scan_rel duplicated the unique files_scan_path (same columns), and
-- files_scan_size is a prefix of files_scan_hash (scan_id, size_bytes, ...).
DROP INDEX IF EXISTS files_scan_rel;
DROP INDEX IF EXISTS files_scan_size;
