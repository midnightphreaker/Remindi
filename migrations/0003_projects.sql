ALTER TABLE remindi ADD COLUMN removed_at TEXT
    CHECK (removed_at IS NULL OR state IN ('cancelled', 'completed'));

CREATE TABLE projects (
    owner_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    PRIMARY KEY (owner_id, project_id)
) STRICT, WITHOUT ROWID;

INSERT INTO projects SELECT DISTINCT owner_id, project_id FROM remindi;

-- MCP clients can continue to create a project implicitly.
CREATE TRIGGER register_project AFTER INSERT ON remindi
BEGIN
    INSERT INTO projects VALUES (NEW.owner_id, NEW.project_id)
    ON CONFLICT DO NOTHING;
END;
