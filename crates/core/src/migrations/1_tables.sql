-- The tables as slopfarm made them before it had migrations. A database from then has
-- them already and adopts this migration unchanged.
CREATE TABLE IF NOT EXISTS requests (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    client TEXT,
    endpoint TEXT NOT NULL,
    model TEXT NOT NULL,
    provider TEXT NOT NULL,
    upstream_model TEXT NOT NULL,
    stream INTEGER NOT NULL,
    status INTEGER NOT NULL,
    error TEXT,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    cached_tokens INTEGER,
    reasoning_tokens INTEGER,
    ttft_ms INTEGER,
    duration_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL,
    response_id TEXT,
    cost REAL,
    throttled INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS requests_at ON requests (at);
CREATE INDEX IF NOT EXISTS requests_response_id ON requests (response_id);
CREATE TABLE IF NOT EXISTS secrets (
    placeholder TEXT PRIMARY KEY,
    secret TEXT NOT NULL,
    kind TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
    name TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS benchmark_models (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    slug TEXT NOT NULL,
    creator TEXT NOT NULL,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS benchmark_values (
    model TEXT NOT NULL,
    metric TEXT NOT NULL,
    since INTEGER NOT NULL,
    value REAL NOT NULL,
    PRIMARY KEY (model, metric, since)
);
