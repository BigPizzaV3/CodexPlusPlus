//! 拓展一键发布：发布前检查、版本号、README 与打包，以及用假 gh + 本地裸仓库跑通的完整发布。

use codex_plus_core::extension_publish::{Publisher, PublishOptions, build_archive, check, check_draft, generate_readme};
use codex_plus_core::user_scripts::UserScriptManager;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

fn manager(root: &Path) -> UserScriptManager {
    UserScriptManager::new(root.join("builtin"), root.join("user_scripts"), root.join("user_scripts.json"))
}

fn write_package(root: &Path, id: &str, manifest: Value, files: &[(&str, &str)]) {
    let dir = root.join("user_scripts").join(id);
    fs::create_dir_all(&dir).unwrap();
    let mut manifest = manifest;
    manifest["id"] = json!(id);
    fs::write(dir.join("codexpp.json"), serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    for (path, content) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
}

fn good_manifest() -> Value {
    json!({ "name": "字数统计", "description": "统计输入框字数", "version": "1.0.0", "renderer": "main.js",
        "hooks": { "PreToolUse": [{ "matcher": "^Bash$", "script": "hooks/guard.mjs" }] } })
}

#[test]
fn preflight_checks_declared_entry_versions_without_editing_source() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    let source = "// @version 0.9.1\nconst VERSION = '0.9.1';";
    let mut manifest = good_manifest();
    manifest["renderer"] = json!(["./main.js", "missing.js"]);
    write_package(root, "notes", manifest, &[("main.js", source), ("dep.js", "// @version 0.8.1")]);
    let report = check(&manager, root, "notes").unwrap();
    assert!(report.errors.iter().any(|s| s.contains("missing.js")));
    assert_eq!(report.warnings.iter().filter(|s| s.contains("0.9.1")).count(), 1);
    assert!(!report.warnings.iter().any(|s| s.contains("0.8.1")));
    assert_eq!(fs::read_to_string(manager.user_dir().join("notes/main.js")).unwrap(), source);
}

#[test]
fn checks_manifest_secrets_and_package_shape() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    write_package(root, "clean", good_manifest(), &[("main.js", "codexPlus.extension(() => {});"), ("hooks/guard.mjs", "export default () => null;")]);
    let report = check(&manager, root, "clean").unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!report.has_readme && !report.has_license);
    assert_eq!(report.suggested_repo_name, "codexpp-clean");

    let fake_key = format!("const KEY = \"sk-{}\";", "a".repeat(40));
    write_package(root, "leaky", json!({ "name": "漏密钥", "description": "x", "version": "1.0", "config": { "token": { "type": "string", "secret": true, "default": "abc" } } }), &[
        ("main.js", fake_key.as_str()),
        (".env", "TOKEN=1"),
        ("certs/server.pem", "x"),
    ]);
    let report = check(&manager, root, "leaky").unwrap();
    let errors = report.errors.join("\n");
    assert!(errors.contains("不是 x.y.z"), "{errors}");
    assert!(errors.contains("配置项 token 标了 secret"), "{errors}");
    assert!(errors.contains("疑似密钥"), "{errors}");
    let hits = report.secrets.iter().map(|hit| (hit.file.as_str(), hit.line)).collect::<Vec<_>>();
    assert!(hits.contains(&("main.js", 1)) && hits.contains(&(".env", 0)) && hits.contains(&("certs/server.pem", 0)), "{hits:?}");
    assert!(!serde_json::to_string(&report).unwrap().contains("aaaaaaaa"), "不回传命中内容");

    // dsh 配套包、单文件脚本不能发布。
    write_package(root, "dsh-companion", good_manifest(), &[("dsh-bridge.json", "{}")]);
    assert!(check(&manager, root, "dsh-companion").unwrap_err().to_string().contains("dsh"));
    fs::write(root.join("user_scripts/single.js"), "// 单文件").unwrap();
    assert!(check(&manager, root, "single").is_err());
    fs::write(root.join("user_scripts/clean/codexpp.json"), r#"{"id":"other"}"#).unwrap();
    assert!(check(&manager, root, "clean").unwrap_err().to_string().contains("不一致"));
}

#[test]
fn publish_target_tracks_current_source_and_account_while_preserving_legacy_records() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    fs::write(root.join("extension_publish.json"), r#"{"notes":{"repo":"Alice/my-notes"}}"#).unwrap();
    let mut manifest = good_manifest();
    write_package(root, "notes", manifest.clone(), &[]);
    let old = check(&manager, root, "notes").unwrap().for_account("alice");
    assert_eq!(old.published_repo.as_deref(), Some("Alice/my-notes"));
    assert_eq!(old.suggested_repo_name, "my-notes");
    let switched = old.for_account("bob");
    assert_eq!(switched.published_repo, None);
    assert_eq!(switched.suggested_repo_name, "codexpp-notes");

    manifest["repository"] = json!("https://github.com/bob/other.git/");
    write_package(root, "notes", manifest, &[]);
    let current = check(&manager, root, "notes").unwrap();
    assert_eq!(current.published_repo, None);
    let foreign = current.clone().for_account("alice");
    assert_eq!(foreign.published_repo, None);
    assert_eq!(foreign.suggested_repo_name, "codexpp-notes");
    let owner = current.for_account("BOB");
    assert_eq!(owner.published_repo.as_deref(), Some("bob/other"));
    assert_eq!(owner.suggested_repo_name, "other");
}

#[test]
fn checking_a_draft_never_writes_files_and_reports_media_and_license_separately() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    let mut manifest = good_manifest();
    manifest["version"] = json!("not-versioned");
    manifest["screenshots"] = json!(["", "assets/demo.png"]);
    write_package(root, "notes", manifest.clone(), &[("assets/demo.png", "demo"), ("main.js", "// ok"), ("hooks/guard.mjs", "// ok")]);
    let directory = manager.user_dir().join("notes");
    let original = fs::read(directory.join("codexpp.json")).unwrap();
    let checked = check_draft(&manager, root, "notes").unwrap();
    assert!(checked.errors.is_empty() && checked.warnings.is_empty());
    assert!(checked.has_screenshots && !checked.has_preview && !checked.has_license);
    assert_eq!(checked.preview, "");
    assert_eq!(checked.version, "not-versioned");
    assert!(check(&manager, root, "notes").unwrap().errors.join("").contains("版本号"));
    assert_eq!(fs::read(directory.join("codexpp.json")).unwrap(), original);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 4);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);

    manifest["preview"] = json!("./assets/cover.png");
    manifest["screenshots"] = json!([null, "  "]);
    write_package(root, "notes", manifest.clone(), &[("LICENSE", "MIT"), ("README.zh-CN.md", "# notes"), ("assets/cover.png", "cover")]);
    let checked = check_draft(&manager, root, "notes").unwrap();
    assert!(checked.has_preview && checked.has_license && checked.has_readme && !checked.has_screenshots);
    assert_eq!(checked.preview, "assets/cover.png");
    assert_eq!(serde_json::to_value(checked).unwrap()["hasScreenshots"], false);

    manifest["preview"] = json!("assets/missing.png");
    manifest["screenshots"] = json!(["assets/absent.jpg", "assets/absent.jpg"]);
    write_package(root, "notes", manifest.clone(), &[]);
    let checked = check_draft(&manager, root, "notes").unwrap();
    assert!(!checked.has_preview && !checked.has_screenshots);
    assert_eq!(checked.errors.len(), 2);
    assert!(checked.errors[0].contains("preview") && checked.errors[0].contains("assets/missing.png"));
    assert!(checked.errors[1].contains("screenshots") && checked.errors[1].contains("assets/absent.jpg"));
    manifest["preview"] = json!("https://raw.githubusercontent.com/alice/notes/main/assets/cover.png");
    manifest["screenshots"] = json!(["https://example.org/foreign.png", "assets/demo.png"]);
    write_package(root, "notes", manifest, &[]);
    let checked = check_draft(&manager, root, "notes").unwrap();
    assert!(checked.has_preview && checked.has_screenshots);
    assert_eq!(checked.errors.len(), 1);
    assert!(checked.errors[0].contains("https://example.org/foreign.png"));
}

#[test]
fn invalid_or_stale_drafts_fail_before_accessing_github() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    write_package(root, "notes", good_manifest(), &[("main.js", "// ok"), ("hooks/guard.mjs", "// ok")]);
    let original = fs::read(manager.user_dir().join("notes/codexpp.json")).unwrap();
    let publisher = Publisher {
        gh: root.join("unused-gh"), git: root.join("unused-git"), config_dir: root.to_owned(),
        remote_template: String::new(), git_env: Vec::new(),
    };
    let mut options: PublishOptions = serde_json::from_value(json!({
        "id": "notes", "repoName": "codexpp-notes", "account": "tester", "publishedRepo": null,
        "baseVersion": "1.0.0", "version": "1.0.1", "license": "none", "generateReadme": true,
    })).unwrap();
    for version in ["", "1.2", "1.2.3.4", "1.2.3-../other", "1.2.3-a b", "1.2.3-01", "01.2.3", "1.2.3+abc+def", "1.2.3+abc..def"] {
        options.version = version.into();
        let result = publisher.publish(&manager, "notes", &options);
        assert_eq!(result["ok"], false, "{version}");
        assert!(result["error"].as_str().unwrap().contains("语义化版本"), "{result}");
    }
    options.version = "1.2.3-beta.1+build.01".into();
    options.base_version = "0.9.0".into();
    let result = publisher.publish(&manager, "notes", &options);
    assert!(result["error"].as_str().unwrap().contains("本地版本已变更"), "{result}");
    assert_eq!(fs::read(manager.user_dir().join("notes/codexpp.json")).unwrap(), original);
    assert!(!root.join("extension_publish.json").exists());

    let mut missing = good_manifest();
    missing["backend"] = json!({"script": "missing.mjs"});
    write_package(root, "notes", missing, &[]);
    options.base_version = "1.0.0".into();
    assert!(check_draft(&manager, root, "notes").unwrap().errors.join("").contains("missing.mjs"));
    let result = publisher.publish(&manager, "notes", &options);
    assert!(result["error"].as_str().unwrap().contains("missing.mjs"), "{result}");
    assert_eq!(result["steps"].as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn packaged_mcp_command_keeps_executable_bits_through_installation() {
    use std::os::unix::fs::PermissionsExt;
    use codex_plus_core::extension_discovery::extract_package;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    let mut manifest = good_manifest();
    manifest["mcpServers"] = json!({ "example": { "command": "${extensionDir}/bin/example" } });
    write_package(root, "notes", manifest, &[
        ("main.js", "// ok"), ("hooks/guard.mjs", "// ok"), ("bin/example", "#!/bin/sh\nexit 0\n")
    ]);
    let source = manager.user_dir().join("notes");
    assert!(check(&manager, root, "notes").unwrap().errors.join("").contains("执行权限"));
    fs::set_permissions(source.join("bin/example"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(check(&manager, root, "notes").unwrap().errors.is_empty());
    let archive = root.join("pkg.zip");
    build_archive(&source, &archive).unwrap();
    let target = root.join("installed");
    extract_package(&fs::read(archive).unwrap(), "notes", &target).unwrap();
    assert_eq!(target.join("main.js").metadata().unwrap().permissions().mode() & 0o111, 0);
    assert_eq!(target.join("bin/example").metadata().unwrap().permissions().mode() & 0o111, 0o111);
    assert!(std::process::Command::new(target.join("bin/example")).status().unwrap().success());
}

#[test]
fn builds_readme_and_archive() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    write_package(root, "word-count", good_manifest(), &[("main.js", "x"), ("hooks/guard.mjs", "y")]);
    let manifest: Value = serde_json::from_slice(&fs::read(manager.user_dir().join("word-count/codexpp.json")).unwrap()).unwrap();

    let readme = generate_readme(&manifest, "alice/codexpp-word-count");
    assert!(readme.starts_with("# 字数统计") && readme.contains("PreToolUse") && readme.contains("alice/codexpp-word-count/releases"));

    let archive = root.join("pkg.zip");
    build_archive(&root.join("user_scripts/word-count"), &archive).unwrap();
    let mut zip = zip::ZipArchive::new(fs::File::open(&archive).unwrap()).unwrap();
    let mut names = (0..zip.len()).map(|index| zip.by_index(index).unwrap().name().to_string()).collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["codexpp.json", "hooks/guard.mjs", "main.js"], "压缩包根目录就是包根目录");
}

/// 假 gh：repo create 建本地裸仓库，独立记录已创建的 Release。
#[cfg(unix)]
fn fake_gh(dir: &Path, remotes: &Path, log: &Path) -> std::path::PathBuf {
    let script = format!(
        r#"#!/bin/bash
REMOTES='{remotes}'
echo "$*" >> '{log}'
case "$1 $2" in
  "auth status") exit 0;;
  "api user") echo tester; exit 0;;
  "repo view") [ -d "$REMOTES/$3.git" ] && echo '{{"name":"x"}}' && exit 0; exit 1;;
  "repo create") mkdir -p "$REMOTES/$3.git" && git init -q --bare --initial-branch=main "$REMOTES/$3.git" && exit 0;;
  "release create")
    [ -f "$4" ] || exit 1
    cp "$4" "$REMOTES/$(basename "$4")" || exit 1
    echo "$3" >> "$REMOTES/releases"; exit $?;;
  "release download") cp "$REMOTES/$7" "$9/$7"; exit $?;;
  "repo edit") [ ! -f "$REMOTES/fail-topic" ]; exit $?;;
  "auth git-credential") exit 0;;
esac
if [ "$1" = api ]; then
  case "$2" in
    licenses/*) printf 'MIT License\n\nCopyright (c) [year] [fullname]\n'; exit 0;;
    repos/*/releases) cat "$REMOTES/releases"; exit $?;;
  esac
fi
exit 1
"#,
        remotes = remotes.display(),
        log = log.display(),
    );
    let path = dir.join("gh");
    fs::write(&path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(windows)]
fn fake_gh(dir: &Path, remotes: &Path, log: &Path) -> std::path::PathBuf {
    let path = dir.join("gh.cmd");
    let script = format!(r#"@echo off
set "REMOTES=%~dp0{}"
set "LOG=%~dp0{}"
if "%~1 %~2"=="auth status" exit /b 0
if "%~1 %~2"=="api user" (
  echo tester
  exit /b 0
)
if "%~1 %~2"=="repo view" (
  if exist "%REMOTES%\%~3.git" exit /b 0
  exit /b 1
)
if "%~1 %~2"=="repo create" (
  git init -q --bare --initial-branch=main "%REMOTES%\%~3.git"
  exit /b
)
if "%~1 %~2"=="release create" if exist "%~4" (
  copy /Y "%~4" "%REMOTES%\%~nx4" >nul || exit /b 1
  echo release create %~3 %~nx4 >> "%LOG%"
  >>"%REMOTES%\releases" echo %~3
  exit /b 0
)
if "%~1 %~2"=="release download" (
  copy /Y "%REMOTES%\%~7" "%~9\%~7" >nul
  exit /b
)
if "%~1 %~2"=="repo edit" (
  echo repo edit %~3 %~4 %~5 >> "%LOG%"
  if not exist "%REMOTES%\fail-topic" exit /b 0
)
if "%~1 %~2"=="api licenses/mit" (
  echo MIT License
  echo Copyright ^(c^) [year] [fullname]
  exit /b 0
)
if "%~1 %~2"=="api repos/tester/codexpp-word-count/releases" (
  type "%REMOTES%\releases"
  exit /b
)
exit /b 1
"#, remotes.strip_prefix(dir).unwrap().display(), log.strip_prefix(dir).unwrap().display());
    fs::write(&path, script.replace('\n', "\r\n")).unwrap();
    path
}

#[test]
fn publishes_end_to_end_against_a_local_remote() {
    let git = codex_plus_core::extension_publish::locate_tool("git").expect("本地发布测试需要 git");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let remotes = root.join("remotes");
    fs::create_dir_all(&remotes).unwrap();
    let log = root.join("gh.log");
    let gitconfig = root.join("gitconfig");
    fs::write(&gitconfig, "[user]\n\tname = Tester\n\temail = tester@example.com\n[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = true\n").unwrap();
    let manager = manager(root);
    let mut original = good_manifest();
    original["version"] = json!("invalid");
    write_package(root, "word-count", original, &[("main.js", "codexPlus.extension(() => {});"), ("hooks/guard.mjs", "export default () => null;")]);
    let publisher = Publisher {
        gh: fake_gh(root, &remotes, &log),
        git,
        config_dir: root.to_path_buf(),
        remote_template: format!("{}/{{repo}}.git", remotes.display()),
        git_env: vec![("GIT_CONFIG_GLOBAL".into(), gitconfig.to_string_lossy().to_string()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into())],
    };
    let mut options = PublishOptions {
        repo_name: String::new(), license: Some("mit".into()), generate_readme: true,
        version: "1.0.0".into(), base_version: "invalid".into(), account: "switched".into(), published_repo: None,
    };
    let file = manager.user_dir().join("word-count/codexpp.json");
    let initial = fs::read(&file).unwrap();
    let switched = publisher.publish(&manager, "word-count", &options);
    assert!(switched["error"].as_str().unwrap().contains("登录账号已变更"), "{switched:#}");
    options.account = "tester".into();
    options.published_repo = Some("tester/other".into());
    let stale = publisher.publish(&manager, "word-count", &options);
    assert!(stale["error"].as_str().unwrap().contains("发布仓库已变更"), "{stale:#}");
    assert_eq!(fs::read(&file).unwrap(), initial);
    options.published_repo = None;

    let entry = manager.user_dir().join("word-count/main.js");
    let editing = root.join("saving.js");
    let race = publisher.publish_with_progress(&manager, "word-count", &options, &|event| {
        if event.step == "检查仓库与版本" && event.state == "ok" {
            fs::rename(&entry, &editing).unwrap();
        }
    });
    assert!(race["error"].as_str().unwrap().contains("本地文件已变更"), "{race:#}");
    assert!(!remotes.join("tester/codexpp-word-count.git").exists());
    fs::rename(editing, &entry).unwrap();

    fs::write(remotes.join("fail-topic"), "").unwrap();
    let first = publisher.publish_with_progress(&manager, "word-count", &options, &|event| {
        if event.step == "发布前检查" && event.state == "running" {
            let duplicate = publisher.publish(&manager, "word-count", &options);
            assert!(duplicate["error"].as_str().unwrap().contains("无法锁定发布目录"), "{duplicate:#}");
        }
        if event.step == "添加 topic" && event.state == "error" {
            assert_eq!(fs::read(&file).unwrap(), initial);
            assert!(!manager.user_dir().join("word-count/README.md").exists());
            assert!(!manager.user_dir().join("word-count/LICENSE").exists());
        }
    });
    assert_eq!(first["ok"], false, "{first:#}");
    assert_eq!(first["steps"].as_array().unwrap().last().unwrap()["step"], "添加 topic");
    let steps = first["steps"].as_array().unwrap().iter().map(|step| step["step"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(steps.contains(&"创建仓库") && steps.contains(&"推送") && steps.contains(&"创建 release") && steps.contains(&"添加 topic"), "{steps:?}");
    fs::remove_file(remotes.join("fail-topic")).unwrap();

    // 同版本的远端归档、标签提交、本次待发内容必须同时吻合，才有资格补做剩余步骤。
    let remote_zip = remotes.join("word-count-v1.0.0.zip");
    let original_zip = fs::read(&remote_zip).unwrap();
    fs::write(&remote_zip, b"changed").unwrap();
    let mismatch = publisher.publish(&manager, "word-count", &options);
    assert!(mismatch["error"].as_str().unwrap().contains("远端 v1.0.0 的归档"), "{mismatch:#}");
    fs::write(&remote_zip, original_zip).unwrap();
    let initial_script = fs::read(&entry).unwrap();
    fs::write(&entry, "// changed").unwrap();
    let changed = publisher.publish(&manager, "word-count", &options);
    assert_eq!(changed["errorCode"], "version_taken", "{changed:#}");
    fs::write(&entry, initial_script).unwrap();
    // topic 已补齐，但最后的社区记录写入失败。生成的文件、本地清单和发布记录都应回滚。
    fs::write(root.join("extension_community.json"), "{broken").unwrap();
    let partial = publisher.publish(&manager, "word-count", &options);
    assert_eq!(partial["steps"].as_array().unwrap().last().unwrap()["step"], "同步本地拓展", "{partial:#}");
    assert_eq!(partial["ok"], false, "{partial:#}");
    assert_eq!(fs::read(&file).unwrap(), initial);
    assert!(!manager.user_dir().join("word-count/README.md").exists());
    assert!(!manager.user_dir().join("word-count/LICENSE").exists());
    assert!(!root.join("extension_publish.json").exists());
    fs::remove_file(root.join("extension_community.json")).unwrap();
    let resumed = publisher.publish(&manager, "word-count", &options);
    assert_eq!(resumed["ok"], true, "{resumed:#}");
    assert_eq!(resumed["repo"], "tester/codexpp-word-count");
    let steps = resumed["steps"].as_array().unwrap().iter().map(|step| step["step"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(steps.contains(&"同步本地拓展") && !steps.contains(&"推送") && !steps.contains(&"创建 release") && !steps.contains(&"添加 topic"), "{steps:?}");
    assert_eq!(fs::read_to_string(&log).unwrap().matches("release create v1.0.0").count(), 1);
    let bare = remotes.join("tester/codexpp-word-count.git");
    let show = |spec: &str| {
        let output = std::process::Command::new("git").args(["--git-dir", &bare.to_string_lossy(), "show", spec]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    assert!(show("v1.0.0:codexpp.json").contains("\"repository\": \"tester/codexpp-word-count\""), "推送了带 repository 的清单和 tag");
    assert!(show("v1.0.0:codexpp.json").contains("\"version\": \"1.0.0\""));
    let archive = fs::File::open(root.join("extension_publish/word-count-v1.0.0.zip")).unwrap();
    let mut zip = zip::ZipArchive::new(archive).unwrap();
    let packaged: Value = serde_json::from_reader(zip.by_name("codexpp.json").unwrap()).unwrap();
    drop(zip); // Windows 上续发前释放待替换的 ZIP 文件句柄。
    assert_eq!(packaged["version"], "1.0.0");
    assert_eq!(packaged, serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap());
    assert!(show("v1.0.0:README.md").starts_with("# 字数统计"));
    assert!(show("v1.0.0:LICENSE").contains("Copyright (c) 20") && show("v1.0.0:LICENSE").contains("tester"));
    let gh_log = fs::read_to_string(&log).unwrap();
    assert!(gh_log.contains("release create v1.0.0") && gh_log.contains("word-count-v1.0.0.zip"), "{gh_log}");
    assert!(gh_log.contains("--add-topic codexpp-extension"));
    // 本地包也写回了 repository / README / LICENSE，下次检查认得出已发布的仓库。
    let report = check(&manager, root, "word-count").unwrap();
    assert_eq!(report.published_repo.as_deref(), Some("tester/codexpp-word-count"));
    assert!(report.has_readme && report.has_license);
    options.published_repo = report.published_repo;
    options.base_version = report.version;
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], false);
    // 旧版只保留 ZIP，不记录摘要。
    let state_path = root.join("extension_publish.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["word-count"].as_object_mut().unwrap().remove("packageDigest");
    fs::write(state_path, serde_json::to_vec(&state).unwrap()).unwrap();

    // 已有完整发布，不能重复上传。
    let again = publisher.publish(&manager, "word-count", &options);
    assert_eq!(again["ok"], false);
    assert!(again["error"].as_str().unwrap().contains("已经有 v1.0.0"), "{again:#}");
    // 前端按结构化错误码提示「版本号 +1」，不匹配错误文案。
    assert_eq!(again["errorCode"], "version_taken", "{again:#}");

    // 模拟已推送标签但未创建 Release。内容变更必须拒绝，恢复原包后允许续发。
    fs::write(remotes.join("releases"), "").unwrap();
    let before = fs::read(&entry).unwrap();
    fs::write(&entry, "changed()").unwrap();
    let changed = publisher.publish(&manager, "word-count", &options);
    assert!(changed["error"].as_str().unwrap().contains("无法续发"), "{changed:#}");
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], true);
    fs::write(entry, before).unwrap();
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], false);
    let resumed = publisher.publish(&manager, "word-count", &options);
    assert_eq!(resumed["ok"], true, "{resumed:#}");
    let steps = resumed["steps"].as_array().unwrap().iter().map(|step| step["step"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(steps.contains(&"创建 release") && !steps.contains(&"推送") && !steps.contains(&"打标签"), "{steps:?}");
    assert_eq!(fs::read_to_string(remotes.join("releases")).unwrap().trim(), "v1.0.0");

    // 升版本后再发：走「取回仓库」，不再新建；进度逐步推送，每步先 running 再 ok。
    options.version = "1.0.1".into();
    let events = std::cell::RefCell::new(Vec::new());
    let second = publisher.publish_with_progress(&manager, "word-count", &options, &|event| events.borrow_mut().push((event.index, event.step.clone(), event.state)));
    assert_eq!(second["ok"], true, "{second:#}");
    let events = events.into_inner();
    let returned = second["steps"].as_array().unwrap();
    assert_eq!(events.len(), returned.len() * 2, "{events:?}");
    for (index, step) in returned.iter().enumerate() {
        assert_eq!(events[index * 2], (index, step["step"].as_str().unwrap().to_string(), "running"));
        assert_eq!(events[index * 2 + 1], (index, step["step"].as_str().unwrap().to_string(), "ok"));
    }
    let steps = second["steps"].as_array().unwrap().iter().map(|step| step["step"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(steps.contains(&"取回仓库") && !steps.contains(&"创建仓库"), "{steps:?}");
    assert!(show("v1.0.1:codexpp.json").contains("\"version\": \"1.0.1\""));

    options.base_version = "1.0.1".into();
    options.version = "1.0.2-beta.1+build.01".into();
    let previous = fs::read(&file).unwrap();
    let previous_state = fs::read(root.join("extension_publish.json")).unwrap();
    let concurrent = publisher.publish_with_progress(&manager, "word-count", &options, &|event| {
        if event.step == "推送" && event.state == "running" {
            let mut edited: Value = serde_json::from_slice(&previous).unwrap();
            edited["description"] = json!("concurrent edit");
            fs::write(&file, edited.to_string()).unwrap();
        }
    });
    assert!(concurrent["error"].as_str().unwrap().contains("本地清单已变更"), "{concurrent:#}");
    assert!(fs::read_to_string(&file).unwrap().contains("concurrent edit"));
    fs::write(&file, &previous).unwrap();
    fs::write(remotes.join("fail-topic"), "").unwrap();
    let failed = publisher.publish(&manager, "word-count", &options);
    assert_eq!(failed["ok"], false, "{failed:#}");
    assert_eq!(failed["steps"].as_array().unwrap().last().unwrap()["step"], "添加 topic", "{failed:#}");
    assert_eq!(fs::read(&file).unwrap(), previous);
    assert_eq!(fs::read(root.join("extension_publish.json")).unwrap(), previous_state);

    let mut other = good_manifest();
    other["repository"] = json!("other/codexpp-word-count");
    other["version"] = json!("2.0.0");
    write_package(root, "word-count", other, &[]);
    options.base_version = "2.0.0".into();
    options.version = "2.0.0".into();
    options.published_repo = None;
    let conflict = publisher.publish(&manager, "word-count", &options);
    assert_eq!(conflict["ok"], false);
    assert!(conflict["error"].as_str().unwrap().contains("避免覆盖"), "{conflict:#}");
    assert!(show("main:codexpp.json").contains("\"version\": \"1.0.2-beta.1+build.01\""));
}

/// 「我发布的」用的假 gh：tester 名下三个仓库，一个上架、一个已下架但本机有发布记录、一个无关仓库；
/// `repo delete` 对 tester/codexpp-noscope 模拟令牌缺少 delete_repo 权限。
#[cfg(unix)]
fn fake_gh_published(dir: &Path, log: &Path) -> std::path::PathBuf {
    let repos = json!([
        { "nameWithOwner": "tester/codexpp-listed", "description": "上架中", "url": "https://github.com/tester/codexpp-listed",
          "pushedAt": "2026-10-01T00:00:00Z", "stargazerCount": 3, "isArchived": false, "visibility": "PUBLIC",
          "repositoryTopics": [{ "name": "codexpp-extension" }] },
        { "nameWithOwner": "tester/codexpp-unlisted", "description": "已下架", "url": "https://github.com/tester/codexpp-unlisted",
          "pushedAt": "2026-11-01T00:00:00Z", "stargazerCount": 0, "isArchived": false, "visibility": "PUBLIC",
          "repositoryTopics": null },
        { "nameWithOwner": "tester/dotfiles", "description": "", "url": "https://github.com/tester/dotfiles",
          "pushedAt": "2026-11-02T00:00:00Z", "stargazerCount": 9, "isArchived": false, "visibility": "PUBLIC",
          "repositoryTopics": [{ "name": "shell" }] }
    ]);
    let script = format!(
        r#"#!/bin/bash
echo "$*" >> '{log}'
case "$1 $2" in
  "auth status") exit 0;;
  "api user") echo tester; exit 0;;
  "repo list") cat <<'JSON'
{repos}
JSON
exit 0;;
  "repo edit") exit 0;;
  "repo delete") [ "$3" = tester/codexpp-noscope ] && echo 'HTTP 403: Must have admin rights to Repository. This API operation needs the "delete_repo" scope.' >&2 && exit 1; exit 0;;
esac
exit 1
"#,
        log = log.display(),
        repos = repos,
    );
    let path = dir.join("gh-published");
    fs::write(&path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    // 用例在同一进程里并行，别的线程这时候 fork 出来的子进程会短暂继承这个脚本的写句柄，
    // 紧接着 exec 它就偶发 ETXTBSY（os error 26）。等到真能执行再返回；探针写进日志的那一行清掉。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match std::process::Command::new(&path).arg("auth").arg("status").output() {
            Err(error) if error.raw_os_error() == Some(26) => {
                assert!(std::time::Instant::now() < deadline, "假 gh 一直 Text file busy");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => break,
        }
    }
    let _ = fs::remove_file(log);
    path
}

#[cfg(unix)]
#[test]
fn lists_unlists_relists_and_deletes_own_published_repos() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let log = root.join("gh.log");
    let manager = manager(root);
    write_package(root, "listed", good_manifest(), &[("main.js", "x")]);
    fs::write(
        root.join("extension_publish.json"),
        serde_json::to_string(&json!({
            "unlisted": { "repo": "tester/codexpp-unlisted", "name": "已发布名称", "version": "0.2.0", "publishedAt": 1,
                "preview": "https://raw.githubusercontent.com/tester/codexpp-unlisted/v0.2.0/assets/cover.png" },
            "listed": { "repo": "tester/codexpp-listed", "version": "1.0.0", "publishedAt": 2 },
        }))
        .unwrap(),
    )
    .unwrap();
    let publisher = Publisher {
        gh: fake_gh_published(root, &log),
        git: std::path::PathBuf::from("git"),
        config_dir: root.to_path_buf(),
        remote_template: String::new(),
        git_env: Vec::new(),
    };

    let listing = publisher.list_published(&manager).unwrap();
    assert_eq!(listing["account"], "tester");
    let entries = listing["entries"].as_array().unwrap();
    let repos = entries.iter().map(|entry| entry["repo"].as_str().unwrap()).collect::<Vec<_>>();
    // 没有 topic 也没有发布记录的无关仓库不列出；按更新时间倒序。
    assert_eq!(repos, ["tester/codexpp-unlisted", "tester/codexpp-listed"]);
    assert_eq!(entries[0]["listed"], false);
    assert_eq!(entries[0]["id"], "unlisted");
    assert_eq!(entries[0]["name"], "已发布名称");
    assert_eq!(entries[0]["version"], "0.2.0");
    assert_eq!(entries[0]["preview"], "https://raw.githubusercontent.com/tester/codexpp-unlisted/v0.2.0/assets/cover.png");
    assert_eq!(entries[1]["listed"], true);
    assert_eq!(entries[1]["name"], "字数统计");
    assert_eq!(entries[1]["stars"], 3);
    // 本机清单写坏了：退回显示 ID，整个列表照常出来。
    fs::write(root.join("user_scripts").join("listed").join("codexpp.json"), "{ broken").unwrap();
    let listing = publisher.list_published(&manager).unwrap();
    assert_eq!(listing["entries"][1]["id"], "listed");
    assert!(listing["entries"][1]["name"].is_null());

    publisher.unlist("tester/codexpp-listed").unwrap();
    publisher.relist("tester/codexpp-unlisted").unwrap();
    let gh_log = fs::read_to_string(&log).unwrap();
    assert!(gh_log.contains("repo edit tester/codexpp-listed --remove-topic codexpp-extension"), "{gh_log}");
    assert!(gh_log.contains("repo edit tester/codexpp-unlisted --add-topic codexpp-extension"), "{gh_log}");

    // 只能动自己名下的仓库，格式不对的直接拒绝，都不会调到 gh 的写命令。
    assert!(publisher.unlist("someone/codexpp-x").unwrap_err().to_string().contains("不属于当前 gh 账号"));
    assert!(publisher.delete_repo("tester/../x").is_err());
    assert!(publisher.delete_repo("tester").is_err());
    assert!(!fs::read_to_string(&log).unwrap().contains("someone/"));

    // 删除仓库后清掉本机发布记录，另一条记录保留。
    publisher.delete_repo("tester/codexpp-unlisted").unwrap();
    assert!(fs::read_to_string(&log).unwrap().contains("repo delete tester/codexpp-unlisted --yes"));
    let state: Value = serde_json::from_str(&fs::read_to_string(root.join("extension_publish.json")).unwrap()).unwrap();
    assert!(state.get("unlisted").is_none(), "{state}");
    assert_eq!(state["listed"]["repo"], "tester/codexpp-listed");

    // 令牌缺少 delete_repo 权限：给出授权指引。
    let error = publisher.delete_repo("tester/codexpp-noscope").unwrap_err().to_string();
    assert!(error.contains("gh auth refresh -h github.com -s delete_repo"), "{error}");
}

#[test]
fn published_files_modified_matches_repo_case_insensitively_and_ignores_missing_repo() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    write_package(root, "case-demo", json!({
        "name": "大小写对比",
        "description": "验证发布记录 repo 大小写不敏感匹配与空值防护",
        "version": "1.0.0",
        "repository": "tester/codexpp-case-demo",
        "renderer": "main.js",
    }), &[("main.js", "codexPlus.extension(() => {});")]);
    let dir = manager.user_dir().join("case-demo");

    let publish_dir = root.join("extension_publish");
    fs::create_dir_all(&publish_dir).unwrap();
    build_archive(&dir, &publish_dir.join("case-demo-v1.0.0.zip")).unwrap();
    fs::write(
        root.join("extension_publish.json"),
        serde_json::to_vec(&json!({
            "case-demo": { "repo": "TESTER/CODEXPP-CASE-DEMO", "version": "1.0.0" }
        })).unwrap(),
    ).unwrap();

    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], false);
    fs::write(dir.join("main.js"), "codexPlus.extension(() => { /* edited */ });").unwrap();
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"], true);

    // 清单缺少 repository 且发布记录 repo 为 null 时，不得把 Null == Null 误判为同仓库。
    fs::write(
        dir.join("codexpp.json"),
        serde_json::to_vec(&json!({
            "id": "case-demo",
            "name": "大小写对比",
            "description": "无仓库字段",
            "version": "1.0.0",
            "renderer": "main.js",
        })).unwrap(),
    ).unwrap();
    fs::write(
        root.join("extension_publish.json"),
        serde_json::to_vec(&json!({
            "case-demo": { "repo": null, "version": "1.0.0" }
        })).unwrap(),
    ).unwrap();
    assert!(manager.inventory().unwrap()["scripts"][0]["package"]["filesModified"].is_null());
}

/// 真实发布：用本机已登录的 gh 发布到 GitHub，再按社区栏的流程从 GitHub 装回来。
/// 会建公开仓库，只手动跑：`cargo test -p codex-plus-core --test all extension_publish::live -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn live_publish_and_install_from_github() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = manager(root);
    write_package(root, "publish-smoke-test", json!({
        "name": "发布流程测试",
        "description": "Codex++ 一键发布的实测包，可以删除",
        "version": "0.1.0",
        "author": "BigPizzaV3",
        "renderer": "main.js",
    }), &[("main.js", "codexPlus.extension((ctx) => { ctx.registerCommand({ name: \"publish-smoke\", description: \"发布流程测试\", run: (args, { toast }) => toast(\"发布流程测试\") }); });")]);
    let publisher = Publisher::new(root).expect("需要本机 gh 与 git");
    let options = PublishOptions {
        repo_name: String::new(), license: Some("mit".into()), generate_readme: true,
        base_version: "0.1.0".into(), version: "0.1.0".into(), account: publisher.account().unwrap(), published_repo: None,
    };
    let result = publisher.publish(&manager, "publish-smoke-test", &options);
    println!("{}", serde_json::to_string_pretty(&result).unwrap());
    assert_eq!(result["ok"], true);
    let repo = result["repo"].as_str().unwrap().to_string();

    // 社区栏安装流程：按 release → tag 解析版本，下载 release 附件并校验，装进另一个临时目录。
    let install_root = tempfile::tempdir().unwrap();
    let installer = UserScriptManager::new(install_root.path().join("builtin"), install_root.path().join("user_scripts"), install_root.path().join("user_scripts.json"));
    let store = codex_plus_core::extension_discovery::CommunityStore::new(install_root.path());
    let endpoints = codex_plus_core::extension_discovery::Endpoints::github();
    let prepared = store.prepare(&endpoints, &installer, &repo).await.unwrap();
    println!("prepared: tag={} sha={} fromAsset={}", prepared["tag"], prepared["sha"], prepared["fromAsset"]);
    assert_eq!(prepared["tag"], "v0.1.0");
    assert_eq!(prepared["fromAsset"], true, "从 release 附件安装（计入下载量）");
    store.install(&installer, prepared["token"].as_str().unwrap(), true, false).unwrap();
    let installed: Value = serde_json::from_str(&fs::read_to_string(install_root.path().join("user_scripts/publish-smoke-test/codexpp.json")).unwrap()).unwrap();
    assert_eq!(installed["repository"], repo.as_str());
    assert!(install_root.path().join("user_scripts/publish-smoke-test/README.md").is_file());
    assert!(install_root.path().join("user_scripts/publish-smoke-test/LICENSE").is_file());
}
