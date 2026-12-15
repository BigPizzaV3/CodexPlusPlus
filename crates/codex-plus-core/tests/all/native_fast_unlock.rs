#[test]
fn native_fast_unlock_preserves_requirements_and_existing_auth_paths() {
    super::ui_issue_regressions::run_inject_tests(&["native-fast-unlock.test.cjs"]);
}
