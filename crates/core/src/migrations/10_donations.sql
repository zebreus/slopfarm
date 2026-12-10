-- The API keys that visitors of the farm donate, with the URL where each works and
-- notes, for the dashboard.
CREATE TABLE donations (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    key TEXT NOT NULL,
    url TEXT NOT NULL,
    notes TEXT NOT NULL
);
