-- Test-only append-only store shared by the two hosts.
CREATE TABLE saves (
    run_key TEXT NOT NULL,
    expected INTEGER NOT NULL,
    revision INTEGER NOT NULL CHECK (revision = expected + 1),
    snapshot TEXT NOT NULL CHECK (json_valid(snapshot)),
    PRIMARY KEY (run_key, revision)
);
CREATE TRIGGER compare_and_swap BEFORE INSERT ON saves BEGIN
    SELECT RAISE(IGNORE) WHERE EXISTS (
        SELECT 1 FROM saves WHERE run_key = NEW.run_key
        AND revision = NEW.revision AND snapshot = NEW.snapshot
        AND revision = (SELECT max(revision) FROM saves WHERE run_key = NEW.run_key)
    );
    SELECT RAISE(ABORT, 'checkpoint conflict') WHERE NEW.expected !=
        (SELECT coalesce(max(revision), 0) FROM saves WHERE run_key = NEW.run_key);
END;

CREATE TABLE launches (operation TEXT, attempt TEXT, previous_metadata TEXT);
-- Deliberately no uniqueness constraint: a duplicate effect must be observable.
CREATE TABLE effects (operation TEXT, attempt TEXT, receipt INTEGER);
