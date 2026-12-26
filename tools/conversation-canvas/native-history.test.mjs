import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
import {readNativeHistory,isExportSizeError} from './native-history.mjs';
import {messageDigest,organizeLong} from './long-organizer.mjs';
import {buildGraph} from './model.mjs';

test('size limit detection does not hide unrelated errors',()=>{
  assert.equal(isExportSizeError('会话文件超过分享大小限制'),true);
  assert.equal(isExportSizeError('Permission denied'),false);
});

test('durable per-page history checkpoints resume after a failed read without losing or duplicating messages',async()=>{
  const disk=new Map(),cache={get:async key=>structuredClone(disk.get(key)),set:async(key,value)=>{disk.set(key,structuredClone(value));},delete:async key=>disk.delete(key)};
  let fail=true;const seen=[];
  const send=async(method,p)=>{
    if(method==='thread/turns/list')return {data:[{id:'t',status:'completed'}]};
    seen.push(p.cursor);
    if(p.cursor==='p2'&&fail)throw Error('network interrupted');
    const id=p.cursor===null?'first':'last';
    return {data:[{type:'userMessage',id,content:[{text:id==='last'?'末尾消息'.repeat(80000):'最初方案'}]}],nextCursor:p.cursor===null?'p2':null};
  };
  await assert.rejects(readNativeHistory(send,'thread',cache),/interrupted/);
  assert.equal(disk.get('thread:t:partial').cursor,'p2');
  fail=false;const messages=await readNativeHistory(send,'thread',cache);
  assert.deepEqual(seen,[null,'p2','p2']);assert.deepEqual(messages.map(m=>m.id),['first','last']);assert.equal(messages[1].text.length,320000);
  assert.equal(disk.has('thread:t:partial'),false);
});
test('paged history includes early and latest messages, filters large tools and reuses completed turns',async()=>{
  let itemCalls=0;const cache=new Map();
  const send=async(method,p)=>{
    if(method==='thread/turns/list')return p.cursor===null?{data:[{id:'t1',status:'completed'}],nextCursor:'older'}:{data:[{id:'t2',status:'inProgress'}],nextCursor:null};
    itemCalls++;
    if(p.turnId==='t2')return {data:[{turnId:'t2',item:{type:'agentMessage',id:'a2',text:'最新回复'}}]};
    return p.cursor===null?{data:[{turnId:'t1',item:{type:'commandExecution',id:'tool',output:'x'.repeat(17*1024*1024)}},{turnId:'t1',item:{type:'userMessage',id:'u1',content:[{type:'text',text:'最初的目标'}]}}],nextCursor:'items-2'}:{data:[{turnId:'t1',item:{type:'agentMessage',id:'a1',text:'最初的结果',phase:'final_answer'}}]};
  };
  const first=await readNativeHistory(send,'thread',cache);
  assert.deepEqual(first.map(m=>m.id),['u1','a1','a2']);
  assert.equal(buildGraph(first,{nodes:[{id:'saved',lane:'main',sources:['u1']}]}).nodes[0].id,'saved');
  assert.equal(itemCalls,3);
  assert.deepEqual(await readNativeHistory(send,'thread',cache),first);
  assert.equal(itemCalls,4);
});
test('oversized item pages reduce page size and do not silently return empty history',async()=>{
  const sizes=[];
  const result=await readNativeHistory(async(method,p)=>{
    if(method==='thread/turns/list')return {data:[{id:'t',status:'completed'}]};
    sizes.push(p.limit);if(p.limit>8)throw Error('decoded message length too large');
    return {data:[{type:'userMessage',id:'u',content:[{text:'内容'}]}]};
  },'thread');
  assert.deepEqual(sizes,[32,16,8]);assert.equal(result.length,1);
});

test('legacy completed-turn caches regain navigation metadata from the current turn directory',async()=>{
  const cache=new Map([['thread:old-turn',[{id:'old-message',role:'assistant',text:'已完成的尝试',phase:'commentary'}]]]);
  const result=await readNativeHistory(async method=>{assert.equal(method,'thread/turns/list');return {data:[{id:'old-turn',status:'completed'}]};},'thread',cache);
  assert.equal(result[0].turnId,'old-turn');assert.equal(result[0].turnStatus,'completed');assert.equal(result[0].id,'old-message');
});
test('repeated cursors, foreign turns and cancelled reads fail explicitly',async()=>{
  await assert.rejects(readNativeHistory(async()=>({data:[],nextCursor:'same'}),'thread'),/游标重复/);
  await assert.rejects(readNativeHistory(async method=>method==='thread/turns/list'?{data:[{id:'t'}]}:{data:[{turnId:'wrong',item:{}}]},'thread'),/不匹配/);
  const controller=new AbortController();controller.abort();
  await assert.rejects(readNativeHistory(()=>{throw Error('must not call');},'thread',new Map(),()=>{},controller.signal),{name:'AbortError'});
});

// 走面板的刷新、整理和卸载入口，跨脚本重载只保留模拟的持久化记录和原生会话。
const source=name=>readFileSync(new URL('src/'+name+'.js',import.meta.url),'utf8');
const panelSource=source('canvas-panel').replace('/* canvas-model */',()=>source('native-sidechat'));
const thread='11111111-1111-1111-1111-111111111111';
function panelFixture(){
  const records=new Map(),sides=new Map(),requests=[],creations=[];
  const turn={id:'turn',status:'completed'};
  const fixture={turn,records,sides,requests,creations,answer:'最后的回答',reads:0};
  const manager={
    getHostId:()=>'local',
    getConversation:id=>id===thread?{cwd:'/fixture'}:sides.get(id),
    async sendRequest(method){
      if(method==='thread/turns/list'){
        fixture.reads++;
        if(fixture.read)return fixture.read();
        return {data:[turn]};
      }
      assert.equal(method,'thread/items/list');
      return {data:[{id:'answer',type:'agentMessage',phase:'final_answer',text:fixture.answer}]};
    },
  };
  const native={
    kr(){},ESt:()=>manager,
    async Q1(scope,host,options,hooks){
      assert.equal(options.input.length,0);
      creations.push(hooks);
      if(fixture.unknown)return {status:'outcome-unknown',conversationId:fixture.candidate};
      const conversationId='side-'+creations.length;
      sides.set(conversationId,{ephemeral:true,sideConversation:true,turns:[]});
      return {status:'created',conversationId};
    },
    async Mr({context,targetConversationId}){
      const requestId=context.prompt.match(/"requestId":"([^"]+)"/)[1];
      const parts=JSON.parse(context.prompt.split('本批资料：')[1].split('\n')[0]);
      requests.push({requestId,parts,targetConversationId});
      const node={id:'b1_root',parent:null,lane:'main',title:'目标',summary:'摘要',description:'说明',status:'完成',sources:parts.map(p=>p.partId)};
      const text=JSON.stringify({requestId,upserts:[node]});
      sides.get(targetConversationId).turns.push({turnId:'done',status:'completed',items:[{type:'agentMessage',text}]});
      return 'done';
    },
  };
  fixture.mount=()=>{
    const elements=new Map();
    const node=id=>{
      if(!elements.has(id))elements.set(id,element());
      return elements.get(id);
    };
    const element=()=>({
      getElementById:node,querySelector:node,attachShadow:element,classList:{toggle(){}},dataset:{},
      append(){},before(){},remove(){},setAttribute(){},addEventListener(){},replaceChildren(){},
    });
    const scope={get(){},value:{routeKind:'local-thread',conversationId:thread}};
    const main={'__reactFiber$test':{memoizedState:{memoizedState:{current:scope}}}};
    const document={head:element(),body:element(),createElement:element,getElementById:()=>null,
      querySelectorAll:selector=>selector.startsWith('[contenteditable]')?[main]:[]};
    const window={addEventListener(){},removeEventListener(){},async __codexSessionDeleteBridge(){return {status:'error',message:'会话文件超过分享大小限制'};}};
    window.top=window;
    class Observer{observe(){}disconnect(){}}
    vm.runInNewContext(panelSource,{
      window,document,location:{href:'app://-/thread/'+thread},ResizeObserver:Observer,MutationObserver:Observer,
      crypto,AbortController,setTimeout,clearTimeout,setInterval(){},clearInterval(){},cancelAnimationFrame(){},
      async canvasStore(key,value){
        if(value!==undefined)records.set(key,structuredClone(value));
        return structuredClone(records.get(key));
      },
      localStorage:{getItem:()=>null},annotationIndex:{},persistentHistoryCache:()=>new Map(),
      loadNativeRuntime:async()=>native,readNativeHistory,isExportSizeError,messageDigest,organizeLong,buildGraph,
      apiConfig:config=>config,createApiOrganizer:()=>({dispose(){}}),nativeApiRequest(){assert.fail('unexpected API request');},
      treeMarkup:()=>'',createTaskCanvas:()=>({context(){},refresh(){},dispose(){},update:()=>({cards:[],pending:[]})}),
    });
    return {refresh:node('retry').onclick,organize:node('organize').onclick,close:window.__conversationCanvasCleanup,node};
  };
  return fixture;
}

test('面板增量整理包含仅状态变为已完成的回答，更新时间变化使旧分页缓存失效',async()=>{
  const fixture=panelFixture(),panel=fixture.mount();
  fixture.turn.status='inProgress';
  await panel.organize();
  assert.equal(fixture.requests.length,0);
  fixture.turn.status='completed';
  await panel.organize();
  assert.equal(fixture.requests.length,1);
  assert.equal(fixture.requests[0].parts[0].text,fixture.answer);
  fixture.turn.updatedAt=1;
  await panel.organize();
  assert.equal(fixture.requests.length,1);
  fixture.turn.updatedAt=2;
  fixture.answer='更新后的回答';
  assert.equal((await panel.refresh()).messages[0].text,fixture.answer);
});

test('直接刷新或复用中的刷新失败均保留上次进度，成功重试时才调用模型',async()=>{
  const fixture=panelFixture(),panel=fixture.mount();
  await panel.refresh();
  fixture.read=async()=>{throw Error('read failed');};
  await panel.organize();
  assert.match(panel.node('connection').textContent,/读取失败/);
  assert.doesNotMatch(panel.node('organization-status').textContent,/整理完成/);
  assert.equal(fixture.requests.length,0);
  assert.equal(fixture.records.size,0);
  const deferred=Promise.withResolvers();
  fixture.read=()=>deferred.promise;
  const first=panel.refresh(),second=panel.organize();
  await new Promise(setImmediate);
  assert.equal(fixture.reads,3);
  deferred.reject(Error('shared read failed'));
  await Promise.all([first,second]);
  assert.match(panel.node('connection').textContent,/shared read failed/);
  assert.equal(fixture.requests.length,0);
  assert.equal(fixture.records.size,0);
  fixture.read=null;
  await panel.organize();
  assert.equal(fixture.requests.length,1);
  const previous=fixture.records.get('tree:'+thread);
  fixture.read=async()=>{throw Error('offline');};
  await panel.organize();
  assert.equal(fixture.records.get('tree:'+thread),previous);
});

test('重载后先核对侧边会话，或重建空白会话继续原批次，忽略旧回执',async()=>{
  for(const scenario of ['reload','legacy','candidate','retry']){
    const fixture=panelFixture(),first=fixture.mount();
    fixture.unknown=true;
    const candidate=scenario==='candidate'?'accepted':undefined;
    fixture.candidate=candidate;
    await first.organize();
    const saved=fixture.records.get('tree:'+thread);
    assert.ok(saved.job.session.creationId);
    assert.equal(saved.job.session.phase,'creating-unknown');
    assert.equal(fixture.requests.length,0);
    if(scenario==='legacy')delete saved.job.session.creationId;
    if(scenario!=='retry')first.close();
    if(candidate)fixture.sides.set(candidate,{ephemeral:true,sideConversation:true,turns:[]});
    fixture.unknown=false;
    const next=scenario==='retry'?first:fixture.mount();
    await next.refresh();
    assert.equal(next.node('organize').textContent,'重建并继续');
    await next.organize();
    assert.equal(fixture.creations.length,candidate?1:2);
    assert.equal(fixture.requests.length,1);
    assert.equal(fixture.requests[0].requestId,saved.job.pending.requestId);
    assert.equal(fixture.requests[0].targetConversationId,candidate||'side-2');
    fixture.sides.set('late',{ephemeral:true,sideConversation:true,turns:[]});
    await fixture.creations[0].onSettled({status:'created',conversationId:'late'});
    assert.equal(fixture.records.get('tree:'+thread).job,null);
  }
});

test('侧边会话仍待确认时，刷新失败不会作废随后到达的有效回执',async()=>{
  const fixture=panelFixture(),panel=fixture.mount();
  fixture.unknown=true;
  await panel.organize();
  fixture.read=async()=>{throw Error('offline');};
  await panel.organize();
  assert.match(panel.node('organization-status').textContent,/最新内容/);
  fixture.sides.set('accepted',{ephemeral:true,sideConversation:true,turns:[]});
  await fixture.creations[0].onSettled({status:'created',conversationId:'accepted'});
  assert.equal(panel.node('organize').textContent,'继续整理');
  fixture.read=null;
  await panel.organize();
  assert.equal(fixture.creations.length,1);
  assert.equal(fixture.requests.length,1);
  assert.equal(fixture.requests[0].targetConversationId,'accepted');
});
