SELECT retry.request_id FROM main.call_records AS retry
WHERE retry.operation={prior}.operation
  AND CAST(CASE WHEN json_valid(retry.facts)
      THEN json_extract(retry.facts,'$.continuation_recovery_from') END AS TEXT)={prior}.request_id
  AND retry.state='completed'
  AND json_extract(retry.facts,'$.caller_id') IS json_extract({prior}.facts,'$.caller_id')
ORDER BY retry.finished_at DESC,retry.request_id DESC LIMIT 1
