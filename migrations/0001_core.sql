CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE project (
    id         uuid PRIMARY KEY,
    name       text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- What leads to a project: a normalized Git remote (the same on every host) or a local path.
CREATE TABLE project_alias (
    kind       text NOT NULL CHECK (kind IN ('remote', 'path')),
    key        text NOT NULL,
    project_id uuid NOT NULL REFERENCES project (id),
    PRIMARY KEY (kind, key)
);

-- The remotes each directory of this host has had, to notice a new `origin`.
CREATE TABLE checkout (
    path       text NOT NULL,
    remote     text NOT NULL,
    first_seen timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (path, remote)
);

-- The identity of a memory. Everything that can be edited is in its revisions.
-- A forgotten memory keeps this row as its tombstone, so that nothing can bring the text back.
CREATE TABLE memory (
    id           uuid PRIMARY KEY,
    project_id   uuid REFERENCES project (id),
    scope        text NOT NULL CHECK (scope IN ('global', 'project', 'branch', 'session')),
    scope_key    text,
    created_at   timestamptz NOT NULL DEFAULT now(),
    forgotten_at timestamptz,
    CHECK ((scope = 'global') = (project_id IS NULL)),
    CHECK ((scope IN ('branch', 'session')) = (scope_key IS NOT NULL))
);
CREATE INDEX memory_project ON memory (project_id, scope);

CREATE TABLE revision (
    id         uuid PRIMARY KEY,
    memory_id  uuid NOT NULL REFERENCES memory (id),
    type       text NOT NULL,
    title      text NOT NULL,
    content    text NOT NULL,
    topic_key  text,
    pinned     boolean NOT NULL,
    review_at  timestamptz,
    expires_at timestamptz,
    source     jsonb NOT NULL,
    author     text NOT NULL,
    created_at timestamptz NOT NULL,
    -- Goes into the digest that the audit keeps, and is erased with the text.
    salt       uuid NOT NULL,
    -- Made from the text above for the search: its plain words, and their stems with weights.
    words      text NOT NULL,
    stems      tsvector NOT NULL,
    UNIQUE (memory_id, id)
);
CREATE INDEX revision_stems ON revision USING gin (stems);
CREATE INDEX revision_words ON revision USING gin (words gin_trgm_ops);

-- No reference on parent_id: a synchronized revision may arrive before its parent.
CREATE TABLE revision_parent (
    revision_id uuid NOT NULL REFERENCES revision (id) ON DELETE CASCADE,
    parent_id   uuid NOT NULL,
    PRIMARY KEY (revision_id, parent_id)
);

-- The revisions nobody has built on. More than one is an unresolved conflict.
CREATE TABLE memory_head (
    memory_id   uuid NOT NULL,
    revision_id uuid NOT NULL,
    PRIMARY KEY (memory_id, revision_id),
    FOREIGN KEY (memory_id, revision_id) REFERENCES revision (memory_id, id) ON DELETE CASCADE
);

-- What a revision means, to one model. Made from its text and can be made again.
CREATE TABLE embedding (
    revision_id uuid NOT NULL REFERENCES revision (id) ON DELETE CASCADE,
    model       text NOT NULL,
    meaning     vector(384) NOT NULL,
    PRIMARY KEY (revision_id, model)
);

-- Imported memories that the write gate would refuse, until the owner decides. The search never looks here.
-- Without its record a row says that the owner has decided, so that the next import does not ask again.
CREATE TABLE quarantine (
    id         uuid PRIMARY KEY,
    memory_id  uuid NOT NULL,
    -- JSON as text: jsonb cannot hold every string.
    record     text,
    reason     text NOT NULL,
    message    text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX quarantine_memory ON quarantine (memory_id);

CREATE TABLE principal (
    id         uuid PRIMARY KEY,
    name       text NOT NULL UNIQUE,
    -- None for another host, which shows its key instead.
    token_hash text UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz
);

-- The area is `all`, `global` or the id of a project.
CREATE TABLE access_grant (
    principal_id uuid NOT NULL REFERENCES principal (id),
    area         text NOT NULL,
    level        text NOT NULL CHECK (level IN ('read', 'write')),
    PRIMARY KEY (principal_id, area)
);

-- Another host with a LAMS of its own. Its grants say what it gets (read) and what is taken from it (write).
CREATE TABLE peer (
    principal_id    uuid PRIMARY KEY REFERENCES principal (id),
    -- Of its certificate. None until it has used its code.
    fingerprint     text UNIQUE,
    -- None when it is the other one that calls.
    url             text,
    code_hash       text UNIQUE,
    code_expires_at timestamptz,
    last_contact_at timestamptz,
    last_sync_at    timestamptz,
    last_error      text
);

-- How far two hosts have read each other's logs. A place in a log is a number and the hash there: after a restored
-- backup the number may come again, the hash does not.
CREATE TABLE peer_cursor (
    principal_id uuid NOT NULL REFERENCES peer (principal_id),
    -- `global` or the id of a project.
    area         text NOT NULL,
    -- What we have of its log, and how many changes it had after that.
    read_seq     bigint NOT NULL DEFAULT 0,
    read_hash    text NOT NULL DEFAULT '',
    read_left    bigint NOT NULL DEFAULT 0,
    -- What it has of ours.
    given_seq    bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (principal_id, area)
);

-- Memories of a peer that could not be taken. They are kept there only.
CREATE TABLE peer_refusal (
    principal_id uuid NOT NULL REFERENCES peer (principal_id),
    memory_id    uuid NOT NULL,
    -- Settled when all of them are here after all, unless one is here and says something else.
    revisions    uuid[] NOT NULL,
    differs      boolean NOT NULL,
    code         text NOT NULL,
    message      text NOT NULL,
    at           timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_id, memory_id)
);

-- No references: an entry outlives what it tells about. No texts of memories, for the same reason.
CREATE TABLE audit (
    seq          bigint PRIMARY KEY,
    at           timestamptz NOT NULL,
    actor        text NOT NULL,
    principal_id uuid,
    action       text NOT NULL,
    result       text NOT NULL,
    subject      text,
    project_id   uuid,
    memory_id    uuid,
    revision_id  uuid,
    previous     uuid[] NOT NULL,
    digest       text,
    hash         text NOT NULL
);
-- The log is also what other hosts read the changes from.
CREATE INDEX audit_project ON audit (project_id, seq);

-- One row: the end of the chain. Its lock puts the writers of the log in a line.
CREATE TABLE audit_head (
    one  boolean PRIMARY KEY DEFAULT true CHECK (one),
    seq  bigint NOT NULL,
    hash text NOT NULL
);
INSERT INTO audit_head (seq, hash) VALUES (0, '');
