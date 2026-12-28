PREPARE h(uuid[],text,vector,int) AS
WITH allowed AS (SELECT id,type,pinned,updated_at FROM memory WHERE project_id=ANY($1) AND status='active' AND (expires_at IS NULL OR expires_at>now())),
q AS (SELECT websearch_to_tsquery('english',$2)||websearch_to_tsquery('russian',$2)||websearch_to_tsquery('simple',$2) tq),
l AS (SELECT d.memory_id, row_number() OVER (ORDER BY ts_rank_cd(d.tsv,q.tq) DESC, d.memory_id) rn FROM search_doc d JOIN allowed a ON a.id=d.memory_id, q WHERE d.tsv @@ q.tq ORDER BY rn LIMIT 50),
t AS (SELECT d.memory_id, row_number() OVER (ORDER BY word_similarity($2,d.title) DESC, d.memory_id) rn FROM search_doc d JOIN allowed a ON a.id=d.memory_id WHERE $2 <% d.title ORDER BY rn LIMIT 50),
v AS (SELECT e.memory_id, row_number() OVER (ORDER BY e.vec <=> $3, e.memory_id) rn FROM embedding e JOIN allowed a ON a.id=e.memory_id WHERE e.model='m1' ORDER BY rn LIMIT 50),
f AS (SELECT memory_id, sum(1.0/(60+rn)) s FROM (SELECT * FROM l UNION ALL SELECT * FROM t UNION ALL SELECT * FROM v) x GROUP BY memory_id)
SELECT a.type, left(d.title,40), round(f.s,5), ts_headline('english',d.content,(SELECT tq FROM q),'MaxWords=8,MinWords=3') FROM f JOIN allowed a ON a.id=f.memory_id JOIN search_doc d ON d.memory_id=f.memory_id ORDER BY f.s DESC, f.memory_id LIMIT $4;
EXECUTE h(ARRAY[:p8],'token refresh',:'qv',10);
