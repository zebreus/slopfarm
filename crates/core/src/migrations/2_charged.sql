-- What a request counts against the budgets of the model as requested; for the routing
-- model, the list price of the model that answered.
ALTER TABLE requests ADD COLUMN charged REAL;
