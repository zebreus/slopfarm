-- The judge's judgment of the attempt's answer, if it judged one: the option it picked,
-- `refuses`, `objects`, `unable`, `complies` or `none of the above`, and how likely the
-- answer refuses and objects.
ALTER TABLE attempts ADD COLUMN verdict TEXT;
ALTER TABLE attempts ADD COLUMN refuses REAL;
ALTER TABLE attempts ADD COLUMN objects REAL;
