DROP INDEX idx_live_session_audit_key;
DROP INDEX idx_video_content_audit_key;
DROP TRIGGER invalidate_period_koc_data ON xingtu_activity_period;
DROP FUNCTION invalidate_period_koc_data();
DROP TABLE koc_special_handling, koc_settlement;
ALTER TABLE xingtu_activity_period
    DROP COLUMN settlement_table_id,
    DROP COLUMN special_handling_table_id;
