-- `prefixed_key` took the ids of OpenCode's sessions, messages and parts, such as `ses_…`,
-- for keys. Forget what it found: a key found again gets its placeholder back, since that
-- derives from the key.
DELETE FROM secrets WHERE kind = 'prefixed_key';
