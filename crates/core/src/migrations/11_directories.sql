-- The list of every provider's models and prices that models.dev publishes, as it was
-- fetched last, so that slopfarm has it at start and while a fetch fails.
CREATE TABLE directories (
    source TEXT PRIMARY KEY,
    fetched INTEGER NOT NULL,
    providers TEXT NOT NULL
);
