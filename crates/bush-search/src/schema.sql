CREATE TABLE documents (
    id INTEGER PRIMARY KEY,
    source_key TEXT NOT NULL UNIQUE,
    source_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN (
        'user', 'assistant', 'tool_call', 'owner_log', 'wb_msg',
        'memory', 'kb', 'glossary'
    )),
    scope TEXT NOT NULL CHECK (scope IN ('fleet', 'owner_log')),
    host TEXT NOT NULL,
    thread TEXT,
    repo TEXT,
    path_or_link TEXT NOT NULL,
    authored_at_ms INTEGER,
    text TEXT NOT NULL
) STRICT;

CREATE INDEX documents_source ON documents(source_id, scope);

CREATE TABLE source_cursors (
    source_id TEXT NOT NULL,
    host TEXT NOT NULL,
    source_kind TEXT NOT NULL CHECK (source_kind IN (
        'transcript', 'owner_log', 'wb_msg', 'memory', 'memory_policy', 'kb'
    )),
    scope TEXT NOT NULL CHECK (scope IN ('fleet', 'owner_log')),
    received_cursor TEXT,
    received_at_ms INTEGER,
    indexed_cursor TEXT,
    indexed_at_ms INTEGER,
    state TEXT NOT NULL CHECK (state IN ('pending', 'ready', 'unavailable')),
    PRIMARY KEY (source_id, scope)
) STRICT;

CREATE TABLE glossary_aliases (
    alias TEXT NOT NULL,
    target TEXT NOT NULL,
    PRIMARY KEY (alias, target)
) STRICT;

CREATE TABLE query_stats (
    hour_start_ms INTEGER NOT NULL,
    scope TEXT NOT NULL CHECK (scope IN ('fleet', 'fleet_and_owner_log')),
    latency_ms INTEGER NOT NULL CHECK (latency_ms >= 0),
    queries INTEGER NOT NULL CHECK (queries > 0),
    zero_results INTEGER NOT NULL CHECK (zero_results BETWEEN 0 AND queries),
    PRIMARY KEY (hour_start_ms, scope, latency_ms)
) STRICT;

CREATE VIRTUAL TABLE documents_fleet_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);

CREATE VIRTUAL TABLE documents_fleet_memory_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);

CREATE VIRTUAL TABLE documents_owner_log_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);
