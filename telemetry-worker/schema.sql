-- D1 schema of the McpHub telemetry Worker (migration 0001).
-- No column holds an IP address, a header, a user agent or any text written by a user.

CREATE TABLE IF NOT EXISTS reports (
  id TEXT NOT NULL,              -- random 64-hex id generated on the user's machine
  day TEXT NOT NULL,             -- UTC day the counts cover (YYYY-MM-DD)
  version TEXT NOT NULL,
  os TEXT NOT NULL,
  arch TEXT NOT NULL,
  enabled_servers INTEGER NOT NULL,
  servers TEXT NOT NULL,         -- JSON: public brand name or "other" -> counts
  client TEXT NOT NULL,          -- JSON: client counters
  clients TEXT NOT NULL,         -- JSON: agent apps from a fixed list
  panics TEXT NOT NULL,          -- JSON: crash locations in McpHub's code
  received_day TEXT NOT NULL,    -- UTC day of receipt, no time of day
  PRIMARY KEY (id, day)
);

CREATE INDEX IF NOT EXISTS reports_day ON reports (day);
-- Global daily cap: the rows received on one day are counted on every report.
CREATE INDEX IF NOT EXISTS reports_received_day ON reports (received_day);

-- Per-id daily counter for the rate limit; rows older than 2 days are deleted.
CREATE TABLE IF NOT EXISTS post_counts (
  id TEXT NOT NULL,
  day TEXT NOT NULL,
  posts INTEGER NOT NULL,
  PRIMARY KEY (id, day)
);
