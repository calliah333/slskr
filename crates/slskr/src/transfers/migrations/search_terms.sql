-- The list's search terms can look at the folder, the file name or the error alone (see
-- `store::condition`), so the view names them.
DROP VIEW transfer_details;
CREATE VIEW transfer_details AS
SELECT t.rowid AS seq, t.id, t.batch_id, t.username, t.direction, d.path || f.name AS filename,
    rtrim(d.path, '/\') AS directory, t.size, t.state, t.requested_at, t.enqueued_at,
    t.started_at, t.ended_at, t.bytes_transferred, t.average_speed, e.exception, t.attempts,
    t.next_attempt_at, t.removed, t.place_in_queue, t.root, t.file_id, t.error_id,
    d.path AS folder, f.name AS file
FROM transfers t
JOIN transfer_files f ON f.file_id = t.file_id
JOIN transfer_directories d ON d.directory_id = f.directory_id
LEFT JOIN transfer_errors e ON e.error_id = t.error_id;
