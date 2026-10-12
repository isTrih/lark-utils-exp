ALTER TABLE temporary_access_token
    ALTER COLUMN expires_at DROP NOT NULL;

COMMENT ON COLUMN temporary_access_token.expires_at IS
    '有效期截止时间；NULL表示永久有效，仍须实时校验撤销状态和项目UID授权范围';
