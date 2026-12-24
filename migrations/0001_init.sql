CREATE TABLE links (
  id TEXT PRIMARY KEY, room_id TEXT NOT NULL, token TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL, expires_at TEXT NOT NULL,
  max_guests INTEGER NOT NULL, status TEXT NOT NULL CHECK (status IN ('active','revoked'))
);
CREATE TABLE guests (
  id TEXT PRIMARY KEY, link_id TEXT NOT NULL REFERENCES links(id),
  session_id TEXT NOT NULL, user_id TEXT NOT NULL,
  access_token TEXT NOT NULL, password TEXT NOT NULL, created_at TEXT NOT NULL,
  swept_at TEXT,
  UNIQUE (link_id, session_id)
);
CREATE TABLE seen_txns (txn_id TEXT PRIMARY KEY, seen_at TEXT NOT NULL);
