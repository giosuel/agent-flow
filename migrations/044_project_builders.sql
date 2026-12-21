-- A project uses any number of builders, and its agent only those (the owner, 2026-12-21, D-327:
-- "Let's just allow any number of builders and an optional description per builder for what it
-- can be used. The agents are then only allowed to use their assigned builders"). One of them is
-- where a job without --server goes. The project's one picked builder becomes its default.
CREATE TABLE project_builders (
    project_id BIGINT NOT NULL REFERENCES projects (id),
    server VARCHAR(255) NOT NULL,
    is_default BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, server)
);
INSERT INTO project_builders (project_id, server, is_default) SELECT project_id, server, 1 FROM project_build_server;
DROP TABLE project_build_server;
-- What a builder is for, in the owner's words, which agents read to choose; and its system as it
-- last said ("Linux", "Darwin"), so agents see it before the next probe.
ALTER TABLE build_servers ADD COLUMN description TEXT NOT NULL DEFAULT ('');
ALTER TABLE build_servers ADD COLUMN os TEXT NOT NULL DEFAULT ('');
