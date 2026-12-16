-- The sign-ins of the providers whose key is one, Codex's: the tokens of each, as
-- slopfarm refreshes them.
CREATE TABLE sign_ins (
    provider TEXT PRIMARY KEY,
    tokens TEXT NOT NULL
);
