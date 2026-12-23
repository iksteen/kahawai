CREATE TABLE catalogue_watch_state_ms (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    parent_id TEXT NOT NULL,
    position_ms INTEGER NOT NULL DEFAULT 0 CHECK(position_ms >= 0),
    duration_ms INTEGER CHECK(duration_ms >= 0),
    played INTEGER NOT NULL DEFAULT 0 CHECK(played IN (0,1)),
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY(user_id, item_id)
);
INSERT INTO catalogue_watch_state_ms
SELECT user_id, item_id, parent_id, position_ms, duration_ms, played, updated_at * 1000
FROM catalogue_watch_state;
DROP TABLE catalogue_watch_state;
ALTER TABLE catalogue_watch_state_ms RENAME TO catalogue_watch_state;
CREATE INDEX catalogue_watch_parent ON catalogue_watch_state(user_id,parent_id);
CREATE TABLE music_plays (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    track_id TEXT NOT NULL,
    album_id TEXT NOT NULL,
    played_at_ms INTEGER NOT NULL,
    PRIMARY KEY(user_id, id)
) WITHOUT ROWID;
CREATE INDEX music_plays_album ON music_plays(user_id, album_id, played_at_ms);
CREATE TABLE music_album_progress (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    album_id TEXT NOT NULL,
    track_id TEXT NOT NULL,
    position_ms INTEGER NOT NULL CHECK(position_ms >= 0),
    at_ms INTEGER NOT NULL,
    finished INTEGER NOT NULL CHECK(finished IN (0,1)),
    client_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    PRIMARY KEY(user_id, album_id, client_id)
) WITHOUT ROWID;
INSERT INTO music_plays(user_id, id, track_id, album_id, played_at_ms)
SELECT user_id, 'watched:' || item_id, item_id, parent_id, updated_ms
FROM catalogue_watch_state
WHERE played = 1 AND (item_id LIKE 'child1:%:t:%' OR item_id LIKE 'child1:%:u:%');
