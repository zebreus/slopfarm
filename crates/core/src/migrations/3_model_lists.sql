-- Each provider's model list as it was fetched last, for the routing model while a list
-- cannot be fetched, such as at start.
CREATE TABLE model_lists (
    provider TEXT PRIMARY KEY,
    fetched INTEGER NOT NULL,
    models TEXT NOT NULL
);
