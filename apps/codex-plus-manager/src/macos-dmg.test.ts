import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, mkdir, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";

const source = await readFile(new URL("../../../scripts/installer/macos/package-dmg.sh", import.meta.url), "utf8");
const start = source.indexOf('DMG_WORK_DIR="$(mktemp');
assert.ok(start >= 0, "the real DMG lifecycle must be exercised");
const bash = process.platform === "win32"
  ? spawnSync("where.exe", ["bash.exe"], { encoding: "utf8" }).stdout
      .split(/\r?\n/)
      .find((path) => /\\Git\\(?:usr\\)?bin\\bash\.exe$/i.test(path))
      ?? join(process.env.ProgramFiles || "C:\\Program Files", "Git", "bin", "bash.exe")
  : "/bin/bash";
const bashExists = existsSync(bash);
const maybeTest = bashExists
  ? test
  : (name: string, fn: () => Promise<void> | void) =>
      test(name, { skip: "Git Bash is required on Windows" }, fn);

// Run the actual packaging tail with a synthetic hdiutil command, never real disk images.
const fixture = `
set -euo pipefail
DMG="out/final.dmg"
DIST="out"
STAGE="stage"
CREATE_CALLS=0
OUTPUT_WAITS=0
mktemp() { printf '%s\\n' "work"; }
sleep() {
  if [ "$SCENARIO" = delayed-output ] && [ "$CREATE_CALLS" -gt 0 ]; then
    OUTPUT_WAITS=$((OUTPUT_WAITS + 1))
    if [ "$OUTPUT_WAITS" -eq 2 ]; then printf 'compressed image' > "$DMG_WORK_PATH"; fi
  fi
  return 0
}
# sign_dmg / notarize_dmg 定义在脚本前半段，不在下面截取运行的片段里，
# 所以这里必须提供存根。它们只在 SIGNING_IDENTITY 非空时才真正做事，
# 本 fixture 不设置该变量，签名与公证的完整流程由 package-dmg.sh 自身负责。
sign_dmg() { printf 'sign %s\\n' "$1" >> trace.log; }
notarize_dmg() { printf 'notarize %s\\n' "$1" >> trace.log; }
hdiutil() {
  printf '%s\\n' "$*" >> trace.log
  case "$1" in
    create)
      CREATE_CALLS=$((CREATE_CALLS + 1))
      case "$SCENARIO" in
        fail-create) return 1 ;;
        retry-create) if [ "$CREATE_CALLS" -lt 3 ]; then return 1; fi ;;
        missing-output|delayed-output) return 0 ;;
        empty-output) : > "$DMG_WORK_PATH"; return 0 ;;
      esac
      printf 'compressed image' > "$DMG_WORK_PATH"
      ;;
    *) return 99 ;;
  esac
}
`;

async function runScenario(scenario: string) {
  const parent = resolve(tmpdir());
  const dir = await mkdtemp(join(parent, "cpp-dmg-test-"));
  try {
    await mkdir(join(dir, "work"));
    await mkdir(join(dir, "out"));
    const result = spawnSync(bash, ["--noprofile", "--norc"], {
      cwd: dir,
      input: `${fixture}\n${source.slice(start)}`,
      encoding: "utf8",
      timeout: 15_000,
      env: { ...process.env, BASH_ENV: "", SCENARIO: scenario },
    });
    assert.ifError(result.error);
    assert.equal(result.signal, null, result.stderr);
    const trace = await readFile(join(dir, "trace.log"), "utf8");
    return { ...result, trace };
  } finally {
    assert.equal(dirname(resolve(dir)), parent);
    await rm(dir, { recursive: true, force: true });
  }
}

test("DMG packaging uses default two-icon UDZO without custom background or Finder scripting", () => {
  assert.doesNotMatch(source, /dmg-background|prepare_background|\.background|osascript|UDRW/);
  assert.match(source, /hdiutil create -volname "Codex\+\+" -srcfolder "\$STAGE" -ov -format UDZO/);
});

for (const scenario of ["success", "retry-create", "delayed-output"]) {
  maybeTest(`DMG packaging succeeds after ${scenario}`, async () => {
    const result = await runScenario(scenario);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /out\/final\.dmg/);
    assert.match(result.trace, /^create -volname Codex\+\+ -srcfolder stage -ov -format UDZO work\/final\.dmg$/m);
    assert.doesNotMatch(result.trace, /^(attach|detach|convert) /m);
    assert.match(result.trace, /^sign out\/final\.dmg\nnotarize out\/final\.dmg$/m);
    if (scenario === "retry-create") {
      assert.equal(result.trace.match(/^create /gm)?.length, 3);
    }
    if (scenario === "delayed-output") {
      assert.equal(result.trace.match(/^create /gm)?.length, 1);
    }
  });
}

for (const scenario of ["fail-create", "missing-output", "empty-output"]) {
  maybeTest(`DMG packaging rejects ${scenario} instead of reporting create success`, async () => {
    const result = await runScenario(scenario);
    assert.equal(result.status, 1, result.stderr);
    if (scenario === "fail-create") {
      assert.match(result.stderr, /failed to create DMG after 5 attempts/);
      assert.equal(result.trace.match(/^create /gm)?.length, 5);
    } else {
      assert.match(result.stderr, /DMG output is missing or empty after creation/);
      assert.equal(result.trace.match(/^create /gm)?.length, 1);
    }
    assert.doesNotMatch(result.trace, /^(sign|notarize) /m);
    assert.doesNotMatch(result.stdout, /out\/final\.dmg/);
  });
}
