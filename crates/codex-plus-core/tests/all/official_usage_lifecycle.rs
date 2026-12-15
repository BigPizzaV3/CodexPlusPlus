#[test]
fn official_usage_policy_lifecycle_preserves_native_state() {
    super::ui_issue_regressions::run_inject_tests(&["official-usage-lifecycle.test.cjs"]);
}
