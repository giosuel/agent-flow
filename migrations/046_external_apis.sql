-- External APIs (the owner, 2027-01-02, D-339, D-340: keys "managed in a similar fashion like build
-- machines. Registered via settings and access control per project … logged everytime"): AgentFlow
-- keeps each service's key and passes agents' calls on, so no agent ever gets a key.
CREATE TABLE external_apis (
    -- Used in the address agents call: /ext/<name>/…
    name VARCHAR(255) NOT NULL PRIMARY KEY,
    title TEXT NOT NULL,
    -- The only place the key is ever sent to.
    base_url TEXT NOT NULL,
    -- How the key goes with a call: header, bearer or query; and the header's or parameter's name.
    key_in VARCHAR(16) NOT NULL,
    key_name VARCHAR(255) NOT NULL,
    -- Encrypted like the GitHub tokens (src/secrets.rs).
    sealed_key TEXT NOT NULL,
    key_at BIGINT NOT NULL,
    -- What it's for and the owner's rules, which agents read before they call.
    description TEXT NOT NULL DEFAULT (''),
    -- Calls a day (UTC) for each project; NULL: no limit.
    daily_limit BIGINT,
    -- Allowed paths, one per line, a * at the end for everything below; '': every path.
    paths TEXT NOT NULL DEFAULT (''),
    -- When the service last answered 401 to this key; NULL once a call works again.
    refused_at BIGINT,
    created_at BIGINT NOT NULL
);
-- Which projects' agents may use it (ticked in each project's Settings).
CREATE TABLE project_external_apis (
    project_id BIGINT NOT NULL REFERENCES projects (id),
    api VARCHAR(255) NOT NULL,
    PRIMARY KEY (project_id, api)
);
-- An agent asking for one, with its reason, until the owner answers.
CREATE TABLE external_api_requests (
    project_id BIGINT NOT NULL REFERENCES projects (id),
    api VARCHAR(255) NOT NULL,
    reason TEXT NOT NULL,
    at BIGINT NOT NULL,
    PRIMARY KEY (project_id, api)
);
-- Calls passed on, per project and day (days since 1970 in UTC), for the limit.
CREATE TABLE external_api_calls (
    api VARCHAR(255) NOT NULL,
    project_id BIGINT NOT NULL REFERENCES projects (id),
    day BIGINT NOT NULL,
    calls BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (api, project_id, day)
);
