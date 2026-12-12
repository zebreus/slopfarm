-- The code of each failure's error, such as `content_policy_violation`: the reason that
-- the dashboard names.
ALTER TABLE requests ADD COLUMN code TEXT;
ALTER TABLE attempts ADD COLUMN code TEXT;
