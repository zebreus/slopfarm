-- The provider that searched the web for a request, and what the search cost where the
-- provider reports it, so that slopfarm counts what it spent of a monthly credit.
ALTER TABLE requests ADD COLUMN search_provider TEXT;
ALTER TABLE requests ADD COLUMN search_cost REAL;
