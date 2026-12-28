const assert = require("node:assert/strict");
const { webcrypto } = require("node:crypto");
const { test } = require("node:test");
const create = require("./native-predictions-cache.js");

// 只替代浏览器的两个存储接口。加解密和不同实例间的密钥读取走实际实现。
function fixture() {
  const keys = new Map(), records = new Map();
  const root = {
    crypto: webcrypto,
    localStorage: {
      getItem: name => records.get(name) ?? null,
      setItem: (name, value) => records.set(name, value),
      removeItem: name => records.delete(name),
      key: i => [...records.keys()][i] ?? null,
      get length() { return records.size; },
    },
    indexedDB: {
      open() {
        const request = { result: {
          close() {},
          transaction() {
            const tx = { objectStore: () => ({
              get(profile) {
                const read = {};
                queueMicrotask(() => {
                  read.result = keys.get(profile);
                  read.onsuccess();
                  tx.oncomplete();
                });
                return read;
              },
              put: (key, profile) => keys.set(profile, key),
            }) };
            return tx;
          },
        } };
        queueMicrotask(() => request.onsuccess());
        return request;
      },
    },
  };
  return { root, records, keys };
}

const live = () => true;
const read = (cache, turn = "now") => cache.read("thread", turn, cache.snapshot("thread"));

test("new cache instances restore only the same profile, conversation and turn", async () => {
  const { root, keys, records } = fixture();
  const a = create(root, "one");
  const text = "把清单整理成表格";
  assert.ok(await a.write("thread", "now", text, null, live));
  const revision = a.snapshot("thread");
  assert.ok(!revision.includes(text));
  assert.equal(keys.get("one").extractable, false);
  assert.equal(await read(create(root, "two")), null);
  assert.equal(await read(a, "older"), null);
  assert.equal(await read(create(root, "one")), text);
  const key = [...records.keys()][0];
  assert.equal(a.changed(key), "thread");
  assert.equal(create(root, "two").changed(key), null);
  records.set(key + "2", revision);
  assert.equal(await a.read("thread2", "now", revision), null);
  assert.equal(a.snapshot("thread2"), null);
  assert.equal(await read(a), text);
});

test("stale reads, acceptance and late writes cannot replace another window's result", async () => {
  const { root } = fixture();
  const a = create(root, "one"), b = create(root, "one");
  assert.ok(await a.write("thread", "now", "first", null, live));
  const old = a.snapshot("thread");
  assert.ok(await b.write("thread", "now", "second", old, live));
  a.dropTurn("thread", "earlier");
  a.drop("thread", old);
  assert.equal(await a.read("thread", "now", old), null);
  assert.equal(await a.write("thread", "now", "stale", old, live), false);
  assert.equal(await read(a), "second");
  const revision = a.snapshot("thread");
  const late = a.write("thread", "now", "too late", revision, live);
  b.dropTurn("thread", "now");
  assert.equal(await late, false);
  assert.equal(await read(a), null);
});

test("unreadable rows and unavailable storage never fall back to plaintext", async () => {
  const { root, records } = fixture();
  const a = create(root, "one");
  assert.ok(await a.write("thread", "now", "private", null, live));
  const key = [...records.keys()][0];
  const altered = JSON.parse(a.snapshot("thread"));
  altered.data[0] ^= 1;
  for (const invalid of [JSON.stringify(altered), "broken", "x".repeat(14001)]) {
    records.set(key, invalid);
    assert.equal(await read(a), null);
    assert.equal(a.snapshot("thread"), null);
  }
  for (const blocked of [{ indexedDB: null }, { localStorage: null }, { crypto: null }]) {
    let warnings = 0;
    const cache = create({ ...root, ...blocked }, "one", () => warnings++);
    for (let i = 0; i < 2; i++) {
      assert.equal(await cache.write("thread", "now", "private", null, live), false);
    }
    assert.equal(warnings, 1);
    assert.equal(records.size, 0);
  }
});

test("超出上限时只清理最早的预测记录，不动其他键", async () => {
  const { root, records } = fixture();
  const a = create(root, "one");
  records.set("codex-own-key", "keep");
  for (let i = 0; i < 200; i++) {
    records.set("cpp.native-predictions.v1.other:" + i, JSON.stringify({ turn: "t", at: 1000 + (i + 100) % 200 }));
  }
  assert.ok(await a.write("thread", "now", "最新建议", null, live));
  assert.equal(records.size, 201);
  assert.equal(records.get("codex-own-key"), "keep");
  assert.equal(records.has("cpp.native-predictions.v1.other:100"), false);
  assert.equal(await read(a), "最新建议");
});
