import assert from "node:assert/strict";
import { test } from "node:test";
import { DatabaseSync } from "node:sqlite";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { tracker, aggregate } from "../tools/task-session-links/backend.mjs";

test("只有全部正常结束才验收；继续运行、断开、中断和手动终态", () => {
  for (const other of ["idle","aborted","unknown","finished"]) {
    assert.equal(aggregate("todo", ["running",other]), "in_progress");
    assert.equal(aggregate("in_review", [other,"running"]), "in_progress");
    assert.equal(aggregate("in_progress", ["finished",other]), other === "finished" ? "in_review" : "in_progress");
  }
  for (const status of ["done","blocked","cancelled"]) {
    assert.equal(aggregate(status, ["running"]), status);
    assert.equal(aggregate(status, ["finished"]), status);
  }
  assert.equal(aggregate("todo", []), "todo");
  assert.equal(aggregate("backlog", ["finished","finished"]), "in_review");
});

test("两套实例同号任务隔离、混合关联、重新运行、原子更新和跨区块长记录", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "task-links-fixture-"));
  function fixture(name) {
    const tasks = path.join(tmp,name,"tasks"), sqlite = path.join(tmp,name,"sqlite-home"), home = path.join(tmp,name,"codex-home");
    for (const dir of [tasks,sqlite,path.join(home,"sessions")]) fs.mkdirSync(dir,{recursive:true});
    const md = path.join(tasks,"1.md");
    const text = '---\ntitle: "测试"\nstatus: "todo"\nupdatedAt: 1\nstatusAt: 1\ncustom: "保留"\n---\n\n正文\nstatus: "done"\n';
    fs.writeFileSync(md, text);
    const db = new DatabaseSync(path.join(sqlite,"state_5.sqlite"));
    db.exec("CREATE TABLE threads(id TEXT PRIMARY KEY, first_user_message TEXT, rollout_path TEXT, archived INTEGER); CREATE TABLE project_roots(project_id TEXT, path TEXT, position INTEGER)");
    db.prepare("INSERT INTO project_roots VALUES (?, ?, 0)").run(name,"/demo");
    const file = id => path.join(home,"sessions",id+".jsonl");
    for (const id of ["manual","native","archived","other"]) {
      db.prepare("INSERT INTO threads VALUES(?,?,?,?)").run(id,id==="manual"?"之前的对话":id==="other"?"[T-10] 同前缀":"[T-1] 标题",file(id),Number(id==="archived"));
      fs.writeFileSync(file(id),'{"type":"event_msg","payload":{"type":"task_started"}}'+"\n");
    }
    db.close();
    const worker = tracker({tasks,sqlite,home});
    return {md,text,file,worker,tasks};
  }
  const a=fixture("worker"), b=fixture("main");
  const sync = (ids=["manual","native","manual"])=>a.worker.sync({dir:a.tasks,links:{1:ids}});
  const event = (id,type)=>fs.appendFileSync(a.file(id),JSON.stringify({type:"event_msg",payload:{type}})+"\n");
  const content=()=>fs.readFileSync(a.md,"utf8");
  assert.equal(a.worker.scope(),a.tasks);
  assert.equal(a.worker.project({root:"/demo"}),"worker");
  assert.equal(a.worker.project({root:"/absent"}),null);
  assert.throws(()=>a.worker.sync({dir:b.tasks,links:{1:["manual"]}}));
  fs.appendFileSync(a.file("manual"),JSON.stringify({type:"response_item",data:"字".repeat(170000)})+"\n");
  assert.deepEqual(sync().changed,["1"]);
  assert.match(content(),/status: "in_progress"/);
  event("native","task_complete");
  assert.deepEqual(sync().changed,[]);
  event("manual","turn_aborted");
  assert.equal(sync().states.manual,"aborted");
  assert.match(content(),/status: "in_progress"/);
  event("manual","task_started"); event("manual","task_complete");
  assert.equal(sync(["manual","missing"]).states.missing,"unknown");
  assert.match(content(),/status: "in_progress"/);
  assert.deepEqual(sync().changed,["1"]);
  assert.match(content(),/status: "in_review"/);
  assert.ok(content().endsWith('custom: "保留"\n---\n\n正文\nstatus: "done"\n'));
  const saved=content();
  assert.deepEqual(sync().changed,[]);
  assert.equal(content(),saved);
  // 旧会话已经全部结束；只打开草稿就要回到进行中，连续刷新也不能退回验收。
  assert.throws(()=>a.worker.prepare({dir:b.tasks,id:"1"}));
  const prepare=()=>a.worker.prepare({dir:a.tasks,id:"1"});
  const waitForDraft=draft=>a.worker.sync({dir:a.tasks,links:{1:["manual"]},pending:{1:draft}});
  const draft=prepare();
  assert.deepEqual(draft.before,["native"]);
  assert.deepEqual(waitForDraft(draft).changed,["1"]);
  assert.deepEqual(waitForDraft(draft).released,[]);
  assert.match(content(),/status: "in_progress"/);
  assert.deepEqual(waitForDraft({...draft,cancel:true}).released,[{id:"1",token:draft.token}]);
  assert.match(content(),/status: "in_review"/);

  const next=prepare();
  waitForDraft(next);
  const db=new DatabaseSync(path.join(tmp,"worker","sqlite-home","state_5.sqlite"));
  db.prepare("INSERT INTO threads VALUES(?,?,?,0)").run("new","[T-1] 标题",a.file("new"));
  db.close();
  event("new","task_started");
  assert.deepEqual(waitForDraft(next).released,[{id:"1",token:next.token}]);
  assert.match(content(),/status: "in_progress"/);
  event("new","task_complete"); sync();
  assert.match(content(),/status: "in_review"/);
  event("native","task_started"); sync();
  assert.match(content(),/status: "in_progress"/);
  event("native","task_complete"); event("manual","task_started"); sync();
  assert.match(content(),/status: "in_progress"/);
  assert.equal(fs.readFileSync(b.md,"utf8"),b.text);
});

test("新旧索引并存：按侧栏时间排序，全库模糊搜索、翻页、详情和状态共用当前索引", () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "task-search-"));
  const tasks = path.join(home,"tasks");
  for (const dir of ["sqlite","sessions","tasks"]) fs.mkdirSync(path.join(home,dir));
  const worker = tracker({home,sqlite:home,tasks});
  const file = path.join(home,"sessions","recent.jsonl");
  const schema = "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, first_user_message TEXT, archived INTEGER, updated_at INTEGER, name TEXT, title TEXT, cwd TEXT, recency_at_ms INTEGER, source TEXT)";
  const old = new DatabaseSync(path.join(home,"sqlite","state_5.sqlite"));
  old.exec(schema);
  old.exec("INSERT INTO threads(id,archived,updated_at,title) VALUES('recent',0,100,'旧名称'),('gone',0,101,'旧记录')");
  old.close();
  assert.equal(worker.search({}).total,2);
  const db = new DatabaseSync(path.join(home,"state_5.sqlite"));
  db.exec(schema);
  const put = db.prepare("INSERT INTO threads VALUES(?,?,?,?,?,?,?,?,?,?)");
  put.run("recent",file,"请看附件",0,1000,"整理演示文档 PPT","原始标题","/docs",900000,"vscode");
  put.run("gone",file,"",1,1300,"归档",null,null,null,"vscode");
  put.run("child",file,"",0,1400,"内部任务",null,null,null,'{"subagent":{"thread_spawn":{}}}');
  for(let i=0;i<42;i++) put.run("s-"+i,file,"消息 "+i,0,500+i,null,"历史会话 "+i,"/demo/api",null,"vscode");
  put.run("last",file,"继续优化吞吐",0,1500,null,"原始文本","/demo/portal",200000,"vscode");
  fs.writeFileSync(path.join(home,"session_index.jsonl"),'{"id":"last","thread_name":"旧名"}\n坏行\n{"id":"last","thread_name":"DemoAppV2 升级到 2.6"}\n');
  const first = worker.search({});
  assert.equal(first.total,44);
  assert.equal(first.pages,3);
  assert.equal(first.items.length,20);
  assert.equal(first.items[0].title,"整理演示文档 PPT");
  assert.equal(worker.session({id:"recent"}).title,first.items[0].title);
  db.exec("UPDATE threads SET recency_at_ms=1600000 WHERE id='last'");
  const second=worker.search({page:2,token:first.token}), tail=worker.search({page:3,token:first.token});
  assert.equal(tail.items.at(-1).id,"last");
  assert.equal(new Set([...first.items,...second.items,...tail.items].map(s=>s.id)).size,44);
  assert.equal(worker.search({}).items[0].id,"last");
  for(const query of ["ＤＭＡＰ 2.6","吞吐 portal","升级 继续","demoappV2"]) {
    assert.deepEqual(worker.search({query}).items.map(s=>s.id),["last"]);
  }
  assert.equal(worker.search({query:"演文ppt"}).items[0].id,"recent");
  assert.equal(worker.search({query:"历史会话",page:3}).items.length,2);
  assert.equal(worker.search({query:"未匹配"}).total,0);
  fs.writeFileSync(file,'{"type":"event_msg","payload":{"type":"task_started"}}\n');
  fs.writeFileSync(path.join(tasks,"1.md"),'---\nstatus: "todo"\n---\n');
  assert.equal(worker.sync({dir:tasks,links:{1:["recent"]}}).states.recent,"running");
  db.close();
});
