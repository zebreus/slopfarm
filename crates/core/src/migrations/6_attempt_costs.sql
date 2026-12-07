-- What the answers of each attempt cost, and what the routing model charged for them.
ALTER TABLE attempts ADD COLUMN cost REAL;
ALTER TABLE attempts ADD COLUMN charged REAL;
-- Until now a request's cost was its last attempt's.
UPDATE attempts SET
    cost = (SELECT cost FROM requests WHERE requests.id = attempts.request),
    charged = (SELECT charged FROM requests WHERE requests.id = attempts.request)
WHERE n = (SELECT requests.attempts FROM requests WHERE requests.id = attempts.request);
