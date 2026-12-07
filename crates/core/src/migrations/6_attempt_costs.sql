-- What the answers of each attempt cost, and what the routing model charged for them.
ALTER TABLE attempts ADD COLUMN cost REAL;
ALTER TABLE attempts ADD COLUMN charged REAL;
