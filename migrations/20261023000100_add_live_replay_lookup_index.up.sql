CREATE INDEX idx_live_session_room_latest
    ON live_session (live_room_id, last_seen_at DESC, content_config_id DESC);
