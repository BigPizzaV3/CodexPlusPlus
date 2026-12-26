import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { compareVersions, VERSION_PATTERN } from "../release-meta.mjs";

test("发版与更新器按完整的预发布标识排序", () => {
  const ordered = [
    "v2.9.11",
    "2.10.0-beta",
    "2.10.0-beta.2",
    "2.10.0-beta.10",
    "2.10.0-beta.x",
    "2.10.0-beta-1",
    "2.10.0-beta-2",
    "2.10.0-rc.9",
    "2.10.0-rc.10",
    "2.10.0-rc.99999999999999999999",
    "2.10.0-rc.100000000000000000000",
    "2.10.0",
    "2.10.1-beta.1",
  ];
  for (let i = 1; i < ordered.length; i += 1) {
    const previous = ordered[i - 1];
    const next = ordered[i];
    assert.ok(compareVersions(next, previous) > 0, `${next} > ${previous}`);
    assert.ok(compareVersions(previous, next) < 0, `${previous} < ${next}`);
  }
  assert.equal(compareVersions("V2.10.0-RC.1+build", "2.10.0-rc.1"), 0);
});

test("本地版本规则与工作流取出 tag 前的校验一致", () => {
  const workflow = readFileSync(new URL("../../.github/workflows/release-assets.yml", import.meta.url), "utf8");
  const gate = workflow.match(/- name: Validate release tag format\n +shell: bash\n +run: \|\n([\s\S]+?)\n +\- name: Checkout release tag/);
  assert.ok(gate, "未找到 tag 格式校验步骤");
  const check = (version, valid) => {
    assert.equal(VERSION_PATTERN.test(version), valid, version);
    const result = spawnSync("bash", ["-c", gate[1]], { env: { RELEASE_TAG: `v${version}` } });
    assert.equal(result.status, valid ? 0 : 1, `${version}: ${result.error ?? result.stderr}`);
  };
  for (const version of ["0.0.0", "2.10.0", "2.10.0-rc.10", "2.10.0-beta-2", "2.10.0-alpha-1.0.test"]) {
    check(version, true);
  }
  for (const version of ["2.10", "02.10.0", "2.10.0.rc", "2.10.0-", "2.10.0-rc..1", "2.10.0-rc.01", "2.10.0-a_b", "2.10.0+build"]) {
    check(version, false);
  }
});
