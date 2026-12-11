-- `hashicorp-tf-password` took any quoted value after `password`, with its quotes, so a
-- quoted word such as "password" counted as a secret; it is gone. `nuget-config-password`
-- took a value up to the last quote of a line. Forget what they found: a password found
-- again gets the placeholder that derives from it.
DELETE FROM secrets WHERE kind IN ('hashicorp-tf-password', 'nuget-config-password');
