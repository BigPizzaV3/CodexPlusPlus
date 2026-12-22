// 在临时浏览器和临时 SQLite 索引里加载仓库面板与拓展，不访问实际用户数据。
// 需要 Playwright；TASK_LINKS_CHROME 可指定本机 Chromium 可执行文件。
const { chromium } = require('playwright');
const fs = require('node:fs'), assert = require('node:assert/strict');
const path = require('node:path');
const readShard = file => fs.readFileSync(path.join(__dirname, '../assets/inject/renderer-inject',file),'utf8');
const board=readShard('47-task-board-page.js'), style=readShard('10-style.js');
const css=style.slice(style.indexOf('/* 「任务面板」页'),style.indexOf('/* 拓展与推荐内容使用原生插件页面')).replaceAll('$'+'{codexPlusPageClass}','codex-plus-page-overlay');
(async()=>{
 const browser=await chromium.launch({executablePath:process.env.TASK_LINKS_CHROME,headless:true,args:['--disable-background-networking']});
 try {
 const page=await browser.newPage({viewport:{width:1100,height:720}});
 const errors=[];page.on('pageerror',e=>{errors.push(e.message);console.error(e)});
 await page.route('**/*',r=>r.fulfill({contentType:'text/html',body:'<!DOCTYPE html><meta charset="utf-8"><div data-app-shell-workspace></div>'}));
 await page.goto('https://test.invalid/');
 await page.addStyleTag({content:'html[data-codex-plus-page-open] main{visibility:hidden} body {margin:0;font:13px -apple-system,sans-serif;--codex-plus-text:#222;--codex-plus-bg-primary:#fff;--codex-plus-bg-elevated:#fff;--codex-plus-bg-hover:#eee;--codex-plus-text-tertiary:#767676;--codex-plus-text-secondary:#555} *{box-sizing:border-box} .codex-plus-modal-content{height:100vh;background:#fff} button,input,textarea{font-family:inherit}'+css});
 await page.evaluate(()=>{
  Object.assign(window,{codexPlusPageClass:'codex-plus-page-overlay',codexPlusTaskBoardTab:'task-board',escapeHtml:s=>String(s).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('"','&quot;'),
    navigateCodexPlusPage:()=>false,closeCodexPlusPage(){window.__codexPlusExtensionPageCleanup?.();document.querySelector('.codex-plus-task-page')?.remove()},markCodexPlusExtensionNode(){},applyCodexPlusTheme(){},applyCodexPlusZoom(){},mountCodexPlusPage:o=>{window.__codexPlusPageLayoutTargets={overlay:o};document.documentElement.dataset.codexPlusPageOpen="true";document.querySelector('[data-app-shell-workspace]').append(o)},setCodexPlusSidebarNavActive(){},returnFromCodexPlusPage:()=>closeCodexPlusPage(),
    tasks:['核对登录流程','更新使用说明'].map((title,i)=>({title,id:i+1,body:'验证登录与退出，记录测试结果。',status:'todo',statusAt:Date.now(),updatedAt:Date.now(),createdAt:Date.now(),project:'/demo/portal'})),
    runs:[{taskId:1,threadId:'auto',title:'登录页回归测试',state:'running',updatedAt:Date.now()}],actions:[],
    async postJson(route,args){actions.push(args);return {status:'ok',tasks,runs,dir:'/demo/tasks',projects:[]}}
  });
  window.addEventListener('message',e=>{if(e.data.type==='navigate-to-route') {window.opened=e.data.path; if(e.data.path==='/'){window.draft=e.data.state}}});
 });
 await page.addScriptTag({content:board});
 await page.evaluate(()=>openCodexPlusTaskBoardPage());
 const click=s=>page.locator(s).first().click({timeout:2500});
 await click('[data-codex-task-open="1"]');
 await page.waitForSelector('.codex-plus-task-primary',{timeout:2000});
 const preview=process.env.TASK_LINKS_PREVIEW;
 const detail=page.locator('[data-codex-task-detail]');
 if (preview) await detail.screenshot({path:path.join(preview,'board.png')});
 // 用临时索引连接真实搜索后端，其他桥接请求仍然模拟。
 const {tracker}=await import('../tools/task-session-links/backend.mjs');
 const {DatabaseSync}=require('node:sqlite');
 const home=fs.mkdtempSync(path.join(require('node:os').tmpdir(),'task-picker-'));
 const db=new DatabaseSync(path.join(home,'state_5.sqlite'));
 db.exec("CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, first_user_message TEXT, archived INTEGER, name TEXT, cwd TEXT, updated_at INTEGER)");
 const data=['登录页回归测试','排查登录状态过期','检查退出后的缓存','验证移动端布局','复核登录提示语'].map((title,i)=>({id:i?'demo-'+i:'auto',title,updatedAt:1797800000,cwd:'/demo/portal'}));
   for(let i=5;i<=32;i++) data.push({id:'demo-'+i,title:i===32?'<b>参数转义</b>':['整理接口变更','核查权限配置','排查回调超时','复核部署清单'][i-5] || '历史对话 '+i,cwd:'/demo/api'});
 const insert=db.prepare("INSERT INTO threads VALUES(?, '', '', 0, ?, ?, ?)");
 data.forEach((s,i)=>insert.run(s.id,s.title,s.cwd,1797800000-i*3600));
 db.close();
 const worker=tracker({home,sqlite:home,tasks:path.join(home,'tasks')});
 await page.exposeFunction('lookup',(method,payload)=>method==='search'?worker.search(payload):worker.session(payload));
 await page.evaluate(()=>{
   const cleanup=[];
   window.codexPlus={extension(def){
    def.apply({
      backend:{async call(method,payload){
        if(method==='search'||method==='session'){
          if(payload.query==='登录')await new Promise(r=>window.finishOldQuery=r);
          if(payload.query==='error'&&!window.failedOnce){window.failedOnce=true;throw Error('fail')}
          return window.lookup(method,payload);
        }
        if(method==='scope')return '/demo/tasks';
        if(method==='project')return payload.root==='/demo/portal'?'project-1':null;
        if(method==='prepare' && payload.dir==='/demo/tasks' && payload.id==='1')return {token:'test-'+window.nativeClicks,before:['auto']};
        if(method!=='sync'||payload.dir!=='/demo/tasks')throw Error('wrong scope');
        window.links=payload.links;
        window.syncCalls=(window.syncCalls||0)+1;
        const states={'demo-1':'running','demo-2':'finished','demo-3':'aborted'};
        const changed=[];
        if(payload.links[1]?.length && window.tasks[0].status==='todo'){
          window.tasks[0].status='in_progress'; changed.push('1');
        }
        const pending=payload.pending?.[1];
        const released=[];
        if(pending){
          if(pending.cancel)released.push({id:'1',token:pending.token});
          const status=pending.cancel?'in_review':'in_progress';
          if(tasks[0].status!==status){tasks[0].status=status;changed.push('1')}
        }
        return {states,changed,released};
      }},
      setInterval:(fn,n)=>{const id=setInterval(fn,n);cleanup.push(()=>clearInterval(id))},
      storage:{keys:()=>Object.keys(localStorage),get:(k,d)=>JSON.parse(localStorage.getItem(k))??d,set:(k,v)=>localStorage.setItem(k,JSON.stringify(v)),remove:k=>localStorage.removeItem(k)},
      listen:(t,e,h,o)=>{t.addEventListener(e,h,o);cleanup.push(()=>t.removeEventListener(e,h,o))},
      onScan(){},on:(e,h)=>cleanup.push(h),toast:m=>window.lastToast=m
    });
   }};
   window.unload=()=>{for(const f of cleanup.splice(0).reverse())f()};
 });
 const ext=fs.readFileSync(path.join(__dirname,'../tools/task-session-links/renderer.js'),'utf8');
 await page.addScriptTag({content:ext});
 const wait=s=>page.waitForSelector(s,{timeout:2500});
 const count=s=>page.locator(s).count();
 const pick=()=>click('.tsl-link');
 const submit=()=>click('.tsl-foot button:last-child');
 const input=page.locator('.tsl-dialog input');
 const row=i=>page.locator('.tsl-choice').nth(i);
 const linked=()=>page.locator('.tsl-group [data-codex-task-thread]').evaluateAll(a=>a.map(x=>x.dataset.codexTaskThread));
 await pick();
 await wait('.tsl-choice');
 assert.equal(await row(0).isDisabled(),true);
 await row(1).click();await row(2).click();
 if (preview) await page.locator('.tsl-dialog').screenshot({path:path.join(preview,'picker.png')});
 await input.fill('登录'); await page.waitForFunction(()=>!!window.finishOldQuery);await input.fill('移端');await wait('.tsl-choice');await page.evaluate(()=>finishOldQuery());
 assert.equal(await count('.tsl-choice'),1);
 assert.match(await row(0).innerText(),/移动端/);
 await row(0).click();
 await page.evaluate(()=>renderCodexPlusTaskDetail());
 await submit();
 await wait('[data-codex-task-thread="demo-3"]');
 assert.deepEqual(await linked(),['demo-1','demo-2','demo-3']);
 await wait('[data-codex-task-open="1"][data-status="in_progress"]');
 assert.deepEqual(await page.locator('.tsl-state').allTextContents(),['运行中','已跑完','已中断']);
 assert.deepEqual(await page.evaluate(()=>links[1]),['demo-1','demo-2','demo-3']);
 if (preview) await detail.screenshot({path:path.join(preview,'detail.png')});
 await click('[data-codex-task-open="2"]');
 await wait('[data-task-id="2"] .tsl-link');
 assert.deepEqual(await linked(),[]);
 await pick();await row(2).click(); await page.keyboard.press('Escape');
 assert.equal(await count('dialog'),0);
 assert.equal(await count('[data-task-id="2"]'),1);
 await pick();await row(2).click(); await page.evaluate(()=>codexPlusTaskSelect(1));
 assert.equal(await count('dialog'),0);
 await click('.tsl-remove');
 assert.deepEqual(await linked(),['demo-2','demo-3']);
 await page.evaluate(()=>unload()); assert.equal(await count('.tsl-link'),0);
 await page.addScriptTag({content:ext});
 await wait('[data-codex-task-thread="demo-3"]');
 assert.deepEqual(await linked(),['demo-2','demo-3']);
 await pick(); await wait('.tsl-choice');
 assert.equal(await row(2).isDisabled(),true);
 const info=()=>page.locator('.tsl-pager .tsl-meta').innerText();
 const turn=async selector=>{await click(selector);await wait('.tsl-choice')};
 assert.equal(await info(),'共 33 条 · 第 1 / 2 页');
 assert.ok(await page.locator('.tsl-prev').isDisabled());
 assert.equal(await count('.tsl-choice'),20);
 await turn('.tsl-next');
 assert.equal(await count('.tsl-choice'),13);
 assert.ok(await page.locator('.tsl-next').isDisabled());
 assert.equal(await count('.tsl-choice b'),0);
 await row(12).click();
 await turn('.tsl-prev');
 await row(1).click();
 await turn('.tsl-next');
 assert.equal(await row(12).getAttribute('aria-pressed'),'true');
 await input.evaluate(node=>{
   node.value='参转';
   node.dispatchEvent(new InputEvent('input',{isComposing:true}));
   node.dispatchEvent(new CompositionEvent('compositionend'));
 });
 await wait('.tsl-choice');
 assert.equal(await info(),'共 1 条 · 第 1 / 1 页');
 assert.equal(await row(0).getAttribute('aria-pressed'),'true');
 await input.fill('历史');await wait('.tsl-choice');await turn('.tsl-next');
 assert.equal(await info(),'共 23 条 · 第 2 / 2 页');
 await input.fill('查无此项');await wait('.tsl-info');
 assert.ok(await page.locator('.tsl-next').isDisabled());
 await input.fill('error');await wait('.tsl-results button');await click('.tsl-results button');await wait('.tsl-info');
 await input.fill('');await wait('.tsl-choice');
 assert.equal(await row(1).getAttribute('aria-pressed'),'true');
 await row(1).click();
 await submit();await wait('[data-codex-task-thread="demo-32"]');
 // 同名会话、错误主机、被保留的后台页面都不能当作跳转成功。
 await page.evaluate(()=>{
   const workspace=document.querySelector('[data-app-shell-workspace]');
   workspace.insertAdjacentHTML('afterbegin',`
     <div data-app-shell-active-page="false"><span data-above-composer-conversation-id="demo-2"></span></div>
     <div data-app-shell-active-page="true"><span data-above-composer-conversation-id="previous"></span></div>`);
   window.activeMarker=document.querySelector('[data-app-shell-active-page=true] span');
   const nav=document.createElement('nav');
   nav.dataset.sidebarNavigationRoot='';
   document.body.prepend(nav);
   window.clicked=[];
   for(const id of ['local:demo-20','remote:demo-2','local:demo-2']){
     const row=document.createElement('div');
     row.dataset.appActionSidebarThreadId=id;
     row.dataset.appActionSidebarThreadHostId=id.split(':')[0];
     row.innerHTML='<button>菜单</button><button data-interactive-row-button="true">同名会话</button>';
     row.firstChild.onclick=()=>clicked.push('menu');
     row.lastChild.onclick=()=>{
       clicked.push(id);
       setTimeout(()=>{activeMarker.dataset.aboveComposerConversationId=id.split(':')[1]},80);
     };
     nav.append(row);
   }
   window.routes=[];
   window.addEventListener('message',e=>{
     if(e.data.type!=='navigate-to-route'||!e.data.path.startsWith('/local/'))return;
     routes.push(e.data.path);
     if(e.origin===location.origin && e.source===window && e.data.path==='/local/demo-3')
       activeMarker.dataset.aboveComposerConversationId='demo-3';
   });
 });
 const active=()=>page.evaluate(()=>activeMarker.dataset.aboveComposerConversationId);
 const closed=()=>page.waitForSelector('.codex-plus-task-page',{state:'detached',timeout:2500});
 const reopenLinks=async()=>{
   await page.evaluate(()=>openCodexPlusTaskBoardPage());
   await wait('[data-codex-task-thread="demo-2"]');
 };
 await click('[data-codex-task-thread="demo-2"] .tsl-meta');
 await closed();
 assert.equal(await active(),'demo-2');
 assert.deepEqual(await page.evaluate(()=>clicked),['local:demo-2']);
 assert.deepEqual(await page.evaluate(()=>routes),[]);
 await reopenLinks();
 // 原生侧栏行存在，但正在重绘，点击无响应；应改为在当前窗口导航。
 await page.evaluate(()=>{
   document.querySelector('nav[data-sidebar-navigation-root]').insertAdjacentHTML('beforeend',
     '<div data-app-action-sidebar-thread-id="local:demo-3"><button data-interactive-row-button="true">未就绪</button></div>');
 });
 await click('[data-codex-task-thread="demo-3"] .tsl-title');
 await closed();
 assert.equal(await active(),'demo-3');
 assert.deepEqual(await page.evaluate(()=>routes),['/local/demo-3']);
 await reopenLinks();
 await page.evaluate(()=>{
   const pane=activeMarker.parentElement;
   pane.__reactFiber$test={memoizedProps:{value:{router:{
     state:{location:{pathname:'/local/demo-3'}},
     navigate(path){
       window.routerTarget=path;
       if(path==='/local/demo-32')activeMarker.dataset.aboveComposerConversationId='demo-32';
     }
   }}}};
 });
 await click('[data-codex-task-thread="demo-32"]');
 await closed();
 assert.equal(await active(),'demo-32');
 assert.equal(await page.evaluate(()=>window.routerTarget),'/local/demo-32');
 // 已在目标会话时直接显示，不再触发导航。
 await reopenLinks();
 await page.evaluate(()=>{window.routerTarget=null});
 await click('[data-codex-task-thread="demo-32"] .tsl-title');
 await closed();
 assert.equal(await page.evaluate(()=>window.routerTarget),null);
 assert.deepEqual(await page.evaluate(()=>routes),['/local/demo-3']);
 await reopenLinks();
 await page.evaluate(()=>{
   document.querySelector('nav[data-sidebar-navigation-root]').remove();
   delete activeMarker.parentElement.__reactFiber$test;
 });
 await click('[data-codex-task-thread="demo-2"]');
 await page.waitForFunction(()=>window.lastToast?.includes('未能打开'),null,{timeout:5500});
 assert.equal(await active(),'demo-32');
 assert.equal(await count('.codex-plus-task-page'),1);
 await page.evaluate(()=>{
   closeCodexPlusPage();
   document.querySelectorAll('[data-app-shell-active-page]').forEach(node=>node.remove());
 });
 const previous=await page.evaluate(()=>window.syncCalls);
 await page.waitForFunction(n=>window.syncCalls>n,previous,{timeout:4500});
 assert.deepEqual(await page.evaluate(()=>links[1]),['demo-2','demo-3','demo-32']);
 const main=await browser.newPage();
 await main.route('**/*',r=>r.fulfill({contentType:'text/html',body:'<!DOCTYPE html>'}));
 await main.goto('https://main.invalid/');
 await main.evaluate(()=>window.addEventListener('message',e=>{if(e.data?.type==='navigate-to-route')window.route=e.data}));
 // 模拟同一窗口中首页已选中，但任务覆盖页不会随路由消息自行消失。
 await page.evaluate(()=>{
   window.nativeClicks=0;
   new MutationObserver(()=>{
     if (window.__codexPlusPageLayoutTargets?.overlay?.isConnected===false){
       window.__codexPlusPageLayoutTargets=null;
       closeCodexPlusPage();
       delete document.documentElement.dataset.codexPlusPageOpen;
     }
   }).observe(document.body,{childList:true,subtree:true});
   document.body.insertAdjacentHTML('beforeend','<aside data-sidebar-navigation-root><button aria-label="新聊天" aria-current="page">新聊天</button></aside><main></main>');
   document.querySelector('[aria-label="新聊天"]').onclick=()=>{
     window.nativeClicks++;
     setTimeout(()=>{
       if(window.noEditor)return;
       document.querySelector('main').innerHTML='<div data-composer-placement="home"><div contenteditable="true" class="ProseMirror"></div></div>';
       document.querySelector('.ProseMirror').innerText=window.existingDraft||'';
     },100);
   };
   tasks[0].status='in_review';
   runs[0].state='finished';
   localStorage.setItem('["/demo/tasks","1"]',JSON.stringify(['demo-2']));
   window.pendingKey='pending:["/demo/tasks","1"]';
 });
 const reopen=async()=>{
   await page.evaluate(()=>openCodexPlusTaskBoardPage());
   await wait('[data-codex-task-open="1"]');
   await click('[data-codex-task-open="1"]');
   await wait('.tsl-link');
 };
 const start=()=>click('[data-codex-task-action="start"]');
 for(let i=0;i<2;i++){
   await page.evaluate(i=>{
     if(i)tasks[0].project=null;
     document.querySelector('main').replaceChildren();
     window.draft=null;
     localStorage.setItem('codex-plus-task-board-filter','in_review');
   },i);
   await reopen();
   await page.locator('[data-codex-task-field="body"]').fill('第一行\n第二行');
   await start();
   await page.waitForSelector('.codex-plus-task-page',{state:'detached',timeout:2500});
   await page.waitForFunction(()=>localStorage.getItem(pendingKey)&&tasks[0].status==='in_progress',null,{timeout:2500});
   assert.equal(await page.evaluate(()=>nativeClicks),i+1);
   assert.equal(await page.locator('.ProseMirror').innerText().then(s=>s.replace(/\s+/g,' ').trim()),'[T-1] 核对登录流程 第一行 第二行');
   const draft=await page.evaluate(()=>window.draft);
   if(!i){
     assert.equal(draft.prefillPrompt,undefined);
     assert.equal(draft.codexAppMode,'codex');
     assert.deepEqual(draft.project,{type:'local',projectId:'project-1'});
   }
   assert.equal(await main.evaluate(()=>window.route),undefined);
   assert.equal(await page.evaluate(()=>localStorage.getItem('codex-plus-task-board-filter')),'in_progress');
   await reopen();
   await click('.tsl-waiting button');
   await page.waitForFunction(()=>!localStorage.getItem(pendingKey)&&tasks[0].status==='in_review',null,{timeout:2500});
   await page.evaluate(()=>closeCodexPlusPage());
 }
 await page.evaluate(()=>{
   tasks[0].project='/demo/portal';
   window.existingDraft='不要覆盖的草稿';
   document.querySelector('main').replaceChildren();
   localStorage.setItem('codex-plus-task-board-filter','in_review');
 });
 await reopen();await start();
 await page.waitForFunction(()=>window.lastToast?.includes('未覆盖'),null,{timeout:2500});
 assert.equal(await page.locator('.ProseMirror').innerText(),'不要覆盖的草稿');
 assert.equal(await page.evaluate(()=>tasks[0].status),'in_review');
 await page.evaluate(()=>{document.querySelector('main').replaceChildren();window.noEditor=true});
 await reopen();await start();
 await page.waitForFunction(()=>window.lastToast?.includes('未能确认'),null,{timeout:6000});
 assert.equal(await page.evaluate(()=>localStorage.getItem(pendingKey)),null);
 assert.equal(await page.evaluate(()=>tasks[0].status),'in_review');
 assert.deepEqual(await page.evaluate(()=>actions.filter(a=>a.action==='start')),[]);
 assert.deepEqual(errors,[]);
 console.log('PASS: multi-select, stale results, escape, redraw, task isolation, unlink, reload, fuzzy search, paging, linked chat identity, sidebar fallback, failed navigation and repeated starts.');
 } finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1})
