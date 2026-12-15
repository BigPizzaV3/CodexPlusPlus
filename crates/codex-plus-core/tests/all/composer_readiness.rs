#[test]
fn mixed_key_composer_recovers_stalled_native_home_reads() {
    super::ui_issue_regressions::run_inject_tests(&["composer-readiness.test.cjs"]);
}

#[test]
fn composer_recovery_is_loaded_before_the_renderer_and_runs_on_policy_sync() {
    let script = codex_plus_core::assets::injection_script(57321);
    let module = script
        .find("function createRecovery(")
        .expect("recovery module is bundled");
    let tick = script
        .find("window.__codexPlusComposerReadiness?.tick(client, officialUsagePolicy().unlockSend)")
        .expect("policy heartbeat drives recovery");
    assert!(module < tick);
}
