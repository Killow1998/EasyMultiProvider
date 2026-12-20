WITH normalized AS MATERIALIZED (
    SELECT * FROM {} WHERE started_at>=?1 AND started_at<?2
)
SELECT request_id,operation,started_at,provider_id,account_id,model_id,session_id,state,
    json_extract(facts,'$.input_tokens') AS input_tokens,
    json_extract(facts,'$.output_tokens') AS output_tokens,
    CASE WHEN json_type(facts,'$.cached_input_tokens')='integer' THEN json_extract(facts,'$.cached_input_tokens') END AS cached_input_tokens,
    json_extract(facts,'$.duration_ms') AS duration_ms,
    json_extract(facts,'$.first_content_ms') AS first_content_ms,
    json_extract(facts,'$.generation_tokens_per_second') AS generation_tokens_per_second,
    json_extract(facts,'$.upstream_model') AS upstream_model,
    json_extract(facts,'$.speed_mode') AS speed_mode,
    json_extract(facts,'$.requested_effort') AS requested_effort,
    json_extract(facts,'$.reported_effort') AS reported_effort,
    json_extract(facts,'$.usage_category') AS usage_category,
    json_extract(facts,'$.session_kind') AS session_kind,
    CASE WHEN state='failed' THEN COALESCE(json_extract(facts,'$.error_origin'),json_extract(delivery,'$.error_origin'),'unknown') END AS origin,
    CASE WHEN state='failed' THEN COALESCE(
        json_extract(facts,'$.error_code'),json_extract(delivery,'$.error_code'),
        json_extract(facts,'$.failure_reason'),json_extract(facts,'$.error_class'),'unknown') END AS code,
    CASE WHEN state='failed' THEN json_extract(facts,'$.status') END AS status
FROM normalized
