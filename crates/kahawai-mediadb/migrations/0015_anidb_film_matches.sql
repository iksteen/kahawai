-- Re-evaluate existing unpinned movie copies that used a multi-entry AniDB
-- primary. A running claim retains its lease and observes the new generation.
UPDATE enrichment_jobs SET
 request_generation=request_generation+1,
 state=CASE WHEN state='done' THEN 'pending' ELSE state END,
 due_at=CASE WHEN state='done' THEN 0 ELSE due_at END
WHERE provider='anidb' AND item_id IN (
 SELECT a.item_id FROM metadata_assignments a
 JOIN provider_records r ON r.id=a.record_id
 WHERE a.manual=0 AND r.provider='anidb' AND r.namespace='anime'
 AND json_array_length(r.children_json)>1
 AND EXISTS(SELECT 1 FROM media_entries e WHERE e.item_id=a.item_id AND e.kind='movie')
);
