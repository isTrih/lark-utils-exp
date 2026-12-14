DROP TRIGGER creator_project_truncated ON xingtu_project;
DROP TRIGGER creator_period_truncated ON xingtu_activity_period;
DROP TRIGGER creator_project_changed ON xingtu_project;
DROP TRIGGER creator_period_changed ON xingtu_activity_period;
DROP FUNCTION bump_creator_period_revision();
ALTER TABLE query_cache_revision DROP COLUMN creator_period_revision;
