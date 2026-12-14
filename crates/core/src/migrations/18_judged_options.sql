-- How likely the judge found the attempt's answer to fail for other reasons, to comply
-- and to fit none of the options; none for judgments journaled before these columns.
ALTER TABLE attempts ADD COLUMN unable REAL;
ALTER TABLE attempts ADD COLUMN complies REAL;
ALTER TABLE attempts ADD COLUMN none REAL;
