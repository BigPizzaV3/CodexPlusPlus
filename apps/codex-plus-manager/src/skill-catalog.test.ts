import assert from "node:assert/strict";
import test from "node:test";
import type { SkillPayload } from "./SkillDrawers";
import { hasSkillUpdate, mergeScopedSkill, mergeSkillCatalog, skillAttention, type SkillCatalog } from "./skill-catalog.ts";

const repo = { owner: "owner", name: "tools", subdir: "", branch: "main", enabled: true };
const repoKey = "owner/tools@main";
const origin = { repoKey, repoPath: ".agents/skills/review", contentHash: "old" };
const remote: SkillCatalog = { status: "ok", message: "ok", repos: [repo], repoCounts: { [repoKey]: 2 }, repoErrors: [],
  catalog: [".agents", ".cursor-plugin"].map(prefix => ({ id: prefix, name: "review", description: "",
    repoKey, repoPath: `${prefix}/skills/review`, contentHash: prefix === ".agents" ? "new" : "old" })) };
const local: SkillPayload = {
  status: "ok", message: "ok", inventoryOk: true, backupsOk: true, skillsDir: "", codexSkillsDir: "",
  repos: [repo], repositorySkills: [], repoCounts: {}, repoErrors: [], backups: [],
  skills: [{ id: "review", name: "review", description: "", repoKey: "", installed: true, enabled: false,
    bundled: false, updateAvailable: false, managedSourceStatus: "needs-sync",
    locations: [{ ...origin, rootKind: "codex", managed: false, enabled: false, manifestPath: "codex/SKILL.md" }] }],
};

test("catalog matches the exact path and leaves the other platform discoverable", () => {
  const merged = mergeSkillCatalog(local, remote);
  const [installed, other] = merged.skills;
  assert.equal(installed.locations![0].remoteHash, "new");
  assert.equal(installed.locations![0].enabled, false);
  assert.equal(hasSkillUpdate(installed), true);
  assert.equal(skillAttention(installed, false), "待同步");
  assert.equal(other.repoPath, ".cursor-plugin/skills/review");
  assert.equal(other.installed, false);
  assert.equal(merged.backups, local.backups);
  assert.equal(merged.repositorySkills.length, 2);
  assert.equal(local.skills[0].locations![0].updateAvailable, undefined);
});

test("a removed or disabled repository cannot add discoveries after a newer edit", () => {
  assert.equal(mergeSkillCatalog(local, remote, []).repositorySkills.length, 0);
  const disabled = mergeSkillCatalog(local, remote, [{ ...repo, enabled: false }]);
  assert.deepEqual(disabled.skills, local.skills);
  assert.equal(disabled.repositorySkills.length, 2);
  assert.equal(hasSkillUpdate(disabled.skills[0]), false);
});

test("a matched catalog entry keeps its own metadata and the local instance identity", () => {
  const catalog = [{ ...remote.catalog[0], name: "Upstream", description: "Published description" }];
  const result = mergeSkillCatalog(local, { ...remote, catalog });
  assert.equal(result.skills[0].name, "review");
  const [item] = result.repositorySkills;
  assert.equal(item.name, "Upstream");
  assert.equal(item.description, "Published description");
  assert.equal(item.id, "review");
  assert.equal(item.installed, true);
  assert.equal(item.locations, result.skills[0].locations);
});

test("a scoped binding consumes the remote placeholder even when the local folder has another ID", () => {
  const current = mergeSkillCatalog({ ...local, skills: [] }, remote);
  const next = mergeScopedSkill(current, { ...local, scopedId: "review" });
  assert.deepEqual(next.skills.map(s => s.id), ["review", ".cursor-plugin"]);
  assert.equal(next.repositorySkills[0].installed, true);
  assert.equal(next.repositorySkills[0].id, "review");
  assert.equal(next.repositorySkills[1], current.repositorySkills[1]);
});

test("scoped reads keep catalog descriptions, other sources, and backups outside the request", () => {
  const catalog = [{ ...remote.catalog[0], name: "Upstream", description: "Published description" }, { ...remote.catalog[1], id: "review" }];
  const current = mergeSkillCatalog({ ...local, backups: [{ id: "snapshot", skillId: "review", name: "Before", backedUpAt: "now" }] }, { ...remote, catalog });
  const [installed, other] = current.skills;
  const patch = { ...local, scopedId: installed.id, backupsOk: false, skills: [
    { ...installed, name: "Local edits", description: "Local description", enabled: true, agents: ["codex"] },
  ] };
  const next = mergeScopedSkill(current, patch);
  assert.equal(next.skills[0].name, "Local edits");
  assert.equal(next.repositorySkills[0].name, "Upstream");
  assert.equal(next.repositorySkills[0].description, "Published description");
  assert.equal(next.repositorySkills[0].repoPath, origin.repoPath);
  assert.equal(next.repositorySkills[0].enabled, true);
  assert.equal(next.repositorySkills[1], other);
  assert.equal(next.skills[1], other);
  assert.equal(next.backups, current.backups);
  assert.equal(mergeScopedSkill(current, { ...patch, inventoryOk: false }), current);
});
