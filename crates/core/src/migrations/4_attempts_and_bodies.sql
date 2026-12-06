-- One row per provider that a request went to, in the order they were tried.
CREATE TABLE attempts (
    request INTEGER NOT NULL,
    n INTEGER NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    -- The effort that the routing model sent, if it picked the target.
    effort TEXT,
    status INTEGER NOT NULL,
    error TEXT,
    duration_ms INTEGER NOT NULL,
    PRIMARY KEY (request, n)
);
-- The pieces of bodies, each stored once, compressed with zstd.
CREATE TABLE chunks (
    id INTEGER PRIMARY KEY,
    hash BLOB NOT NULL UNIQUE,
    -- The bytes of the data; summed through its index, without reading the data.
    size INTEGER NOT NULL,
    data BLOB NOT NULL
);
CREATE INDEX chunks_size ON chunks (size);
-- The bodies of requests and answers, one row per chunk, in order. Attempt 0 is what
-- the consumer sent and got; each exchange of an attempt is an HTTP request to its provider.
CREATE TABLE bodies (
    request INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    exchange INTEGER NOT NULL,
    answer INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    chunk INTEGER NOT NULL,
    -- The bytes of the chunk before compression.
    size INTEGER NOT NULL,
    PRIMARY KEY (request, attempt, exchange, answer, seq)
);
CREATE INDEX bodies_chunk ON bodies (chunk);
