import assert from "node:assert/strict";
import test from "node:test";
import { drawerFixture } from "./skill-drawer-fixture.ts";

test("an unbound version opens matching directly for its exact Windows installation", async () => {
  const selected: string[] = [];
  const originalPath = String.raw`\\?\C:\agents\alpha`;
  const skill = { id: "alpha", installed: true, repoKey: "", locations: [
    { rootKind: "claude", selectable: true, originalPath, manifestPath: `${originalPath}\\SKILL.md` },
  ] };
  const elements = await drawerFixture({ versions: [{ root: "claude", managementMode: "independent", canSeparate: true }] })
    .detail({ skill, onMatch: (path: string) => selected.push(path) });
  assert.equal(elements.find(item => item.children.includes("独立管理"))?.props["aria-pressed"], true);
  elements.find(item => item.type === "button" && item.children.includes("关联 GitHub 仓库"))!.props.onClick();
  assert.deepEqual(selected, [originalPath]);
  const sources = await drawerFixture().detail({ skill, tab: "updates" });
  assert.ok(sources.some(item => item.children.includes(String.raw`C:\agents\alpha`)));
});

test("each Agent installation associates its own repository path", async () => {
  const selected: Array<[string, Record<string, string>]> = [];
  const urls: string[] = [];
  const locations = [
    { manifestPath: "C:/agents/alpha/SKILL.md", rootKind: "shared", managed: false, enabled: true,
      selectable: true, originalPath: "C:/agents/alpha", repoKey: "owner/repo@main", repoPath: ".agents/skills/alpha" },
    { manifestPath: "C:/claude/alpha/SKILL.md", rootKind: "claude", managed: false, enabled: true,
      selectable: true, originalPath: "C:/claude/alpha", repoKey: "owner/repo@main", repoPath: ".claude/skills/alpha" },
  ];
  const elements = await drawerFixture().detail({
    skill: { id: "alpha", name: "alpha", description: "", repoKey: "", installed: true, bundled: false,
      locations, displayInstances: locations.map((location) => ({ repoKey: location.repoKey, repoPath: location.repoPath, locations: [location] })) },
    tab: "updates", onOpenUrl: (url: string) => urls.push(url),
    onMatch: (path: string, details: Record<string, string>) => selected.push([path, details]),
  });
  const buttons = elements.filter(item => item.type === "Button" && item.children.includes("修改 GitHub 仓库关联"));
  assert.equal(buttons.length, 2);
  buttons.forEach(button => { assert.equal(button.props.disabled, false); button.props.onClick(); });
  elements.filter(item => item.type === "button" && locations.some(loc => item.children.includes(loc.repoPath))).forEach(item => item.props.onClick());
  assert.deepEqual(urls, locations.map(loc => `https://github.com/owner/repo/tree/main/${loc.repoPath}`));
  assert.deepEqual(selected.map(([path, detail]) => [path, detail.currentRepoPath]), [
    ["C:/agents/alpha", ".agents/skills/alpha"],
    ["C:/claude/alpha", ".claude/skills/alpha"],
  ]);
});
