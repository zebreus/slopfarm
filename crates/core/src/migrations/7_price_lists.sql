-- The price list that each provider publishes for its key as it was fetched last, so
-- that its models have prices at start and while a fetch fails.
CREATE TABLE price_lists (
    provider TEXT PRIMARY KEY,
    fetched INTEGER NOT NULL,
    prices TEXT NOT NULL
);
