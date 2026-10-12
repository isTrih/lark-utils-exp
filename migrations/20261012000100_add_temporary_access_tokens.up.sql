CREATE TABLE temporary_access_token (
    token_id BIGSERIAL PRIMARY KEY,
    project_id BIGINT NOT NULL REFERENCES xingtu_project(project_id) ON DELETE CASCADE,
    uids TEXT[] NOT NULL,
    token_hash BYTEA NOT NULL UNIQUE,
    token_prefix TEXT NOT NULL,
    remark TEXT,
    created_by_union_id TEXT NOT NULL,
    created_by_name TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    revoked_by_union_id TEXT,
    CONSTRAINT chk_temporary_access_token_hash CHECK (octet_length(token_hash) = 32),
    CONSTRAINT chk_temporary_access_token_prefix CHECK (left(token_prefix, 4) = 'tmp_'),
    CONSTRAINT chk_temporary_access_token_scope CHECK (
        cardinality(uids) BETWEEN 1 AND 100
        AND array_position(uids, NULL) IS NULL
        AND array_position(uids, '') IS NULL
    ),
    CONSTRAINT chk_temporary_access_token_expiry CHECK (expires_at > created_at)
);

CREATE INDEX idx_temporary_access_token_project
    ON temporary_access_token(project_id, token_id DESC);

COMMENT ON TABLE temporary_access_token IS
    '主应用登录用户签发的临时只读凭证，仅允许指定主项目和作者/主播UID；每次请求实时校验过期及撤销';
COMMENT ON COLUMN temporary_access_token.token_hash IS
    '随机256位Token的SHA-256摘要，绝不保存Token明文';
