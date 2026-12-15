#[test]
fn external_api_quota_gate_keeps_external_relay_policy() {
    super::ui_issue_regressions::run_inject_tests(&["api-quota-gate.test.cjs"]);
}
