import assert from "node:assert/strict";
import test from "node:test";

test("预览里的已安装 Skill 能展开各版本和文件修改时间，未安装项没有虚构的本地版本", async t => {
  const previous = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", { configurable: true, value: { location: { search: "" } } });
  t.after(() => {
    if (previous) Object.defineProperty(globalThis, "window", previous);
    else Reflect.deleteProperty(globalThis, "window");
  });
  const { invoke } = await import("../web-preview/tauri-web-shim.ts");
  const { skills } = await invoke<{ skills: { id: string; installed: boolean; bundled: boolean; agents: string[] }[] }>("list_installed_skills");
  for (const skill of skills) {
    const versions = await invoke<{ root: string; path: string }[]>("list_skill_versions", { id: skill.id });
    assert.ok(Array.isArray(versions), skill.id);
    assert.deepEqual(versions.map(v => v.root), skill.installed && !skill.bundled ? skill.agents : []);
    for (const version of versions) {
      assert.ok(version.path.endsWith(`/skills/${skill.id}`));
      const rows = await invoke<{ path: string }[]>("list_skill_file_times", { id: skill.id, rootKind: version.root });
      assert.ok(Array.isArray(rows));
      assert.equal(rows[0].path, "SKILL.md");
    }
  }
  assert.deepEqual(await invoke("list_skill_versions", { id: "unknown" }), []);
  assert.deepEqual(await invoke("list_skill_file_times", { id: "pdf", rootKind: "unknown" }), []);
});
