-- 回滚到必须有到期时间的版本时，永久凭证按签发日起180天转换为有限凭证。
-- 已签发超过180天的凭证会在回滚后过期；不删除历史记录、不恢复已撤销凭证。
UPDATE temporary_access_token
SET expires_at = created_at + interval '180 days'
WHERE expires_at IS NULL;

ALTER TABLE temporary_access_token
    ALTER COLUMN expires_at SET NOT NULL;

COMMENT ON COLUMN temporary_access_token.expires_at IS NULL;
