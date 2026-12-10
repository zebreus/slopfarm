-- `prefixed_key` took ids and names of files and paths for keys, and `azure_sas` the hex
-- signatures of other services. Forget what they found: a key found again gets its
-- placeholder back, since that derives from the key.
DELETE FROM secrets WHERE kind IN ('prefixed_key', 'azure_sas');
