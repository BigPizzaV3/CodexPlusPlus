const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const root = path.resolve(__dirname, '..');
const output = process.env.CODEX_ISSUE_TEST_OUTPUT;
if (output) fs.mkdirSync(output, { recursive: true });
const shard = name => fs.readFileSync(path.join(root, 'assets/inject/renderer-inject', name), 'utf8');
function extract(source, name) {
  const result = source.match(new RegExp(`^  (?:async )?function ${name}\\([^]*?^  \\}`, 'm'));
  assert.ok(result, name);
  return result[0];
}

async function diagnostics() {
  const source = shard('60-plugin-marketplace.js');
  for (const mode of ['success', 'rejected', 'failed-status', 'throw', 'absent', 'beacon-failed']) {
    const calls = { bridge: 0, beacon: 0, fetch: 0 };
    const scope = {
      helperBase: 'http://127.0.0.1:12345', Blob, JSON,
      codexPlusDiagnosticPayload: (event, detail) => ({ event, detail }),
      navigator: { sendBeacon: () => { calls.beacon++; return mode !== 'beacon-failed'; } },
      fetch: async () => { calls.fetch++; return {}; }, window: {},
    };
    if (mode !== 'absent' && mode !== 'beacon-failed') scope.codexPlusHostBridge = () => {
      calls.bridge++;
      if (mode === 'throw') throw new Error('fixture');
      if (mode === 'rejected') return Promise.reject(new Error('fixture'));
      return Promise.resolve({ status: mode === 'success' ? 'ok' : 'failed' });
    };
    vm.createContext(scope);
    vm.runInContext(extract(source, 'sendCodexPlusDiagnostic'), scope);
    await scope.sendCodexPlusDiagnostic('fixture', {});
    assert.equal(calls.beacon, mode === 'success' ? 0 : 1, mode);
    assert.equal(calls.fetch, mode === 'beacon-failed' ? 1 : 0, mode);
    assert.equal(calls.bridge, ['absent', 'beacon-failed'].includes(mode) ? 0 : 1, mode);
  }
  console.log('diagnostic bridge/fallback: 6 cases passed');
}

async function slashSkills(page) {
  await page.setViewportSize({ width: 520, height: 360 });
  await page.setContent(`<!doctype html><style>
    body { background:#242428; color:white; font:14px/36px system-ui }
    #commands, #editor { position:fixed; left:20px; width:480px; background:#323236; border-radius:10px }
    #commands { bottom:68px; display:flex; flex-direction:column; max-height:260px; overflow-y:auto }
    #items { padding-inline:12px }
    #editor { bottom:12px; height:48px }
  </style><div id="editor" contenteditable="true"></div>`);
  await page.evaluate(() => {
    window.postJson = async () => ({ status: 'ok', skills: [{ id: 'pdf' }, { id: 'review' }] });
  });
  await page.addScriptTag({ content: shard('96-composer-helpers.js') });
  await page.locator('#editor').press('/');
  const bar = page.locator('#codex-plus-slash-skills-bar');
  await bar.waitFor();
  // 命中 Skills 缓存时，原生浮层可能要等下一次渲染才挂载。
  await page.evaluate(() => {
    document.body.insertAdjacentHTML('beforeend', `<div data-composer-overlay-floating-ui="true">
      <div id="commands" role="listbox" data-mention-list-scroll-area>
        <div id="items"></div>
      </div></div>`);
    const editor = document.querySelector('#editor');
    const items = document.querySelector('#items');
    for (const name of ['Archive', 'Branch', 'Compact', 'Feedback', 'Model', 'Permissions', 'Review', 'Status']) {
      const command = document.createElement('div');
      command.setAttribute('role', 'option');
      command.textContent = name;
      command.addEventListener('click', () => {
        editor.textContent = name;
        editor.dispatchEvent(new InputEvent('input', { bubbles: true }));
      });
      items.appendChild(command);
    }
    editor.setAttribute('aria-controls', 'commands');
  });
  const list = page.locator('#commands');
  await list.evaluate(node => { node.scrollTop = node.scrollHeight; });
  assert.ok(await list.evaluate(node => node.scrollTop > 0));
  const items = await page.locator('#items').boundingBox();
  const skills = await bar.boundingBox();
  const menu = await list.boundingBox();
  if (output) await page.screenshot({ path: path.join(output, 'slash-skills.png') });
  assert.ok(items.y + items.height <= skills.y, 'Skills must follow the last command');
  assert.ok(skills.y >= menu.y && skills.y + skills.height <= menu.y + menu.height);
  assert.ok(menu.y >= 0 && menu.y + menu.height <= page.viewportSize().height);
  console.log('slash skills after scroll:', { items, skills, menu });
  const editor = page.locator('#editor');
  // 按住鼠标跨过编辑器的延迟失焦检查。
  await list.getByRole('option', { name: 'Status' }).click({ delay: 200 });
  assert.equal(await editor.textContent(), 'Status', 'last command receives click after scrolling');
  assert.equal(await bar.count(), 0);
  await page.locator('#items').evaluate(node => {
    node.replaceChildren(...Array.from(node.children).slice(0, 3));
    node.children[1].tabIndex = -1;
  });
  await editor.fill('/');
  await bar.waitFor();
  await list.getByRole('option', { name: 'Branch' }).click();
  assert.equal(await editor.textContent(), 'Branch', 'focusable command receives click in a short menu');
  assert.equal(await bar.count(), 0);
  await editor.fill('/');
  await bar.getByText('$pdf').click();
  assert.match(await editor.textContent(), /^\$pdf\s$/);
}

async function browserChecks() {
  const { chromium } = require('playwright');
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CODEX_TEST_BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const compatibility = fs.readFileSync(path.join(root, 'assets/inject/dream-skin-native-shell-compat.css'), 'utf8');
    const artwork = 'data:image/png;base64,' + fs.readFileSync(path.join(root, 'assets/inject/dream-skin-default.png')).toString('base64');
    let count = 0;
    for (const os of ['darwin', 'win32']) for (const mode of ['ambient', 'full']) for (const image of ['builtin', 'managed', 'selected']) {
      const base = fs.readFileSync(path.join(root, `assets/inject/upstream/dream-skin/${os === 'darwin' ? 'macos' : 'windows'}/dream-skin.css`), 'utf8');
      await page.setContent(`<style>@layer theme,base,components,utilities;@layer utilities{.bg-token-main-surface-primary{background:rgb(240,240,240)!important}}#surface{width:500px;height:120px}#art{position:absolute;inset:0;width:500px;height:120px;z-index:-1}</style><style>${base}</style>
        <main data-app-shell-main-surface><img id="art" src="${artwork}"><div id="surface" class="bg-token-main-surface-primary h-full w-full"></div>
        <div data-codex-composer-root><div id="composer" class="bg-token-main-surface-primary h-full w-full"></div></div>
        <div role="dialog"><div id="dialog" class="bg-token-main-surface-primary h-full w-full"></div></div></main>`);
      await page.evaluate(({os,mode,image}) => {
        Object.assign(document.documentElement.dataset, {dreamSkin:'active',codexOs:os,dreamTaskMode:mode,dreamArtWide:'true',fixtureImage:image});
      }, { os, mode, image });
      assert.ok(await page.$eval('#art', async node => { await node.decode(); return node.naturalWidth > 0; }), 'fixture PNG decodes');
      const color = id => page.$eval(id, node => getComputedStyle(node).backgroundColor);
      assert.equal(await color('#surface'), 'rgb(240, 240, 240)', 'fixture reproduces layered native obstruction');
      if (output && os === 'darwin' && mode === 'ambient' && image === 'builtin') await page.screenshot({ path: path.join(output, 'native-layer-before.png') });
      await page.addStyleTag({content: compatibility});
      assert.equal(await color('#surface'), 'rgba(0, 0, 0, 0)', `${os}/${mode}/${image}`);
      for (const id of ['#composer', '#dialog']) assert.equal(await color(id), 'rgb(240, 240, 240)', id);
      if (output && os === 'darwin' && mode === 'ambient' && image === 'builtin') await page.screenshot({ path: path.join(output, 'native-layer-after.png') });
      await page.evaluate(() => document.documentElement.removeAttribute('data-dream-skin'));
      assert.equal(await color('#surface'), 'rgb(240, 240, 240)', 'disabled skin restores native surface');
      count++;
    }
    console.log(`real computed-style layer matrix with PNG decode: ${count} cases passed`);
    await slashSkills(page);
    if (output) fs.writeFileSync(path.join(output, 'results.json'), JSON.stringify({ browser: browser.version(),
      themeCascadeCases: count, fixturePngDecoded: true, diagnosticsCases: 6,
      scope: 'Synthetic DOM with repository base CSS and important native utility fixture; not real Windows MSIX acceptance.' }, null, 2));
  } finally { await browser.close(); }
}

(async () => {
  if (process.argv.includes('--browser')) await browserChecks(); else await diagnostics();
})().catch(error => { console.error(error); process.exit(1); });
