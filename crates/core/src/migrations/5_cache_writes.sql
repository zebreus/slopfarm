-- The prompt tokens that a request wrote to the provider's prompt cache.
ALTER TABLE requests ADD COLUMN cache_write_tokens INTEGER;
