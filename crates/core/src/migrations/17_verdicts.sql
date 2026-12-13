-- The judge's verdict on the attempt's answer, if it judged one: `refuses`, `objects`,
-- `unable` or `complies`.
ALTER TABLE attempts ADD COLUMN verdict TEXT;
