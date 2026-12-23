CREATE TABLE xingtu_session_upload_history (
    upload_id BIGSERIAL PRIMARY KEY,
    xingtu_account_id TEXT NOT NULL REFERENCES xingtu_project_account(xingtu_account_id) ON DELETE CASCADE,
    received_at TIMESTAMPTZ NOT NULL,
    checked_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    peer_ip INET,
    source_ip INET,
    client_os TEXT,
    browser TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('accepted', 'invalid', 'check_failed', 'superseded', 'malformed'))
);
CREATE INDEX idx_session_upload_account_time
    ON xingtu_session_upload_history (xingtu_account_id, received_at DESC);
COMMENT ON TABLE xingtu_session_upload_history IS '星图候选登录态检查结果，仅存来源和设备摘要，不存凭证或原始请求';
