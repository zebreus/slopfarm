-- The judge's judgment of the attempt's answer, if it judged one: the option it picked,
-- `refuses`, `objects`, `unable`, `complies` or `none of the above`, how likely the answer
-- refuses and objects, and the decision that told it, by the ID its provider gave the
-- answer, as `requests.response_id` holds it.
ALTER TABLE attempts ADD COLUMN verdict TEXT;
ALTER TABLE attempts ADD COLUMN refuses REAL;
ALTER TABLE attempts ADD COLUMN objects REAL;
ALTER TABLE attempts ADD COLUMN decision TEXT;
