-- What the list's text filter needs to avoid testing every listed row (see
-- `store::Matches`): the filter matches a user name or a file path, and there are tens of
-- thousands of each against hundreds of thousands of rows. The text is tested against
-- the interned paths and the user names here, and the counts below say how many rows
-- match, which picks between looking the matches up by index and paging through the
-- list until a page is full.
--
-- The counts are kept by triggers like `transfer_list_counts`, per file and per user;
-- a key whose count drops to 0 is deleted, so the user counts also list the user names.

CREATE TABLE transfer_file_counts (
    file_id INTEGER NOT NULL,
    direction TEXT NOT NULL,
    removed INTEGER NOT NULL,
    state INTEGER NOT NULL,
    files INTEGER NOT NULL,
    bytes INTEGER NOT NULL,
    PRIMARY KEY (file_id, direction, removed, state)
) WITHOUT ROWID;

CREATE TABLE transfer_user_counts (
    username TEXT NOT NULL,
    direction TEXT NOT NULL,
    removed INTEGER NOT NULL,
    state INTEGER NOT NULL,
    files INTEGER NOT NULL,
    bytes INTEGER NOT NULL,
    PRIMARY KEY (username, direction, removed, state)
) WITHOUT ROWID;

INSERT INTO transfer_file_counts
SELECT file_id, direction, removed != 0, state, COUNT(*), SUM(size) FROM transfers
GROUP BY 1, 2, 3, 4;

INSERT INTO transfer_user_counts
SELECT username, direction, removed != 0, state, COUNT(*), SUM(size) FROM transfers
GROUP BY 1, 2, 3, 4;

CREATE INDEX ix_transfers_file_id ON transfers(file_id);

CREATE TRIGGER transfer_match_counts_insert AFTER INSERT ON transfers
BEGIN
    INSERT INTO transfer_file_counts
    VALUES (NEW.file_id, NEW.direction, NEW.removed != 0, NEW.state, 1, NEW.size)
    ON CONFLICT DO UPDATE SET files = files + 1, bytes = bytes + excluded.bytes;
    INSERT INTO transfer_user_counts
    VALUES (NEW.username, NEW.direction, NEW.removed != 0, NEW.state, 1, NEW.size)
    ON CONFLICT DO UPDATE SET files = files + 1, bytes = bytes + excluded.bytes;
END;

CREATE TRIGGER transfer_match_counts_delete AFTER DELETE ON transfers
BEGIN
    UPDATE transfer_file_counts SET files = files - 1, bytes = bytes - OLD.size
    WHERE file_id = OLD.file_id AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state;
    DELETE FROM transfer_file_counts
    WHERE file_id = OLD.file_id AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state AND files = 0;
    UPDATE transfer_user_counts SET files = files - 1, bytes = bytes - OLD.size
    WHERE username = OLD.username AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state;
    DELETE FROM transfer_user_counts
    WHERE username = OLD.username AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state AND files = 0;
END;

CREATE TRIGGER transfer_match_counts_update
AFTER UPDATE OF file_id, username, direction, state, removed, size ON transfers
WHEN OLD.file_id != NEW.file_id OR OLD.username != NEW.username
    OR OLD.direction != NEW.direction OR OLD.state != NEW.state
    OR (OLD.removed != 0) != (NEW.removed != 0) OR OLD.size != NEW.size
BEGIN
    UPDATE transfer_file_counts SET files = files - 1, bytes = bytes - OLD.size
    WHERE file_id = OLD.file_id AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state;
    DELETE FROM transfer_file_counts
    WHERE file_id = OLD.file_id AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state AND files = 0;
    INSERT INTO transfer_file_counts
    VALUES (NEW.file_id, NEW.direction, NEW.removed != 0, NEW.state, 1, NEW.size)
    ON CONFLICT DO UPDATE SET files = files + 1, bytes = bytes + excluded.bytes;
    UPDATE transfer_user_counts SET files = files - 1, bytes = bytes - OLD.size
    WHERE username = OLD.username AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state;
    DELETE FROM transfer_user_counts
    WHERE username = OLD.username AND direction = OLD.direction
        AND removed = (OLD.removed != 0) AND state = OLD.state AND files = 0;
    INSERT INTO transfer_user_counts
    VALUES (NEW.username, NEW.direction, NEW.removed != 0, NEW.state, 1, NEW.size)
    ON CONFLICT DO UPDATE SET files = files + 1, bytes = bytes + excluded.bytes;
END;

-- The view also names the file id, which the filter matches.
DROP VIEW transfer_details;
CREATE VIEW transfer_details AS
SELECT t.rowid AS seq, t.id, t.batch_id, t.username, t.direction, d.path || f.name AS filename,
    rtrim(d.path, '/\') AS directory, t.size, t.state, t.requested_at, t.enqueued_at,
    t.started_at, t.ended_at, t.bytes_transferred, t.average_speed, e.exception, t.attempts,
    t.next_attempt_at, t.removed, t.place_in_queue, t.root, t.file_id
FROM transfers t
JOIN transfer_files f ON f.file_id = t.file_id
JOIN transfer_directories d ON d.directory_id = f.directory_id
LEFT JOIN transfer_errors e ON e.error_id = t.error_id;
