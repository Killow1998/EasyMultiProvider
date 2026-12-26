WITH page AS MATERIALIZED (
    SELECT request_id,operation,started_at,state FROM temp.cached_rows
    WHERE {predicate} ORDER BY started_at DESC,request_id DESC,operation LIMIT ? OFFSET ?
)
SELECT json(source.facts),source.delivery,
    (SELECT json_object('cost_nanos',cost_nanos,'price_issue',price_issue,'price_key',price_key)
     FROM accounted_usage WHERE id=json_extract(source.facts,'$.usage_event_id') LIMIT 1),
    page.state,
    CASE WHEN page.state='recovery_required' THEN ({recovery}) END
FROM page JOIN (SELECT * FROM {details}) AS source USING(request_id,operation)
ORDER BY page.started_at DESC,page.request_id DESC,page.operation
