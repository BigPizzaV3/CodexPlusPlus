#[test]
fn native_plugin_navigation_has_one_entry_and_preserves_market_adapter() {
    super::ui_issue_regressions::run_inject_tests(&[
        "plugin-market-navigation.test.cjs",
        "plugin-market-adapter.test.cjs",
    ]);
}
