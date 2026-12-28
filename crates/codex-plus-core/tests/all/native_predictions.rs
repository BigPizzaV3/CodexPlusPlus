#[test]
fn native_predictions_rewriter_and_sampling_adapter_pass_renderer_tests() {
    super::ui_issue_regressions::run_inject_tests(&[
        "native-predictions.test.cjs",
        "native-predictions-rspack.test.cjs",
        "native-predictions-cache.test.cjs",
    ]);
}
