//! Exercise real WS forwarding, continuation, accounting and replay limits.
use super::*;

fn input() -> Value {
    json!([
        {"type":"additional_tools","id":"at_client","role":"developer","tools":[]},
        {"type":"message","id":"msg_client","role":"user","content":[{"type":"input_text","text":"synthetic task"}]},
        {"type":"reasoning","id":"rs_native","encrypted_content":"synthetic-ciphertext"},
        {"type":"function_call","id":"fc_native","call_id":"fixture-call","name":"fixture","arguments":"{}"},
        {"type":"function_call_output","id":"fco_native","call_id":"fixture-call","output":"synthetic result"},
        {"type":"item_reference","id":"msg_reference"},
        {"type":"message","id":"msg_opaque","role":"assistant"}
    ])
}

#[test]
fn inline_ids_preserve_unrelated_errors_and_never_loop_or_replay_started_responses() {
    for message in INLINE_ID_ERRORS {
        for (fault, expected_attempts, items) in [
            (Fault::RejectInlineIds(message), 1, input()),
            (
                Fault::RejectAllInputs("another unsupported input"),
                1,
                input(),
            ),
            (Fault::RejectAfterCreated(message), 1, input()),
            (
                Fault::RejectAllInputs(message),
                1,
                json!([{"type":"item_reference","id":"msg_reference"}]),
            ),
        ] {
            let upstream = Upstream::with_fault(1024 * 1024, fault);
            let (_directory, server, model) = server(&upstream, false);
            let mut client = connect(&server, "inline-replay-limit-fixture");
            let terminal = turn(
                &mut client,
                &json!({"type":"response.create","model":model,"input":items}),
            );
            assert_eq!(terminal["error"]["code"], "unsupported_parameter");
            client.close();
            server.shutdown().unwrap();
            let stats = upstream.traffic.lock().unwrap();
            assert_eq!(stats.inline_rejections, expected_attempts);
            assert!(stats.generated_hashes.is_empty());
        }
    }
}
