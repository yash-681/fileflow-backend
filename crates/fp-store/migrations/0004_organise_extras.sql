-- Files sent to the Trash or moved out of the scanned folder stay as rows
-- (marked removed) so undo can bring them back into the list.
ALTER TABLE files ADD COLUMN removed_at TEXT;
CREATE INDEX files_scan_rel ON files(scan_id, rel_path);
CREATE INDEX files_scan_hash ON files(scan_id, size_bytes, content_hash);
-- When duplicate detection last finished for a scan.
ALTER TABLE scans ADD COLUMN dupes_checked_at TEXT;
-- What was picked to send (JSON list of absolute paths), so Retry works
-- after the app restarts.
ALTER TABLE transfers ADD COLUMN source_paths TEXT;
