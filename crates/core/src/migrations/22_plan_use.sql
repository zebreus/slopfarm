-- What slopfarm's requests used of each plan whose share it learns, Codex's: in months of
-- the plan as its windows went down, and what the requests cost at API prices in USD.
CREATE TABLE plan_use (
    provider TEXT PRIMARY KEY,
    months REAL NOT NULL,
    usd REAL NOT NULL
);
