-- 与指标缓存分开计数，跨实例和直接 SQL 修改均在提交时生效。
ALTER TABLE query_cache_revision
    ADD COLUMN creator_period_revision bigint NOT NULL DEFAULT 0;

CREATE FUNCTION bump_creator_period_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'TRUNCATE' THEN
        IF COALESCE(OLD.project_id, 0) NOT IN (1, 2, 3)
           AND COALESCE(NEW.project_id, 0) NOT IN (1, 2, 3) THEN
            RETURN NULL;
        END IF;
        IF TG_OP = 'UPDATE' AND OLD.project_id = NEW.project_id AND OLD.is_active = NEW.is_active THEN
            IF TG_TABLE_NAME = 'xingtu_project' THEN
                RETURN NULL;
            END IF;
            IF OLD.period = NEW.period AND OLD.activity_period_id = NEW.activity_period_id THEN
                RETURN NULL;
            END IF;
        END IF;
    END IF;
    UPDATE query_cache_revision SET creator_period_revision = creator_period_revision + 1
    WHERE singleton = true;
    RETURN NULL;
END;
$$;

CREATE TRIGGER creator_project_changed
AFTER INSERT OR DELETE OR UPDATE OF project_id, is_active ON xingtu_project
FOR EACH ROW EXECUTE FUNCTION bump_creator_period_revision();
CREATE TRIGGER creator_period_changed
AFTER INSERT OR DELETE OR UPDATE OF project_id, activity_period_id, period, is_active ON xingtu_activity_period
FOR EACH ROW EXECUTE FUNCTION bump_creator_period_revision();
CREATE TRIGGER creator_project_truncated AFTER TRUNCATE ON xingtu_project
FOR EACH STATEMENT EXECUTE FUNCTION bump_creator_period_revision();
CREATE TRIGGER creator_period_truncated AFTER TRUNCATE ON xingtu_activity_period
FOR EACH STATEMENT EXECUTE FUNCTION bump_creator_period_revision();
