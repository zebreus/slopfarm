-- The blobs of encrypted reasoning that answers carried, by the SHA-256 hash of their
-- data: the attempt that answered them, whose target wrote them and alone reads them, and
-- the reasoning tokens they hold.
CREATE TABLE blobs (
    hash BLOB PRIMARY KEY,
    request INTEGER NOT NULL,
    n INTEGER NOT NULL,
    tokens INTEGER NOT NULL
);
