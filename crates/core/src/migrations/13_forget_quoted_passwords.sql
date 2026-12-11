-- `hashicorp-tf-password` took a quoted password with its quotes, so the password was not
-- hidden where it appeared bare, and a quoted word such as "password" counted as one.
-- `nuget-config-password` took a value up to the last quote of a line. Forget what they
-- found: a password found again gets the placeholder that derives from it.
DELETE FROM secrets WHERE kind IN ('hashicorp-tf-password', 'nuget-config-password');
