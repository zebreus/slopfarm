-- The words that start a secret, such as `online_`, now stay in its placeholder, and ids
-- such as Vercel's are no keys. Forget what was found: a secret found again gets the
-- placeholder that derives from it, with those words kept.
DELETE FROM secrets;
