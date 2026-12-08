-- Names every database AgentFlow runs on accepts (M25.3, D-312): OFFSET and FETCH are reserved
-- words in Postgres, KEY, LINES and USAGE in MySQL.
ALTER TABLE usage_files RENAME COLUMN "offset" TO read_to;
ALTER TABLE remote_jobs RENAME COLUMN "fetch" TO fetch_paths;
ALTER TABLE remote_jobs RENAME COLUMN lines TO output_lines;
ALTER TABLE settings RENAME COLUMN key TO name;
ALTER TABLE session_messages RENAME COLUMN key TO fingerprint;
ALTER TABLE usage RENAME TO model_calls;
