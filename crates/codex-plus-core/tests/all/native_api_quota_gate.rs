#[test]
fn native_api_quota_gate_preserves_publication_and_restores_official_usage() {
    super::ui_issue_regressions::run_inject_tests(&["native-api-quota-gate.test.cjs"]);
}
