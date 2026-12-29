CREATE TABLE IF NOT EXISTS auth_sessions (
    token_hash        TEXT PRIMARY KEY,
    cred_fingerprint  TEXT NOT NULL,
    expires_at        INTEGER NOT NULL,
    created_at        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_auth_sessions_expires_at ON auth_sessions(expires_at);
