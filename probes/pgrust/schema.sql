-- Representative schema for the pgrust probes; not the final LAMS schema. Needs -v N=<memories>.
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE EXTENSION IF NOT EXISTS pgcrypto;
CREATE TABLE project (id uuid PRIMARY KEY, name text NOT NULL, replicate boolean NOT NULL DEFAULT false);
CREATE TABLE memory (
  id uuid PRIMARY KEY, project_id uuid REFERENCES project(id), scope text NOT NULL CHECK (scope IN ('global','project','branch','session')),
  scope_key text, type text NOT NULL, status text NOT NULL DEFAULT 'active', topic_key text, pinned boolean NOT NULL DEFAULT false,
  head_revision uuid, expires_at timestamptz, updated_at timestamptz NOT NULL DEFAULT now(), meta jsonb NOT NULL DEFAULT '{}');
CREATE TABLE revision (
  id uuid PRIMARY KEY, memory_id uuid NOT NULL REFERENCES memory(id) ON DELETE CASCADE, title text NOT NULL, content text NOT NULL,
  source jsonb NOT NULL DEFAULT '{}', created_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE revision_parent (revision_id uuid REFERENCES revision(id) ON DELETE CASCADE, parent_id uuid NOT NULL, PRIMARY KEY (revision_id,parent_id));
CREATE TABLE search_doc (
  memory_id uuid PRIMARY KEY REFERENCES memory(id) ON DELETE CASCADE, title text NOT NULL, content text NOT NULL, idents text NOT NULL DEFAULT '',
  tsv tsvector GENERATED ALWAYS AS (
    setweight(to_tsvector('simple', title||' '||idents),'A') || setweight(to_tsvector('english', title||' '||content),'B') || setweight(to_tsvector('russian', title||' '||content),'B')) STORED);
CREATE TABLE embedding (memory_id uuid REFERENCES memory(id) ON DELETE CASCADE, model text, vec vector(384) NOT NULL, PRIMARY KEY (memory_id, model));
CREATE TABLE sync_op (event_id uuid PRIMARY KEY, origin_node uuid NOT NULL, origin_seq bigint NOT NULL, project_id uuid, memory_id uuid, kind text NOT NULL, payload jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), UNIQUE (origin_node, origin_seq));
CREATE TABLE node_counter (id boolean PRIMARY KEY DEFAULT true CHECK (id), seq bigint NOT NULL);
INSERT INTO node_counter VALUES (true,0);
CREATE TABLE job (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, kind text, memory_id uuid, run_at timestamptz NOT NULL DEFAULT now(), attempts int NOT NULL DEFAULT 0, locked_until timestamptz);
CREATE INDEX ON search_doc USING gin (tsv);
CREATE INDEX ON search_doc USING gin (title gin_trgm_ops);
CREATE INDEX ON search_doc USING gin (idents gin_trgm_ops);
CREATE INDEX ON memory (project_id, scope, status);
CREATE UNIQUE INDEX ON memory (project_id, topic_key) WHERE topic_key IS NOT NULL AND status='active';
CREATE INDEX ON memory USING gin (meta jsonb_path_ops);
CREATE INDEX ON revision (memory_id, created_at);
CREATE INDEX ON sync_op (project_id, origin_node, origin_seq);
\echo -- deterministic data
INSERT INTO project SELECT md5('p'||g)::uuid, 'proj'||g, g%2=0 FROM generate_series(1,20) g;
INSERT INTO memory(id,project_id,scope,type,pinned,updated_at,meta) SELECT md5('m'||g)::uuid, md5('p'||(g%20+1))::uuid,'project',(ARRAY['decision','bugfix','discovery','convention'])[g%4+1], g%97=0, '2026-01-01'::timestamptz+g*interval '1 min', jsonb_build_object('n',g,'branch','b'||g%5) FROM generate_series(1,:N) g;
INSERT INTO revision(id,memory_id,title,content) SELECT md5('r'||g)::uuid, md5('m'||g)::uuid, (ARRAY['Fix race in session token refresh','Исправлена гонка при обновлении токена','Deadlock in connection pool','Соглашение об именовании таблиц','Retry with exponential backoff'])[g%5+1]||' #'||g, (ARRAY['The refresh_access_token() call was not idempotent','Блокировки удерживались между запросами к базе данных','src/db/pool.rs acquires two locks','Используем snake_case для колонок','jitter prevents thundering herd'])[(g/5)%5+1]||' item '||g FROM generate_series(1,:N) g;
UPDATE memory m SET head_revision=r.id FROM revision r WHERE r.memory_id=m.id;
INSERT INTO search_doc(memory_id,title,content,idents) SELECT memory_id,title,content, CASE WHEN content LIKE '%refresh_%' THEN 'refresh_access_token' WHEN content LIKE '%pool.rs%' THEN 'src/db/pool.rs' ELSE '' END FROM revision;
INSERT INTO embedding SELECT md5('m'||g)::uuid,'m1',(SELECT array_agg(sin(g*i*0.37)::real ORDER BY i) FROM generate_series(1,384) i)::vector FROM generate_series(1,:N) g;
SELECT (SELECT count(*) FROM memory),(SELECT count(*) FROM revision),(SELECT count(*) FROM search_doc),(SELECT count(*) FROM embedding);
INSERT INTO sync_op SELECT md5('e'||g)::uuid, md5('n'||g%3)::uuid, g, md5('p'||(g%20+1))::uuid, md5('m'||g)::uuid,'revise','{}','2026-01-01' FROM generate_series(1,(SELECT count(*) FROM memory)) g ON CONFLICT DO NOTHING;
INSERT INTO revision(id,memory_id,title,content) SELECT md5('c'||g||'-'||k)::uuid, md5('m'||g)::uuid,'child','c' FROM generate_series(10,400,10) g, generate_series(1,2) k;
INSERT INTO revision_parent SELECT md5('c'||g||'-'||k)::uuid, md5('r'||g)::uuid FROM generate_series(10,400,10) g, generate_series(1,2) k;
INSERT INTO job(kind,memory_id) SELECT 'embed',id FROM memory ORDER BY id LIMIT 3000;
ANALYZE;
