CREATE INDEX emb_hnsw ON embedding USING hnsw (vec vector_cosine_ops);
SET enable_seqscan=off;
SELECT count(*) FROM (SELECT memory_id FROM embedding ORDER BY vec <=> :'qv' LIMIT 3) x;
RESET enable_seqscan;
INSERT INTO embedding SELECT memory_id,'m2',vec FROM embedding WHERE memory_id=md5('m1')::uuid AND model='m1';
UPDATE embedding SET model='m3' WHERE memory_id=md5('m1')::uuid AND model='m2';
DELETE FROM embedding WHERE model='m3';
DROP INDEX emb_hnsw;
