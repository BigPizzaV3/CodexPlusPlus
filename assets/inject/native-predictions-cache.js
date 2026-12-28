(() => {
  const maxRecords = 200;
  // 仅显式启用时持久化未采纳的建议。密钥不可导出，不能防止同源脚本读取。
  // 密钥或存储不可用时退回内存，绝不写入明文。
  function createPredictionCache(root, profile, warn) {
    if (typeof profile !== "string" || !profile) throw Error("missing profile");
    const family = "cpp.native-predictions.v1.";
    const prefix = family + encodeURIComponent(profile) + ":";
    const name = id => prefix + id;
    const encode = value => new TextEncoder().encode(value);
    let keyPromise, warned = false;
    function unavailable() {
      if (!warned) { warned = true; warn?.(); }
    }
    function storageKey() {
      if (!keyPromise) keyPromise = (async () => {
        const candidate = await root.crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
        return new Promise((resolve, reject) => {
          const open = root.indexedDB.open("cpp.prediction.keys", 1);
          open.onupgradeneeded = () => open.result.createObjectStore("keys");
          open.onerror = open.onblocked = () => reject(Error("key unavailable"));
          open.onsuccess = () => {
            const db = open.result;
            try {
              const tx = db.transaction("keys", "readwrite");
              const keys = tx.objectStore("keys");
              const read = keys.get(profile);
              read.onsuccess = () => { if (!read.result) keys.put(candidate, profile); };
              tx.oncomplete = () => resolve(read.result || candidate);
              tx.onabort = () => reject(Error("key unavailable"));
            } catch (err) { reject(err); }
            finally { db.close(); }
          };
        });
      })().catch(err => { keyPromise = null; throw err; });
      return keyPromise;
    }
    function snapshot(id) {
      try { return root.localStorage.getItem(name(id)); }
      catch { unavailable(); return null; }
    }
    function drop(id, revision) {
      try {
        if (revision !== undefined && snapshot(id) !== revision) return;
        root.localStorage.removeItem(name(id));
      } catch { unavailable(); }
    }
    function dropTurn(id, turn) {
      // 延迟的回合通知不能删掉另一窗口已经写入的新建议。
      const revision = snapshot(id);
      try {
        if (revision && revision.length < 14000 && JSON.parse(revision)?.turn === turn) drop(id, revision);
      } catch { /* 损坏的记录由 read 清理 */ }
    }
    // 每个对话留一条，长期使用会越积越多。localStorage 与 Codex 共用配额，超出上限时先删最早的。
    function trim() {
      try {
        const names = Array.from({ length: root.localStorage.length }, (_, i) => root.localStorage.key(i))
          .filter(key => key?.startsWith(family));
        if (names.length <= maxRecords) return;
        const age = key => {
          try { return Number(JSON.parse(root.localStorage.getItem(key))?.at) || 0; } catch { return 0; }
        };
        names.map(key => [age(key), key]).sort((a, b) => a[0] - b[0]).slice(0, names.length - maxRecords)
          .forEach(([, key]) => root.localStorage.removeItem(key));
      } catch { /* 清理失败不影响刚写入的记录 */ }
    }
    const params = (id, turn, iv) => ({
      name: "AES-GCM", iv, additionalData: encode(JSON.stringify([name(id), turn])),
    });
    const bytes = value => Array.isArray(value) && value.every(n => Number.isInteger(n) && n >= 0 && n <= 255);
    async function read(id, turn, revision) {
      if (!revision) return null;
      let row;
      try { if (revision.length < 14000) row = JSON.parse(revision); } catch {}
      // 另一窗口的编辑器可能仍停在上一轮。该窗口不能删除新一轮已写入的记录。
      if (typeof row?.turn === "string" && row.turn !== turn) return null;
      if (!row || row.turn !== turn || row.iv?.length !== 12 || !bytes(row.iv) ||
          !bytes(row.data) || row.data.length <= 16 || row.data.length > 2416) {
        drop(id, revision);
        return null;
      }
      let key;
      try { key = await storageKey(); }
      catch { unavailable(); return null; }
      try {
        const data = await root.crypto.subtle.decrypt(params(id, turn, new Uint8Array(row.iv)), key, new Uint8Array(row.data));
        const text = new TextDecoder("utf-8", { fatal: true }).decode(data);
        if (text.length > 600 || !text.trim()) throw Error("invalid record");
        return snapshot(id) === revision ? text : null;
      } catch { drop(id, revision); return null; }
    }
    async function write(id, turn, text, revision, live) {
      if (!text || text.length > 600 || !live()) return false;
      try {
        const iv = root.crypto.getRandomValues(new Uint8Array(12));
        const data = await root.crypto.subtle.encrypt(params(id, turn, iv), await storageKey(), encode(text));
        if (!live() || snapshot(id) !== revision) return false;
        root.localStorage.setItem(name(id), JSON.stringify({ turn, at: Date.now(), iv: [...iv], data: [...new Uint8Array(data)] }));
        trim();
        return true;
      } catch {
        if (live()) { drop(id, revision); unavailable(); }
        return false;
      }
    }
    return { snapshot, read, write, drop, dropTurn, changed: key => key?.startsWith(prefix) ? key.slice(prefix.length) : null };
  }

  if (typeof window === "object") window.__codexPlusCreatePredictionCache = createPredictionCache;
  if (typeof module === "object" && module.exports) module.exports = createPredictionCache;
})();
