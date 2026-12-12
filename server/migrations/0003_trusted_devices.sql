-- Browsers that logged in successfully. They skip the per-address and global login
-- limits (the whole school shares one address on a VPS); the code is still required.
CREATE TABLE trusted_devices (
    token_hash    TEXT PRIMARY KEY,
    created_at    INTEGER NOT NULL,
    last_used_at  INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
);
