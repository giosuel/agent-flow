-- AgentFlow's schema on MySQL 8 and MariaDB 10.6 or newer, equal to SQLite's after its migration
-- 41 (M25.4). A new database starts here; later migrations run on it as on SQLite, with a MySQL
-- variant in migrations/mysql/ where SQLite's SQL doesn't fit. Generated from SQLite's schema.
--
-- Integers are BIGINT (Rust's i64), ids AUTO_INCREMENT, JSON stays text. Text compares as SQLite
-- does, byte for byte (utf8mb4_bin), and names SQLite compares without case (COLLATE NOCASE) in
-- utf8mb4_unicode_ci. Text in a key or index is VARCHAR, as long as InnoDB lets an index be.
-- Every table is IF NOT EXISTS, with its indexes inside, so a start that failed halfway can run
-- it again.

CREATE TABLE IF NOT EXISTS projects (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    slug VARCHAR(768) NOT NULL UNIQUE,
    name LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    description LONGTEXT NOT NULL DEFAULT (''),
    status LONGTEXT NOT NULL DEFAULT ('active'),
    repo LONGTEXT NOT NULL DEFAULT (''),
    checkout LONGTEXT NOT NULL DEFAULT (''),
    machine LONGTEXT NOT NULL DEFAULT (''),
    stack LONGTEXT NOT NULL DEFAULT ('[]'),
    platform LONGTEXT NOT NULL DEFAULT (''),
    model LONGTEXT NOT NULL DEFAULT (''),
    effort LONGTEXT NOT NULL DEFAULT (''),
    pm_rules LONGTEXT NOT NULL DEFAULT ('[]'),
    git_rules LONGTEXT NOT NULL DEFAULT (''),
    ports LONGTEXT NOT NULL DEFAULT ('[]'),
    build_product LONGTEXT NOT NULL DEFAULT (''),
    updated_at BIGINT NOT NULL DEFAULT 0,
    agent_session LONGTEXT NOT NULL DEFAULT (''),
    agent_machine LONGTEXT NOT NULL DEFAULT (''),
    agent_model LONGTEXT NOT NULL DEFAULT (''),
    agent_effort LONGTEXT NOT NULL DEFAULT (''),
    agent_seen_at BIGINT,
    agent_note LONGTEXT NOT NULL DEFAULT (''),
    merge_method LONGTEXT NOT NULL DEFAULT ('merge'),
    agent_hello_at BIGINT
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS people (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    username VARCHAR(768) COLLATE utf8mb4_unicode_ci UNIQUE,
    email LONGTEXT NOT NULL DEFAULT (''),
    icon LONGTEXT NOT NULL DEFAULT (''),
    admin BIGINT NOT NULL DEFAULT 0,
    webauthn_id LONGTEXT NOT NULL,
    invited_by BIGINT,
    created_at BIGINT NOT NULL,
    removed_at BIGINT,
    people_one_admin_key BIGINT AS (CASE WHEN admin = 1 AND removed_at IS NULL THEN 1 END) STORED,
    UNIQUE KEY people_one_admin (people_one_admin_key),
    FOREIGN KEY (invited_by) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS web_sessions (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    hash VARBINARY(3072) NOT NULL UNIQUE,
    method LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    last_seen_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    user_agent LONGTEXT,
    ip LONGTEXT,
    revoked_at BIGINT,
    person_id BIGINT,
    FOREIGN KEY (person_id) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS log (
    seq BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    at BIGINT NOT NULL,
    actor_kind LONGTEXT NOT NULL,
    actor LONGTEXT NOT NULL,
    project VARCHAR(766),
    via LONGTEXT NOT NULL,
    action LONGTEXT NOT NULL,
    summary LONGTEXT NOT NULL,
    target VARCHAR(768),
    status BIGINT,
    duration_ms BIGINT,
    ip LONGTEXT,
    detail LONGTEXT,
    severity LONGTEXT NOT NULL DEFAULT ('info'),
    KEY log_at (at),
    KEY log_project_at (project, at),
    KEY log_target (target)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS passkeys (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    cred_id VARBINARY(3072) NOT NULL UNIQUE,
    name LONGTEXT NOT NULL,
    passkey LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    last_used_at BIGINT,
    person_id BIGINT,
    FOREIGN KEY (person_id) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS push_subscriptions (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    endpoint VARCHAR(768) NOT NULL UNIQUE,
    p256dh LONGTEXT NOT NULL,
    auth LONGTEXT NOT NULL,
    device LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    last_ok_at BIGINT,
    last_error LONGTEXT,
    person_id BIGINT,
    FOREIGN KEY (person_id) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS settings (
    name VARCHAR(768) PRIMARY KEY,
    value LONGTEXT NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS milestones (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    project_id BIGINT NOT NULL,
    parent_id BIGINT,
    name VARCHAR(764) NOT NULL,
    title LONGTEXT NOT NULL,
    description LONGTEXT NOT NULL DEFAULT (''),
    position DOUBLE NOT NULL,
    state LONGTEXT NOT NULL DEFAULT ('planned') CHECK (state IN ('planned', 'active', 'closed')),
    tag LONGTEXT NOT NULL DEFAULT (''),
    reopened_because LONGTEXT NOT NULL DEFAULT (''),
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    closed_at BIGINT,
    started_at BIGINT,
    summary LONGTEXT NOT NULL DEFAULT (''),
    review LONGTEXT NOT NULL DEFAULT (''),
    archived_at BIGINT,
    archived_reason LONGTEXT NOT NULL DEFAULT (''),
    archived_with BIGINT,
    milestones_name_1 BIGINT AS (coalesce(parent_id, 0)) STORED,
    UNIQUE KEY milestones_name (project_id, milestones_name_1, name),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (parent_id) REFERENCES milestones (id),
    FOREIGN KEY (archived_with) REFERENCES milestones (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS records (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    project_id BIGINT NOT NULL,
    kind VARCHAR(383) NOT NULL,
    number BIGINT NOT NULL,
    title LONGTEXT NOT NULL,
    body LONGTEXT NOT NULL DEFAULT (''),
    state VARCHAR(383) NOT NULL,
    milestone_id BIGINT,
    position DOUBLE,
    tags LONGTEXT NOT NULL DEFAULT (''),
    data LONGTEXT NOT NULL DEFAULT ('{}'),
    author LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    UNIQUE (project_id, kind, number),
    KEY records_kind_state (project_id, kind, state),
    KEY records_milestone (milestone_id),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (milestone_id) REFERENCES milestones (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS revisions (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    record_id BIGINT NOT NULL,
    rev BIGINT NOT NULL,
    at BIGINT NOT NULL,
    author LONGTEXT NOT NULL,
    changes LONGTEXT NOT NULL,
    note LONGTEXT NOT NULL DEFAULT (''),
    UNIQUE (record_id, rev),
    FOREIGN KEY (record_id) REFERENCES records (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS links (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    from_id BIGINT NOT NULL,
    to_id BIGINT NOT NULL,
    relation VARCHAR(764) NOT NULL,
    author LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    UNIQUE (from_id, to_id, relation),
    KEY links_to (to_id),
    FOREIGN KEY (from_id) REFERENCES records (id),
    FOREIGN KEY (to_id) REFERENCES records (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS events (
    seq BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    at BIGINT NOT NULL,
    project_id BIGINT,
    record_id BIGINT,
    kind LONGTEXT NOT NULL,
    summary LONGTEXT NOT NULL,
    actor LONGTEXT NOT NULL,
    KEY events_project (project_id, seq),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (record_id) REFERENCES records (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS cursors (
    project_id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    last_seq BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS actions (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    record_id BIGINT NOT NULL,
    label LONGTEXT NOT NULL,
    kind LONGTEXT NOT NULL DEFAULT ('other') CHECK (kind IN ('merge', 'tag', 'other')),
    command LONGTEXT NOT NULL,
    workdir LONGTEXT NOT NULL DEFAULT (''),
    requires LONGTEXT NOT NULL DEFAULT ('[]'),
    added_by LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    state LONGTEXT NOT NULL DEFAULT ('waiting') CHECK (state IN ('waiting', 'running', 'done', 'failed', 'withdrawn')),
    pressed_at BIGINT,
    finished_at BIGINT,
    exit_code BIGINT,
    output LONGTEXT NOT NULL DEFAULT (''),
    KEY actions_record (record_id),
    FOREIGN KEY (record_id) REFERENCES records (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS threads (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    subject LONGTEXT NOT NULL,
    started_by LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    last_at BIGINT NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS thread_members (
    thread_id BIGINT NOT NULL,
    member VARCHAR(766) NOT NULL,
    PRIMARY KEY (thread_id, member),
    FOREIGN KEY (thread_id) REFERENCES threads (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS messages (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    thread_id BIGINT NOT NULL,
    sender LONGTEXT NOT NULL,
    kind LONGTEXT NOT NULL CHECK (kind IN ('info', 'question', 'answer', 'resource', 'handover')),
    body LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    KEY messages_thread (thread_id, id),
    FOREIGN KEY (thread_id) REFERENCES threads (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS consultant_reads (
    reader VARCHAR(768) PRIMARY KEY,
    last_id BIGINT NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS machine_samples (
    at BIGINT NOT NULL,
    grp LONGTEXT NOT NULL,
    cores DOUBLE NOT NULL,
    mem_kb BIGINT NOT NULL,
    top LONGTEXT NOT NULL DEFAULT (''),
    KEY machine_samples_at (at)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS model_calls (
    message_id VARCHAR(768) PRIMARY KEY,
    at BIGINT NOT NULL,
    folder LONGTEXT NOT NULL,
    cwd LONGTEXT NOT NULL DEFAULT (''),
    session VARCHAR(768) NOT NULL,
    subagent BIGINT NOT NULL DEFAULT 0,
    model LONGTEXT NOT NULL,
    project_id BIGINT,
    task_id BIGINT,
    input BIGINT NOT NULL,
    output BIGINT NOT NULL,
    cache_write BIGINT NOT NULL,
    cache_read BIGINT NOT NULL,
    cache_write_1h BIGINT,
    fast BIGINT NOT NULL DEFAULT 0,
    KEY usage_at (at),
    KEY usage_project (project_id, at),
    KEY usage_task (task_id),
    KEY usage_session (session),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (task_id) REFERENCES records (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS usage_files (
    path VARCHAR(768) PRIMARY KEY,
    read_to BIGINT NOT NULL,
    first_at BIGINT
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS remote_sessions (
    session VARCHAR(384) NOT NULL,
    url VARCHAR(384) NOT NULL,
    at BIGINT NOT NULL,
    folder LONGTEXT NOT NULL,
    cwd LONGTEXT NOT NULL,
    PRIMARY KEY (session, url),
    KEY remote_sessions_at (at)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS remote_jobs (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    server VARCHAR(384) NOT NULL,
    project_id BIGINT NOT NULL,
    actor LONGTEXT NOT NULL,
    dir LONGTEXT NOT NULL,
    subdir LONGTEXT NOT NULL DEFAULT (''),
    command LONGTEXT NOT NULL,
    fetch_paths LONGTEXT NOT NULL DEFAULT ('[]'),
    gpu BIGINT NOT NULL DEFAULT 0,
    state VARCHAR(384) NOT NULL,
    reason LONGTEXT NOT NULL DEFAULT (''),
    exit_code BIGINT,
    commit_sha LONGTEXT NOT NULL DEFAULT (''),
    dirty BIGINT NOT NULL DEFAULT 0,
    threads BIGINT,
    sent_bytes BIGINT,
    output_lines BIGINT NOT NULL DEFAULT 0,
    warnings BIGINT NOT NULL DEFAULT 0,
    errors BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    started_at BIGINT,
    finished_at BIGINT,
    manifest LONGTEXT NOT NULL DEFAULT (''),
    bundle LONGTEXT NOT NULL DEFAULT (''),
    setup BIGINT NOT NULL DEFAULT 0,
    artifacts LONGTEXT NOT NULL DEFAULT ('[]'),
    req_id BIGINT,
    slot BIGINT NOT NULL DEFAULT 0,
    name LONGTEXT NOT NULL DEFAULT (''),
    stop_pending BIGINT NOT NULL DEFAULT 0,
    on_record BIGINT,
    on_milestone BIGINT,
    KEY remote_jobs_state (state, server),
    KEY remote_jobs_project (project_id, id),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (on_record) REFERENCES records (id),
    FOREIGN KEY (on_milestone) REFERENCES milestones (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS machine_totals (
    at BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    cpu DOUBLE NOT NULL,
    mem_gb DOUBLE NOT NULL,
    disk_free_gb DOUBLE NOT NULL,
    tmp_free_gb DOUBLE NOT NULL,
    load1 DOUBLE NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS build_servers (
    name VARCHAR(768) PRIMARY KEY,
    ssh LONGTEXT NOT NULL,
    key_file LONGTEXT NOT NULL DEFAULT (''),
    root LONGTEXT NOT NULL DEFAULT ('agentflow'),
    min_threads DOUBLE NOT NULL DEFAULT 8,
    min_memory_gb DOUBLE NOT NULL DEFAULT 16,
    reserve_memory_gb DOUBLE NOT NULL DEFAULT 8,
    keep_days BIGINT NOT NULL DEFAULT 14,
    created_at BIGINT NOT NULL,
    kind LONGTEXT NOT NULL DEFAULT ('ssh'),
    slots BIGINT NOT NULL DEFAULT 1,
    paused BIGINT NOT NULL DEFAULT 0
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS project_build_server (
    project_id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    server LONGTEXT NOT NULL,
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS timings (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    project_id BIGINT NOT NULL,
    record_id BIGINT,
    milestone_id BIGINT,
    what LONGTEXT NOT NULL,
    place LONGTEXT NOT NULL DEFAULT ('here'),
    wall_ms BIGINT NOT NULL,
    cpu_ms BIGINT,
    peak_mb BIGINT,
    exit_code BIGINT,
    note LONGTEXT NOT NULL DEFAULT (''),
    actor LONGTEXT NOT NULL,
    at BIGINT NOT NULL,
    job_id BIGINT,
    KEY timings_record (record_id),
    KEY timings_milestone (milestone_id),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (record_id) REFERENCES records (id),
    FOREIGN KEY (milestone_id) REFERENCES milestones (id),
    FOREIGN KEY (job_id) REFERENCES remote_jobs (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS project_docs (
    project_id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    text LONGTEXT NOT NULL,
    rev BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    author LONGTEXT NOT NULL,
    what LONGTEXT NOT NULL DEFAULT (''),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS project_doc_revs (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    project_id BIGINT NOT NULL,
    rev BIGINT NOT NULL,
    at BIGINT NOT NULL,
    author LONGTEXT NOT NULL,
    what LONGTEXT NOT NULL,
    text LONGTEXT NOT NULL,
    UNIQUE (project_id, rev),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS session_messages (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    fingerprint VARCHAR(768) NOT NULL UNIQUE,
    at BIGINT NOT NULL,
    thread VARCHAR(766) NOT NULL,
    from_name LONGTEXT NOT NULL,
    to_name LONGTEXT NOT NULL,
    body LONGTEXT NOT NULL,
    folder LONGTEXT NOT NULL DEFAULT (''),
    cwd LONGTEXT NOT NULL DEFAULT (''),
    session LONGTEXT NOT NULL DEFAULT (''),
    project_id BIGINT,
    KEY session_messages_thread (thread, at),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS subagent_threads (
    agent_id VARCHAR(768) PRIMARY KEY,
    session LONGTEXT NOT NULL,
    folder LONGTEXT NOT NULL,
    cwd LONGTEXT NOT NULL DEFAULT (''),
    description LONGTEXT NOT NULL DEFAULT (''),
    agent_type LONGTEXT NOT NULL DEFAULT (''),
    project_id BIGINT,
    started_at BIGINT NOT NULL,
    last_at BIGINT NOT NULL,
    model LONGTEXT NOT NULL DEFAULT (''),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS session_names (
    session VARCHAR(768) PRIMARY KEY,
    name LONGTEXT NOT NULL,
    folder LONGTEXT NOT NULL,
    at BIGINT NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS session_addresses (
    address VARCHAR(768) PRIMARY KEY,
    name LONGTEXT NOT NULL,
    at BIGINT NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS approvals (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    code VARCHAR(768) NOT NULL UNIQUE,
    poll_hash VARBINARY(768) NOT NULL UNIQUE,
    action LONGTEXT NOT NULL,
    args LONGTEXT NOT NULL DEFAULT ('{}'),
    machine LONGTEXT NOT NULL DEFAULT (''),
    requested_by LONGTEXT NOT NULL DEFAULT (''),
    ip LONGTEXT,
    state VARCHAR(766) NOT NULL DEFAULT 'pending',
    result LONGTEXT,
    error LONGTEXT,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    decided_at BIGINT,
    fetched_at BIGINT,
    decided_by BIGINT,
    KEY approvals_state (state, created_at),
    FOREIGN KEY (decided_by) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS setup_codes (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    hash VARBINARY(3072) NOT NULL UNIQUE,
    project_id BIGINT NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT,
    used_by LONGTEXT,
    made_by BIGINT,
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (made_by) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS tokens (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    kind LONGTEXT NOT NULL CHECK (kind IN ('device', 'project', 'admin', 'builder')),
    name LONGTEXT NOT NULL,
    project_id BIGINT,
    hash VARBINARY(3072) NOT NULL UNIQUE,
    created_at BIGINT NOT NULL,
    last_used_at BIGINT,
    last_used_from LONGTEXT,
    revoked_at BIGINT,
    hint LONGTEXT NOT NULL DEFAULT (''),
    approved_by BIGINT,
    CHECK ((kind = 'project') = (project_id IS NOT NULL)),
    KEY tokens_approved_by (approved_by),
    FOREIGN KEY (project_id) REFERENCES projects (id),
    FOREIGN KEY (approved_by) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS notifications (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    at BIGINT NOT NULL,
    kind LONGTEXT NOT NULL,
    title LONGTEXT NOT NULL,
    body LONGTEXT NOT NULL DEFAULT (''),
    url LONGTEXT NOT NULL DEFAULT (''),
    tag LONGTEXT,
    read_at BIGINT,
    KEY notifications_at (at),
    KEY notifications_unread (read_at)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS plan_samples (
    at BIGINT NOT NULL,
    five_pct DOUBLE,
    five_reset BIGINT,
    week_pct DOUBLE,
    week_reset BIGINT,
    project_id BIGINT,
    machine LONGTEXT NOT NULL DEFAULT (''),
    KEY plan_samples_at (at),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS handbook_files (
    path VARCHAR(768) PRIMARY KEY,
    text LONGTEXT NOT NULL,
    bin LONGBLOB,
    rev BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    author LONGTEXT NOT NULL,
    what LONGTEXT NOT NULL DEFAULT ('')
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS handbook_revs (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    path VARCHAR(766) NOT NULL,
    rev BIGINT NOT NULL,
    at BIGINT NOT NULL,
    author LONGTEXT NOT NULL,
    what LONGTEXT NOT NULL DEFAULT (''),
    text LONGTEXT NOT NULL,
    bin LONGBLOB,
    KEY handbook_revs_path (path, rev)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS subagent_note_calls (
    agent_id VARCHAR(383) NOT NULL,
    at BIGINT NOT NULL,
    filename VARCHAR(383) NOT NULL,
    project_id BIGINT,
    done BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (agent_id, at, filename),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS notification_reads (
    notification_id BIGINT NOT NULL,
    person_id BIGINT NOT NULL,
    read_at BIGINT NOT NULL,
    PRIMARY KEY (notification_id, person_id),
    FOREIGN KEY (notification_id) REFERENCES notifications (id) ON DELETE CASCADE,
    FOREIGN KEY (person_id) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS repo_tags (
    project_id BIGINT NOT NULL,
    name VARCHAR(766) NOT NULL,
    at BIGINT NOT NULL,
    title LONGTEXT NOT NULL DEFAULT (''),
    repo LONGTEXT NOT NULL DEFAULT (''),
    PRIMARY KEY (project_id, name),
    FOREIGN KEY (project_id) REFERENCES projects (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS people_names (
    name VARCHAR(768) COLLATE utf8mb4_unicode_ci PRIMARY KEY,
    person_id BIGINT NOT NULL,
    FOREIGN KEY (person_id) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;

CREATE TABLE IF NOT EXISTS login_links (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    hash VARBINARY(3072) NOT NULL UNIQUE,
    purpose LONGTEXT NOT NULL,
    created_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    used_at BIGINT,
    person_id BIGINT,
    made_by BIGINT,
    FOREIGN KEY (person_id) REFERENCES people (id),
    FOREIGN KEY (made_by) REFERENCES people (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COLLATE = utf8mb4_bin;
