use emp_modules::aggregate_plan::BindingPlan;

#[test]
fn api2_repeated_index_leaves_later_ids_untouched() {
    let mut ids = [Some("first/model".into()), Some("second/model".into())];
    let mut candidate_ids = vec![0; 100_000];
    candidate_ids[2] = 1;
    let reply = BindingPlan {
        candidate_ids,
        rotate: false,
    };
    assert!(reply.take_ids(&mut ids).is_none());
    assert_eq!(ids, [None, Some("second/model".into())]);
}
