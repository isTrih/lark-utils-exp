ALTER TABLE xingtu_activity_period
    ADD COLUMN settlement_table_id TEXT,
    ADD COLUMN special_handling_table_id TEXT;

CREATE TABLE koc_settlement (
    activity_period_id BIGINT NOT NULL REFERENCES xingtu_activity_period ON DELETE CASCADE,
    koc_uid TEXT NOT NULL CHECK (btrim(koc_uid) <> ''),
    key TEXT NOT NULL CHECK (btrim(key) <> ''),
    content JSONB NOT NULL CHECK (jsonb_typeof(content) = 'object'),
    PRIMARY KEY (activity_period_id, key, koc_uid)
);

CREATE TABLE koc_special_handling (
    activity_period_id BIGINT NOT NULL REFERENCES xingtu_activity_period ON DELETE CASCADE,
    koc_uid TEXT NOT NULL CHECK (btrim(koc_uid) <> ''),
    key TEXT NOT NULL CHECK (btrim(key) <> ''),
    content JSONB NOT NULL CHECK (jsonb_typeof(content) = 'object'),
    PRIMARY KEY (activity_period_id, key, koc_uid)
);

-- 解绑或更换来源后，旧 key 必须立即失效。
CREATE FUNCTION invalidate_period_koc_data() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.bitable_url IS DISTINCT FROM NEW.bitable_url
       OR OLD.settlement_table_id IS DISTINCT FROM NEW.settlement_table_id THEN
        DELETE FROM koc_settlement WHERE activity_period_id = OLD.activity_period_id;
    END IF;
    IF OLD.bitable_url IS DISTINCT FROM NEW.bitable_url
       OR OLD.special_handling_table_id IS DISTINCT FROM NEW.special_handling_table_id THEN
        DELETE FROM koc_special_handling WHERE activity_period_id = OLD.activity_period_id;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER invalidate_period_koc_data
    AFTER UPDATE OF bitable_url, settlement_table_id, special_handling_table_id
    ON xingtu_activity_period FOR EACH ROW EXECUTE FUNCTION invalidate_period_koc_data();

CREATE INDEX idx_video_content_audit_key ON video_content
    (content_config_id, normalize_audit_extra_field_value(audit_extra -> 'key'));
CREATE INDEX idx_live_session_audit_key ON live_session
    (content_config_id, normalize_audit_extra_field_value(audit_extra -> 'key'));
