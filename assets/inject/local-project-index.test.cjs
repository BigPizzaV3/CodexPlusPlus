const { test } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const vm = require('node:vm');
const context = vm.createContext({ normalizedCodexThreadUuid: id => id });
const source = readFileSync(require.resolve('./renderer-inject/96-daily-ui.js'), 'utf8');
vm.runInContext(source, context);
const index = (...args) => JSON.parse(JSON.stringify(context.dailyUiIndexProjects(...args)));

test('按项目 ID 或唯一的本机目录关联，不按显示名称合并，不写入原生项目', () => {
  const projects = [{ id: '1', name: 'demo', rootPaths: ['C:\\Work\\Repo'] }, { id: '2', name: 'demo', rootPaths: ['/work/demo'] }];
  const threads = [
    { id: 'a', cwd: 'c:/work/repo/', source: 'cli', preview: 'one\nnot used' },
    { id: 'b', cwd: '/work/demo', source: 'cli' },
    { id: 'c', cwd: '/different', projectId: '1' },
    { id: 'd', cwd: '/external', source: 'cli' },
    { id: 'a', cwd: '/other' },
  ];
  const original = JSON.stringify([projects, threads]);
  const rows = index(projects, threads);
  assert.deepEqual(rows.map(item => [item.key, item.threads.map(t => t.thread)]), [['p:1', ['a','c']], ['p:2', ['b']], ['d:/external', ['d']]]);
  assert.equal(rows[0].threads[0].title, 'one');
  assert.equal(JSON.stringify([projects, threads]), original);
  assert.doesNotMatch(source, /project\/(create|update|delete)|createLocal\(/);
});

test('排除远程、临时、子任务和客户端为无项目会话生成的目录', () => {
  const rows = index([], [{ hostId: 'remote' }, { parentThreadId: 'p' }, { attachedToThreadId: 'p' }, { ephemeral: true },
    { source: 'vscode', originator: 'Codex Desktop' }, { cwd: '../relative' }, { cwd: '/x/../y' }, { cwd: '//server/share' }]
    .map((item,i) => ({ id: String(i), cwd: '/workspace', ...item })));
  assert.deepEqual(rows, []);
});

test('盘符根目录和文件系统根目录仍能关联，Windows 盘符不区分大小写', () => {
  const rows = index(
    [{ id: 'root', name: 'drive', rootPaths: ['C:/'] }],
    [{ id: 't1', cwd: 'c:/', source: 'cli' }, { id: 't2', cwd: 'C:/', source: 'cli' }, { id: 't3', cwd: '/', source: 'cli' }],
  );
  assert.deepEqual(rows.map(item => [item.key, item.path, item.label, item.threads.map(t => t.thread)]), [
    ['p:root', 'c:/', 'drive', ['t1', 't2']],
    ['d:/', '/', '/', ['t3']],
  ]);
});

test('排序只移动指定项，未分组仍在末尾', () => {
  assert.deepEqual([...context.dailyUiMoveEntry(['one','two','three'], 'three', 'one')], ['three','one','two']);
  assert.deepEqual([...context.dailyUiMoveEntry(['one','two','three'], 'one', '')], ['two','three','one']);
});
