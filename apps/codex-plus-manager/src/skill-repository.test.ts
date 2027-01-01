import assert from "node:assert/strict";
import test from "node:test";
import { parseSkillRepository, resolveSkillSource } from "./skill-repository.ts";

test("accepts GitHub URLs and repository names", () => {
  for (const value of ["openai/skills", "https://github.com/openai/skills.git", "https://github.com/openai/skills.GIT", "https://www.github.com/openai/skills/?tab=readme#top"]) {
    assert.deepEqual(parseSkillRepository(value), { owner: "openai", name: "skills", branch: "main", subdir: "", enabled: true });
  }
});

test("parses branch and skill directory without retaining a previous draft", () => {
  assert.deepEqual(parseSkillRepository("https://github.com/openai/skills/tree/dev/skills/.curated"), {
    owner: "openai", name: "skills", branch: "dev", subdir: "skills/.curated", enabled: true,
  });
  assert.equal(parseSkillRepository("acme/new-repo")?.subdir, "");
});

test("a direct manifest link preserves a hidden Skill directory and its branch", () => {
  assert.deepEqual(parseSkillRepository("https://github.com/morluto/rea/blob/main/.agents/skills/reverse-engineer-anything/SKILL.md"), {
    owner: "morluto", name: "rea", branch: "main", subdir: ".agents/skills/reverse-engineer-anything", enabled: true,
  });
  assert.deepEqual(parseSkillRepository("https://github.com/morluto/rea/blob/main/.agents/skills/reverse-engineer-anything/skill.md"), {
    owner: "morluto", name: "rea", branch: "main", subdir: ".agents/skills/reverse-engineer-anything", enabled: true,
  });
  assert.equal(parseSkillRepository("https://github.com/acme/repo/blob/main/README.md"), null);
});

test("rejects unrelated hosts, malformed URLs and non-repository routes", () => {
  for (const value of ["https://evil.com/acme/kit", "https://github.com@evil.com/acme/kit", "https://github.com/acme/kit/issues", "https://github.com/acme/kit/tree", "acme", "https://github.com/topics/skills", "owner/repo/tree/main/foo/%2e%2e/bad", "owner/repo/tree/main/foo%2fbar", "owner/repo/tree/main/%zz"]) {
    assert.equal(parseSkillRepository(value), null, value);
  }
});

test("a direct Skill link reuses the narrowest matching repository without changing its branch or case", () => {
  const repo = parseSkillRepository("morluto/rea")!;
  const sub = { ...repo, subdir: ".agents/skills" };
  const path = ".agents/skills/reverse-engineer-anything";
  const link = `https://github.com/Morluto/REA/blob/main/${path}/SKILL.md?plain=1#top`;
  assert.deepEqual(resolveSkillSource(link, [repo, sub]), { repo: sub, existing: true, path, manifest: true });
  assert.equal(resolveSkillSource(link, [repo])?.repo, repo);
  assert.equal(resolveSkillSource(link, [{ ...repo, branch: "Main" }])?.existing, false);
  assert.equal(resolveSkillSource(link, [{ ...repo, subdir: ".agents/skill" }])?.existing, false);
  assert.deepEqual(resolveSkillSource("morluto/rea/blob/main/SKILL.md", [repo]), { repo, existing: true, path: ".", manifest: true });
  assert.deepEqual(resolveSkillSource("https://github.com/morluto/rea/blob/main/skill.md?plain=1", [repo]), { repo, existing: true, path: ".", manifest: true });
});
