SELECT gen_random_uuid() AS r, gen_random_uuid() AS e \gset
BEGIN;
UPDATE node_counter SET seq=seq+1 RETURNING seq \gset
INSERT INTO revision(id,memory_id,title,content) SELECT :'r', id, 'crash', repeat('x',(random()*3000)::int) FROM memory ORDER BY id OFFSET :c LIMIT 1;
UPDATE memory SET head_revision=:'r', updated_at=now() WHERE id=(SELECT memory_id FROM revision WHERE id=:'r');
INSERT INTO sync_op SELECT :'e', md5('n')::uuid, :seq, NULL, memory_id, 'revise', jsonb_build_object('rev',id) FROM revision WHERE id=:'r';
COMMIT;
SELECT 'ack', :'e';
