  // API Key 听写使用独立的 ASR 服务。新版原生 capability / app-host RPC 是只读的，
  // 因此入口与录音由 CPP 管理，识别结果通过原生编辑器事务回填，保持草稿和附件。
  window.__codexPlusDictationRuntime?.dispose?.();
  const codexPlusDictation = {
    phase: "idle", revision: 0, target: null, stream: null, recorder: null,
    chunks: [], blob: null, text: "", error: "", action: "insert", startedAt: 0,
    controller: null, timer: null, service: null, draft: null,
    nativeApi: null, nativeApiPromise: null, pendingSend: false,
  };
  const codexPlusDictationMaxBytes = 25 * 1024 * 1024;
  registerCodexPlusExtensionSelector('[data-codex-plus-ext="builtin-dictation"]');

  function codexPlusDictationEnabled() {
    return codexPlusBackendSettingsLoaded && codexPlusBackendSettings.enhancementsEnabled !== false
      && codexPlusBackendSettings.dictation?.enabled === true
      && !globalThis.__codexPlusBuiltinInactive?.has("dictation");
  }

  function codexPlusDictationEditor(scope) {
    return [...scope.querySelectorAll('.ProseMirror[contenteditable="true"], textarea:not(:disabled):not([readonly]), [role="textbox"][contenteditable="true"]')]
      .find((node) => visibleElement(node) && !isExtensionUiNode(node) && !node.closest('[inert], [aria-hidden="true"]')) || null;
  }

  function codexPlusDictationScope(footer) {
    let scope = footer?.parentElement;
    while (scope && scope !== document.body) {
      if (codexPlusDictationEditor(scope)) return scope;
      if (scope.matches?.('[data-codex-composer-root], [data-composer-surface-variant], form')) break;
      scope = scope.parentElement;
    }
    return null;
  }

  function codexPlusDictationTargetEditor() {
    const target = codexPlusDictation.target;
    if (!target || window.location.href !== target.href) return null;
    const editor = [...document.querySelectorAll('[data-codex-plus-dictation-target]')]
      .find((node) => node.dataset.codexPlusDictationTarget === target.id && visibleElement(node));
    if (editor) return editor;
    const root = [...document.querySelectorAll('[data-codex-plus-dictation-root]')]
      .find((node) => node.dataset.codexPlusDictationRoot === target.id && visibleElement(node));
    return root ? codexPlusDictationEditor(root) : null;
  }

  function codexPlusDictationGlobalEditor() {
    const active = document.activeElement?.closest?.('[data-codex-composer-root], [data-composer-surface-variant], form');
    const activeEditor = active ? codexPlusDictationEditor(active) : null;
    if (activeEditor) return activeEditor;
    return [...document.querySelectorAll('[data-codex-composer-root], [data-composer-surface-variant], form')]
      .filter((root) => visibleElement(root) && root.getAttribute('data-composer-placement') !== 'home')
      .map((root) => codexPlusDictationEditor(root))
      .find(Boolean) || null;
  }

  async function loadCodexPlusDictationNativeApi() {
    if (codexPlusDictation.nativeApiPromise) return codexPlusDictation.nativeApiPromise;
    codexPlusDictation.nativeApiPromise = loadOptionalCodexAppModule("app-initial-").then((module) => {
      // 构建间压缩导出名会变化，只按能力识别函数；从不写 ESM namespace。
      const functions = Object.values(module || {}).filter((value) => typeof value === "function");
      // 有的导出是代理，Function.prototype.toString 会抛错，按空源码处理。
      const sourceOf = (fn) => {
        try { return Function.prototype.toString.call(fn); } catch { return ""; }
      };
      const append = functions.find((fn) => {
        const source = sourceOf(fn);
        // 26.1201（rspack）把判断写成 composerId!==，两种都认。
        return source.length < 3000 && (source.includes(".composerId===") || source.includes(".composerId!=="))
          && source.includes(".appendPromptText")
          && source.includes(".isDictationInProgress") && source.includes("[readonly]") && source.includes(".focus()");
      });
      const context = functions.find((fn) => {
        const source = sourceOf(fn);
        return source.length < 3000 && source.includes("document.activeElement?.closest")
          && source.includes("[data-codex-composer-root]") && source.includes("composerId:") && source.includes("root:");
      });
      codexPlusDictation.nativeApi = append && context ? { append, context } : null;
      return codexPlusDictation.nativeApi;
    }).catch(() => null);
    return codexPlusDictation.nativeApiPromise;
  }

  function codexPlusDictationView(editor) {
    const view = editor?.pmViewDesc?.view;
    return view && !view.isDestroyed && view.dom === editor && view.state?.tr && typeof view.dispatch === "function" ? view : null;
  }

  // 听写与 prompt 展开都可能延迟发送。input 连同撤销也算一次编辑，原生重绘则核对文档和正文。
  function codexPlusWatchComposerDraft(editor) {
    const owner = () => typeof codexPlusComposerTarget === "function" ? codexPlusComposerTarget(editor) : null;
    const root = () => editor.closest?.('[data-codex-composer-root], [data-composer-surface-variant], form');
    const view = () => editor.pmViewDesc?.view?.state;
    const read = () => {
      const doc = view()?.doc;
      if (doc?.textBetween && doc.content) return doc.textBetween(0, doc.content.size, "\n");
      return typeof editor.value === "string" ? editor.value : String(editor.innerText ?? editor.textContent ?? "");
    };
    const target = owner();
    const scope = root();
    const href = window.location.href;
    const text = read();
    const doc = view()?.doc;
    const from = view()?.selection?.from ?? editor.selectionStart;
    const to = view()?.selection?.to ?? editor.selectionEnd;
    const sameOwner = (next) => href === window.location.href && scope === root()
      && next?.root === target?.root && next?.threadId === target?.threadId && next?.hostId === target?.hostId;
    let edited = false;
    const onInput = () => { edited = true; };
    editor.addEventListener?.("input", onInput, true);
    return {
      text,
      target,
      matches(current, checkCaret = false) {
        if (edited || editor !== current || !editor.isConnected || !visibleElement(editor)
            || doc !== view()?.doc || text !== read()) return false;
        if (checkCaret && (from !== (view()?.selection?.from ?? editor.selectionStart)
            || to !== (view()?.selection?.to ?? editor.selectionEnd))) return false;
        return sameOwner(owner());
      },
      matchesInsertion(next, transcript) {
        if (next.text === text || !sameOwner(next.target)) return false;
        if (target?.threadId && !target.hostId) return false;
        if (!target && typeof codexPlusComposerTarget === "function" && scope?.hasAttribute?.("data-codex-composer-root")) return false;
        // 原生 append 在末尾追加，兼容事务替换选区。仅包含同一个词无法证明本次写入成功。
        const inserted = (left, right) => ["", " ", "\n"].some((gap) => next.text === left + gap + transcript + right);
        if (inserted(text, "")) return true;
        if (!Number.isInteger(from) || !Number.isInteger(to)) return false;
        if (doc?.textBetween && doc.content) {
          return inserted(doc.textBetween(0, from, "\n"), doc.textBetween(to, doc.content.size, "\n"));
        }
        return inserted(text.slice(0, from), text.slice(to));
      },
      dispose() { editor.removeEventListener?.("input", onInput, true); },
    };
  }

  function codexPlusInsertDictation(editor, transcript, nativeApi = codexPlusDictation.nativeApi, composerId = codexPlusDictation.target?.composerId) {
    const text = String(transcript || "").trim();
    if (!text || !editor?.isConnected || editor.matches?.(':disabled, [readonly], [contenteditable="false"]')
        || editor.closest?.('[inert], [aria-hidden="true"]')) return false;
    editor.focus();
    if (nativeApi && composerId) {
      const context = nativeApi.context();
      if (context?.composerId !== composerId || !context.root?.contains(editor)) return false;
      return nativeApi.append(composerId, text) === true;
    }
    const view = codexPlusDictationView(editor);
    if (view) {
      // 用原生事务更新 React/ProseMirror 状态；不能直接改 innerHTML/textContent。
      const { from, to } = view.state.selection;
      const before = view.state.doc.textBetween(Math.max(0, from - 1), from, "\n");
      const prefix = before && !/\s$/.test(before) ? " " : "";
      view.dispatch(view.state.tr.insertText(prefix + text, from, to).scrollIntoView());
      return true;
    }
    if (editor instanceof HTMLTextAreaElement) {
      const from = editor.selectionStart ?? editor.value.length;
      const to = editor.selectionEnd ?? from;
      const prefix = from > 0 && !/\s/.test(editor.value[from - 1]) ? " " : "";
      const inserted = prefix + text;
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      if (!setter) return false;
      setter.call(editor, editor.value.slice(0, from) + inserted + editor.value.slice(to));
      editor.setSelectionRange(from + inserted.length, from + inserted.length);
      editor.dispatchEvent(new Event("input", { bubbles: true }));
      return true;
    }
    // 老版本的 contenteditable 交给浏览器编辑命令，失败时保留可复制的识别结果。
    const selection = window.getSelection?.();
    if (document.activeElement !== editor || !selection?.anchorNode || !editor.contains(selection.anchorNode)) return false;
    return document.execCommand("insertText", false, text) === true;
  }

  function codexPlusDictationSendButton(editor) {
    let scope = editor.parentElement;
    while (scope && scope !== document.body) {
      const button = [...scope.querySelectorAll('button')].find((node) => {
        if (isExtensionUiNode(node) || !visibleElement(node) || node.disabled || node.getAttribute("aria-disabled") === "true") return false;
        const label = `${node.getAttribute("aria-label") || ""} ${node.getAttribute("title") || ""}`.trim();
        return /^(?:Send|Send message|Send prompt|Submit|发送|发送消息|发送提示|提交)(?:\s|\(|（|$)/i.test(label)
          || node.getAttribute("data-testid") === "send-button" || node.getAttribute("data-action") === "send";
      });
      if (button) return button;
      if (scope.hasAttribute("data-codex-composer-root") || scope.hasAttribute("data-composer-surface-variant") || scope.tagName === "FORM") break;
      scope = scope.parentElement;
    }
    return null;
  }

  function codexPlusDictationStopTracks() {
    codexPlusDictation.stream?.getTracks().forEach((track) => track.stop());
    codexPlusDictation.stream = null;
    clearInterval(codexPlusDictation.timer);
    codexPlusDictation.timer = null;
  }

  function cancelCodexPlusDictation() {
    ++codexPlusDictation.revision;
    codexPlusDictation.draft?.dispose();
    codexPlusDictation.draft = null;
    codexPlusDictation.service = null;
    codexPlusDictation.controller?.abort();
    codexPlusDictation.controller = null;
    const recorder = codexPlusDictation.recorder;
    codexPlusDictation.recorder = null;
    if (recorder?.state !== "inactive") { try { recorder?.stop(); } catch {} }
    codexPlusDictationStopTracks();
    document.querySelectorAll('[data-codex-plus-dictation-target], [data-codex-plus-dictation-root]').forEach((node) => {
      delete node.dataset.codexPlusDictationTarget; delete node.dataset.codexPlusDictationRoot;
    });
    Object.assign(codexPlusDictation, { phase: "idle", target: null, chunks: [], blob: null, text: "", error: "", pendingSend: false });
    renderCodexPlusDictation();
  }

  async function startCodexPlusDictation(footer) {
    if (!codexPlusDictationEnabled() || codexPlusDictation.phase !== "idle") return;
    const editor = footer
      ? codexPlusDictationScope(footer) && codexPlusDictationEditor(codexPlusDictationScope(footer))
      : codexPlusDictationGlobalEditor();
    if (!editor) { showToast("无法找到可编辑的 Codex 输入框", null); return; }
    const footerView = footer || editor.closest?.('.composer-footer, [data-composer-footer-responsive]');
    if (footerView?.getAttribute("data-dictation-view")) { showToast("请先结束原生语音输入", null); return; }
    if (!navigator.mediaDevices?.getUserMedia || typeof MediaRecorder !== "function") {
      showToast("当前环境不支持麦克风录音", null); return;
    }
    const revision = ++codexPlusDictation.revision;
    const id = crypto.randomUUID();
    editor.dataset.codexPlusDictationTarget = id;
    Object.assign(codexPlusDictation, {
      phase: "requesting", target: { id, href: window.location.href },
      error: "", text: "", chunks: [], blob: null, action: "insert", draft: codexPlusWatchComposerDraft(editor),
    });
    installCodexPlusDictation();
    try {
      const nativeApi = await loadCodexPlusDictationNativeApi();
      if (revision !== codexPlusDictation.revision) return;
      if (codexPlusDictationTargetEditor() !== editor) throw new Error("输入框或会话已变化，请返回目标会话后重录");
      editor.focus();
      const context = nativeApi?.context();
      if (context?.root?.contains(editor) && context.composerId) {
        codexPlusDictation.target.composerId = context.composerId;
        context.root.dataset.codexPlusDictationRoot = id;
      }
      const status = await postJson("/dictation/status", {});
      if (revision !== codexPlusDictation.revision) return;
      if (!codexPlusDictationEnabled()) { cancelCodexPlusDictation(); return; }
      if (!status?.enabled || !status?.configured || !status?.helperToken || !status?.serviceRevision) throw new Error(status?.message || "请先在管理工具中配置并启用语音服务");
      codexPlusDictation.service = { provider: status.provider, serviceRevision: status.serviceRevision, helperToken: status.helperToken };
      const stream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1 } });
      if (revision !== codexPlusDictation.revision) {
        stream.getTracks().forEach((track) => track.stop()); return;
      }
      if (!codexPlusDictationEnabled()) {
        stream.getTracks().forEach((track) => track.stop()); cancelCodexPlusDictation(); return;
      }
      codexPlusDictation.stream = stream;
      const mimeType = ["audio/webm;codecs=opus", "audio/webm", "audio/mp4"]
        .find((type) => typeof MediaRecorder.isTypeSupported === "function" && MediaRecorder.isTypeSupported(type));
      const recorder = new MediaRecorder(stream, mimeType ? { mimeType } : undefined);
      codexPlusDictation.recorder = recorder;
      recorder.ondataavailable = (event) => {
        if (revision !== codexPlusDictation.revision || !event.data?.size) return;
        codexPlusDictation.chunks.push(event.data);
        if (codexPlusDictation.chunks.reduce((sum, chunk) => sum + chunk.size, 0) > codexPlusDictationMaxBytes) {
          codexPlusDictation.error = "录音超过 25 MiB，请缩短后重录";
          stopCodexPlusDictation("discard");
        }
      };
      recorder.onerror = () => {
        if (revision !== codexPlusDictation.revision) return;
        codexPlusDictation.error = "录音失败，请检查麦克风后重录";
        stopCodexPlusDictation("discard");
      };
      recorder.onstop = () => {
        if (revision !== codexPlusDictation.revision) return;
        codexPlusDictationStopTracks();
        codexPlusDictation.recorder = null;
        const blob = new Blob(codexPlusDictation.chunks, { type: recorder.mimeType || "audio/webm" });
        codexPlusDictation.chunks = [];
        if (codexPlusDictation.action === "discard" || blob.size > codexPlusDictationMaxBytes) {
          codexPlusDictation.phase = "error"; renderCodexPlusDictation(); return;
        }
        if (!blob.size || Date.now() - codexPlusDictation.startedAt < 250) { cancelCodexPlusDictation(); return; }
        codexPlusDictation.blob = blob;
        void transcribeCodexPlusDictation();
      };
      recorder.start(1000);
      codexPlusDictation.phase = "recording";
      codexPlusDictation.startedAt = Date.now();
      codexPlusDictation.timer = setInterval(() => {
        if (Date.now() - codexPlusDictation.startedAt >= 595000) stopCodexPlusDictation("insert");
        renderCodexPlusDictation();
      }, 1000);
      renderCodexPlusDictation();
    } catch (error) {
      if (revision !== codexPlusDictation.revision) return;
      codexPlusDictationStopTracks();
      codexPlusDictation.phase = "error";
      codexPlusDictation.error = ["NotAllowedError", "SecurityError"].includes(error?.name)
        ? "麦克风权限被拒绝，请在系统设置中允许 Codex 使用麦克风后重录"
        : error?.name === "NotFoundError" ? "未找到麦克风" : error?.message || "无法开始录音";
      renderCodexPlusDictation();
    }
  }

  function stopCodexPlusDictation(action) {
    codexPlusDictation.action = action;
    if (codexPlusDictation.phase === "transcribing") { renderCodexPlusDictation(); return; }
    if (codexPlusDictation.phase !== "recording") return;
    codexPlusDictation.phase = "transcribing";
    clearInterval(codexPlusDictation.timer);
    try { codexPlusDictation.recorder.stop(); }
    catch { codexPlusDictationStopTracks(); codexPlusDictation.phase = "error"; codexPlusDictation.error = "无法结束录音，请重录"; }
    renderCodexPlusDictation();
  }

  function retainCodexPlusDictationResult() {
    codexPlusDictation.draft?.dispose();
    Object.assign(codexPlusDictation, {
      phase: "result", draft: null, blob: null, service: null, pendingSend: false,
      error: "输入框或会话已变化，请复制识别结果到目标输入框",
    });
    renderCodexPlusDictation();
  }

  async function finishCodexPlusDictation() {
    if (!codexPlusDictationEnabled()) { cancelCodexPlusDictation(); return; }
    const editor = codexPlusDictationTargetEditor();
    const before = codexPlusDictation.draft;
    if (!editor || !before?.matches(editor, true)) return retainCodexPlusDictationResult();
    before.dispose();
    const revision = codexPlusDictation.revision;
    const inserted = codexPlusInsertDictation(editor, codexPlusDictation.text);
    if (revision !== codexPlusDictation.revision) return;
    if (!inserted) return retainCodexPlusDictationResult();
    if (codexPlusDictation.action !== "send") { cancelCodexPlusDictation(); return; }
    const draft = codexPlusWatchComposerDraft(editor);
    codexPlusDictation.draft = draft;
    if (!before.matchesInsertion(draft, codexPlusDictation.text)) return retainCodexPlusDictationResult();
    codexPlusDictation.pendingSend = true;
    // 给原生状态一个渲染周期；只发送本次插入后确认过的草稿。
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    if (revision !== codexPlusDictation.revision) return;
    if (!codexPlusDictationEnabled()) { cancelCodexPlusDictation(); return; }
    const composerId = codexPlusDictation.target?.composerId;
    const context = codexPlusDictation.nativeApi?.context();
    if (!draft.matches(codexPlusDictationTargetEditor())
        || (composerId && (context?.composerId !== composerId || !context.root?.contains(editor)))) {
      return retainCodexPlusDictationResult();
    }
    const button = codexPlusDictationSendButton(editor);
    cancelCodexPlusDictation();
    if (button) button.click();
    else showToast("识别结果已插入，请点击发送", null);
  }

  async function codexPlusDictationAudioBase64(blob, signal) {
    if (blob.size > codexPlusDictationMaxBytes) throw new Error("录音超过 25 MiB，请缩短后重录");
    const bytes = new Uint8Array(await blob.arrayBuffer());
    let encoded = "";
    // 按 3 字节对齐分段编码，避免一次展开大录音耗尽调用栈；让取消事件有机会执行。
    for (let offset = 0; offset < bytes.length; offset += 49152) {
      if (signal.aborted) throw new DOMException("转写已取消", "AbortError");
      encoded += btoa(String.fromCharCode(...bytes.subarray(offset, offset + 49152)));
      if (offset && offset % (49152 * 8) === 0) await new Promise((resolve) => setTimeout(resolve, 0));
    }
    return encoded;
  }

  // SenseVoice 接收 16 kHz/单声道 PCM WAV；MediaRecorder 在 Chromium 中通常只提供 WebM/Opus，
  // 因此只在选择本地 provider 时通过浏览器音频解码器做一次无损 PCM 转换。
  async function codexPlusDictationSenseVoiceWav(blob, signal) {
    if (signal.aborted) throw new DOMException("转写已取消", "AbortError");
    const AudioContextCtor = window.AudioContext || window.webkitAudioContext;
    const OfflineContextCtor = window.OfflineAudioContext || window.webkitOfflineAudioContext;
    if (!AudioContextCtor || !OfflineContextCtor) throw new Error("当前环境无法转换本地 SenseVoice 音频");
    const context = new AudioContextCtor();
    try {
      const decoded = await context.decodeAudioData(await blob.arrayBuffer());
      if (signal.aborted) throw new DOMException("转写已取消", "AbortError");
      const frames = Math.max(1, Math.ceil(decoded.duration * 16000));
      const offline = new OfflineContextCtor(1, frames, 16000);
      const source = offline.createBufferSource();
      source.buffer = decoded;
      source.connect(offline.destination);
      source.start();
      const rendered = await offline.startRendering();
      const samples = rendered.getChannelData(0);
      const bytes = new ArrayBuffer(44 + samples.length * 2);
      const view = new DataView(bytes);
      const write = (offset, value) => { for (let i = 0; i < value.length; i++) view.setUint8(offset + i, value.charCodeAt(i)); };
      write(0, "RIFF"); view.setUint32(4, 36 + samples.length * 2, true); write(8, "WAVE");
      write(12, "fmt "); view.setUint32(16, 16, true); view.setUint16(20, 1, true); view.setUint16(22, 1, true);
      view.setUint32(24, 16000, true); view.setUint32(28, 32000, true); view.setUint16(32, 2, true); view.setUint16(34, 16, true);
      write(36, "data"); view.setUint32(40, samples.length * 2, true);
      for (let i = 0; i < samples.length; i++) {
        const sample = Math.max(-1, Math.min(1, samples[i]));
        view.setInt16(44 + i * 2, sample < 0 ? sample * 0x8000 : sample * 0x7fff, true);
      }
      return new Blob([bytes], { type: "audio/wav" });
    } finally {
      void context.close?.();
    }
  }

  async function transcribeCodexPlusDictation() {
    if (!codexPlusDictationEnabled()) { cancelCodexPlusDictation(); return; }
    if (!codexPlusDictation.blob) return;
    const revision = ++codexPlusDictation.revision;
    const controller = new AbortController();
    codexPlusDictation.controller = controller;
    codexPlusDictation.phase = "transcribing";
    codexPlusDictation.error = "";
    renderCodexPlusDictation();
    let cancelRequest = null;
    try {
      const service = codexPlusDictation.service;
      if (!service?.serviceRevision) throw new Error("语音服务配置已变更，请确认后重录");
      const requestId = crypto.randomUUID();
      let requestStarted = false;
      cancelRequest = () => {
        if (requestStarted) void postJson("/dictation/cancel", { requestId, helperToken: service.helperToken }).catch(() => {});
      };
      controller.signal.addEventListener("abort", cancelRequest, { once: true });
      const uploadBlob = service.provider === "sensevoice"
        ? await codexPlusDictationSenseVoiceWav(codexPlusDictation.blob, controller.signal)
        : codexPlusDictation.blob;
      const audioBase64 = await codexPlusDictationAudioBase64(uploadBlob, controller.signal);
      if (revision !== codexPlusDictation.revision || controller.signal.aborted) return;
      const status = await postJson("/dictation/status", {});
      if (revision !== codexPlusDictation.revision || controller.signal.aborted) return;
      if (!codexPlusDictationEnabled()) { cancelCodexPlusDictation(); return; }
      // 换站时新服务可能还没填密钥。先废弃旧录音，避免继续显示“重试转写”。
      if (typeof status?.enabled === "boolean" && (!status.enabled || status.serviceRevision !== service.serviceRevision
          || status.provider !== service.provider || status.helperToken !== service.helperToken)) {
        codexPlusDictation.blob = null;
        throw new Error("语音服务配置已变更，请确认后重录");
      }
      if (status?.enabled !== true || !status.configured) throw new Error(status?.message || "语音服务尚未配置");
      const extension = uploadBlob.type.includes("wav") ? "wav" : uploadBlob.type.includes("mp4") ? "m4a" : "webm";
      requestStarted = true;
      // app:// 的 CSP 不允许 renderer 直接 fetch localhost；音频经既有特权桥接交给 Rust。
      const result = await postJson("/dictation/transcribe", {
        requestId, audioBase64, mimeType: uploadBlob.type || "audio/webm",
        filename: `dictation.${extension}`, helperToken: service.helperToken, serviceRevision: service.serviceRevision,
      });
      controller.signal.removeEventListener("abort", cancelRequest);
      cancelRequest = null;
      if (revision !== codexPlusDictation.revision) return;
      if (result?.status === "failed" || result?.status === "cancelled") throw new Error(result?.message || "语音转写失败");
      if (typeof result?.text !== "string") throw new Error("语音服务没有返回 text 字段");
      codexPlusDictation.text = result.text.trim();
      if (!codexPlusDictation.text) { cancelCodexPlusDictation(); showToast("未识别到文字，请重录", null); return; }
      await finishCodexPlusDictation();
    } catch (error) {
      if (revision !== codexPlusDictation.revision) return;
      codexPlusDictation.phase = "error";
      codexPlusDictation.error = error?.name === "AbortError" ? "转写已取消" : error?.message || "语音转写失败";
      renderCodexPlusDictation();
    } finally {
      if (cancelRequest) controller.signal.removeEventListener("abort", cancelRequest);
      if (revision === codexPlusDictation.revision) codexPlusDictation.controller = null;
    }
  }

  function codexPlusDictationControl(action, label, disabled = false) {
    const button = document.createElement("button");
    button.type = "button"; button.textContent = label; button.dataset.dictationAction = action;
    button.disabled = disabled;
    return button;
  }

  /**
   * 空闲态的麦克风图标。
   *
   * 之前空闲态是一个带边框的「语音输入」文字按钮，在 composer 底栏里比原生图标按钮宽
   * 一倍多，把「完全访问」和模型选择器挤得很开。改成和原生同规格的图标按钮，文字降级
   * 成 aria-label / title。录音、转写这些状态仍然保留文字——那些状态要传达信息，
   * 光靠图标说不清。
   */
  function codexPlusDictationMicIcon() {
    const ns = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(ns, "svg");
    svg.setAttribute("viewBox", "0 0 16 16");
    svg.setAttribute("width", "16"); svg.setAttribute("height", "16");
    svg.setAttribute("fill", "none"); svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "1.4"); svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round"); svg.setAttribute("aria-hidden", "true");
    ["M8 2.4a2.2 2.2 0 0 1 2.2 2.2v3.4a2.2 2.2 0 0 1-4.4 0V4.6A2.2 2.2 0 0 1 8 2.4Z",
      "M3.9 7.3a4.1 4.1 0 0 0 8.2 0", "M8 11.4v1.7", "M5.9 13.4h4.2"].forEach((d) => {
      const path = document.createElementNS(ns, "path");
      path.setAttribute("d", d);
      svg.appendChild(path);
    });
    return svg;
  }

  function codexPlusDictationMicButton(disabled) {
    const button = codexPlusDictationControl("start", "", disabled);
    button.className = "codex-plus-dictation-mic";
    button.setAttribute("aria-label", "语音输入");
    button.setAttribute("title", "语音输入");
    button.append(codexPlusDictationMicIcon());
    return button;
  }

  function renderCodexPlusDictation() {
    const state = codexPlusDictation;
    document.querySelectorAll('[data-codex-plus-ext="builtin-dictation"][data-dictation-controls]').forEach((root) => {
      const active = state.phase !== "idle" && (root.dataset.dictationTarget === state.target?.id || root.dataset.floating === "true");
      const seconds = Math.floor((Date.now() - state.startedAt) / 1000);
      const recordingLabel = `● 录音 ${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
      const key = active ? `${state.phase}:${state.action}:${state.error}:${state.text}` : `mic:${state.phase}`;
      if (root.dataset.renderKey === key) {
        // 计时只改文本，不能每秒销毁按钮，否则键盘焦点和进行中的点击会丢失。
        if (active && state.phase === "recording") root.querySelector('[role="status"]').textContent = recordingLabel;
        return;
      }
      root.dataset.renderKey = key; root.replaceChildren();
      if (!active) { root.append(codexPlusDictationMicButton(state.phase !== "idle")); return; }
      const status = document.createElement("span"); status.setAttribute("role", "status");
      if (state.phase === "recording") status.setAttribute("aria-live", "off");
      status.textContent = state.phase === "requesting" ? "正在请求麦克风…"
        : state.phase === "recording" ? recordingLabel
        : state.phase === "transcribing" ? "正在转写…" : state.error;
      root.append(status);
      if (state.phase === "recording") {
        root.append(codexPlusDictationControl("insert", "停止并插入"), codexPlusDictationControl("send", "停止并发送"));
      } else if (state.phase === "transcribing") {
        root.append(codexPlusDictationControl("send", "完成后发送", state.action === "send"));
      } else if (state.phase === "error") {
        if (state.blob) root.append(codexPlusDictationControl("retry", "重试转写"));
        root.append(codexPlusDictationControl("rerecord", "重录"));
      } else if (state.phase === "result") {
        const text = document.createElement("textarea"); text.readOnly = true; text.value = state.text; text.setAttribute("aria-label", "语音识别结果");
        root.append(text, codexPlusDictationControl("copy", "复制文字"));
      }
      root.append(codexPlusDictationControl("cancel", state.phase === "result" ? "关闭" : "取消"));
    });
    const floating = document.getElementById("codex-plus-dictation-recovery");
    if (state.phase === "idle") floating?.remove();
    else if (!codexPlusDictationTargetEditor() && !floating) {
      const root = createCodexPlusDictationControls();
      root.id = "codex-plus-dictation-recovery"; root.dataset.floating = "true";
      document.body.append(root); renderCodexPlusDictation();
    }
  }

  function createCodexPlusDictationControls() {
    const root = document.createElement("div");
    root.dataset.codexPlusExt = "builtin-dictation"; root.dataset.dictationControls = "true";
    root.className = "codex-plus-dictation-controls";
    root.addEventListener("pointerdown", (event) => { if (event.target.closest("button")) event.preventDefault(); });
    root.addEventListener("click", (event) => {
      const action = event.target.closest('[data-dictation-action]')?.dataset.dictationAction;
      if (!action) return;
      event.preventDefault(); event.stopPropagation();
      if (action === "start") void startCodexPlusDictation(root.closest(".composer-footer, [data-composer-footer-responsive]"));
      else if (action === "cancel") cancelCodexPlusDictation();
      else if (action === "retry") void transcribeCodexPlusDictation();
      else if (action === "rerecord") {
        const footer = codexPlusDictationTargetEditor()?.closest('[data-composer-surface-variant], form')?.querySelector('.composer-footer, [data-composer-footer-responsive]')
          || root.closest(".composer-footer, [data-composer-footer-responsive]");
        cancelCodexPlusDictation();
        if (footer) void startCodexPlusDictation(footer);
        else showToast("请返回目标会话后重新录音", null);
      } else if (action === "copy") {
        if (!navigator.clipboard?.writeText) { showToast("请选中识别结果手动复制", null); return; }
        void navigator.clipboard.writeText(codexPlusDictation.text)
          .then(() => showToast("已复制识别结果", null)).catch(() => showToast("复制失败，请选中识别结果手动复制", null));
      } else stopCodexPlusDictation(action);
    });
    return root;
  }

  function codexPlusDictationFooterScore(footer, editor) {
    let score = footer.contains(editor) ? 4 : 0;
    const send = codexPlusDictationSendButton(editor);
    if (send && footer.contains(send)) score += 2;
    return score;
  }

  function codexPlusDictationFooterControls(footer) {
    const node = footer.querySelector('[data-dictation-controls]');
    return node && node.closest(".composer-footer, [data-composer-footer-responsive]") === footer ? node : null;
  }

  /**
   * 虚拟账号模式下，Codex 原生听写按钮的 `/backend-api/transcribe` 已由本地兼容服务直接接管
   * （同时支持云端语音 API 与本地 SenseVoice）。检测到同一输入框已有原生麦克风按钮时，
   * 不再额外注入第二个麦克风按钮，保持与原生一致。
   */
  function codexPlusNativeDictationButton(scope) {
    if (!scope || codexPlusBackendSettings.chatgptCompatEnabled !== true) return null;
    const buttons = [...scope.querySelectorAll("button")];
    return buttons.find((node) => {
      if (isExtensionUiNode(node) || !visibleElement(node)) return false;
      if (node.querySelector('canvas[data-mode]')) return true;
      const label = `${node.getAttribute("aria-label") || ""} ${node.getAttribute("title") || ""} ${node.textContent || ""}`.trim();
      if (!label) return false;
      return /^(?:dictate|start dictation|stop dictation|stop and insert|stop and send|retry dictation|preparing dictation|transcribe and send|听写|口述|开始听写|停止听写|重试听写|语音听写|语音输入|正在准备听写|正在转写|转写并发送|停止并插入|停止并发送|聽寫|開始聽寫|停止聽寫|停止並插入|停止並傳送|轉寫並傳送)(?:\s|[;；(（.…]|$)/i.test(label);
    }) || null;
  }

  // 检测重复入口可以宽松，热键只能执行明确的开始或停止插入，不能代替用户发送。
  function toggleCodexPlusNativeDictation(scope) {
    const starts = [];
    const stops = [];
    let sending = false;
    for (const button of scope.querySelectorAll("button")) {
      if (isExtensionUiNode(button) || !visibleElement(button) || button.closest?.('[inert], [aria-hidden="true"]')) continue;
      const labels = ["aria-label", "title"].map((key) => (button.getAttribute(key) || "").trim());
      labels.push((button.textContent || "").trim());
      if (labels.some((label) => /(?:transcribe|dictation|stop).*send|(?:转写|听写|停止).*发送|(?:轉寫|聽寫|停止).*傳送/i.test(label))) {
        sending = true;
        continue;
      }
      if (button.disabled || button.getAttribute("aria-disabled") === "true") continue;
      const label = (labels.find(Boolean) || "").replace(/\s*[(（][^()（）]*[)）]$/, "").trim();
      if (/^(?:stop dictation|stop and insert|停止听写|停止并插入|停止聽寫|停止並插入)$/i.test(label)) stops.push(button);
      else if (/^(?:dictate|start dictation|听写|口述|开始听写|语音听写|语音输入|聽寫|開始聽寫)$/i.test(label)) starts.push(button);
    }
    if (stops.length === 1) stops[0].click();
    else if (!stops.length && !sending && starts.length === 1) starts[0].click();
  }

  function installCodexPlusDictation() {
    if (!codexPlusDictationEnabled()) {
      if (codexPlusDictation.phase !== "idle" || codexPlusDictation.pendingSend) cancelCodexPlusDictation();
      document.querySelectorAll('[data-codex-plus-ext="builtin-dictation"]').forEach((node) => node.remove());
      return;
    }
    if (typeof ensureCodexPlusScopedStyle === "function") ensureCodexPlusScopedStyle(
      "codex-plus-dictation-style",
      `.codex-plus-dictation-controls{display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin-inline:6px;font-size:12px;max-width:100%}
        .codex-plus-dictation-controls button{border:1px solid var(--codex-plus-control-border,color-mix(in srgb,currentColor 20%,transparent));border-radius:8px;padding:5px 8px;background:transparent;color:inherit;cursor:pointer;white-space:nowrap}
        .codex-plus-dictation-controls button:disabled{opacity:.5;cursor:default}.codex-plus-dictation-controls button:focus-visible{outline:2px solid var(--codex-plus-focus,currentColor);outline-offset:2px}
        /* 颜色取主文字色而不是继承 footer 的弱化文字：图标按钮没有边框和标签，
           再叠一层弱化会被误读成禁用态。 */
        .codex-plus-dictation-controls .codex-plus-dictation-mic{display:inline-flex;align-items:center;justify-content:center;width:28px;height:28px;padding:0;border:0;border-radius:8px;background:transparent;color:var(--color-token-text-primary,currentColor);opacity:.9;cursor:pointer}
        .codex-plus-dictation-controls .codex-plus-dictation-mic:hover{background:var(--color-token-list-hover-background,color-mix(in srgb,currentColor 12%,transparent));opacity:1}
        .codex-plus-dictation-controls .codex-plus-dictation-mic:disabled{opacity:.4;cursor:default;background:transparent}
        #codex-plus-dictation-recovery{position:fixed;bottom:24px;right:24px;z-index:var(--codex-plus-z-modal,2147483646);padding:12px;border-radius:12px;border:1px solid var(--codex-plus-border,color-mix(in srgb,currentColor 14%,transparent));background:var(--color-surface-elevated-secondary,var(--codex-plus-bg-elevated,#252525));color:var(--color-token-text-primary,var(--codex-plus-text,#eee));box-shadow:var(--shadow-dropdown-overlay,0 4px 24px rgba(0,0,0,.35));max-width:480px}
        #codex-plus-dictation-recovery textarea{width:100%;min-height:80px;color:inherit;background:transparent}`,
      "builtin-dictation",
    );
    // 同一输入框可能同时命中多个 footer（例如新版首页的顶部上下文栏和底部
    // 控制行都带 data-composer-footer-responsive），一个输入框只挂一个入口，
    // 否则会出现两个「语音输入」。优先挂在包含输入框的 footer 上，其次是
    // 包含发送按钮的；同分时取文档中更靠后的（更内层）候选项。
    const candidates = [];
    document.querySelectorAll(".composer-footer, [data-composer-footer-responsive]").forEach((footer) => {
      if (!visibleElement(footer) || isExtensionUiNode(footer)) return;
      const scope = codexPlusDictationScope(footer);
      const editor = scope && codexPlusDictationEditor(scope);
      if (!editor) return;
      candidates.push({ footer, scope, editor, score: codexPlusDictationFooterScore(footer, editor) });
    });
    const hosts = new Map();
    for (const item of candidates) {
      if (codexPlusDictation.phase === "idle" && codexPlusNativeDictationButton(item.scope)) continue;
      const current = hosts.get(item.editor);
      if (!current || item.score >= current.score) hosts.set(item.editor, item);
    }
    const hostFooters = new Set([...hosts.values()].map((item) => item.footer));
    document.querySelectorAll('[data-codex-plus-ext="builtin-dictation"][data-dictation-controls]').forEach((node) => {
      if (node.dataset.floating === "true") return;
      const owner = node.closest(".composer-footer, [data-composer-footer-responsive]");
      if (owner && !hostFooters.has(owner)) node.remove();
    });
    for (const item of hosts.values()) {
      let controls = codexPlusDictationFooterControls(item.footer);
      if (!controls) { controls = createCodexPlusDictationControls(); item.footer.append(controls); }
      const target = item.editor.dataset.codexPlusDictationTarget || item.editor.closest('[data-codex-plus-dictation-root]')?.dataset.codexPlusDictationRoot || "";
      if (controls.dataset.dictationTarget !== target) { controls.dataset.dictationTarget = target; delete controls.dataset.renderKey; }
    }
    renderCodexPlusDictation();
  }

  const codexPlusDictationKeyHandler = (event) => {
    if (event.key === "Escape" && (codexPlusDictation.phase !== "idle" || codexPlusDictation.pendingSend)) {
      event.preventDefault(); event.stopImmediatePropagation(); cancelCodexPlusDictation();
      return;
    }
    const editor = codexPlusDictationTargetEditor();
    if (event.key === "Enter" && !event.isComposing && !event.shiftKey && !event.ctrlKey && !event.metaKey && !event.altKey
        && editor && (document.activeElement === editor || editor.contains?.(document.activeElement))
        && ["requesting", "recording", "transcribing"].includes(codexPlusDictation.phase)) {
      // 在录音期间，Enter 先结束转写再发送，不能让原生输入框先提交旧草稿。
      event.preventDefault(); event.stopImmediatePropagation();
      if (codexPlusDictation.phase !== "requesting") stopCodexPlusDictation("send");
    }
  };
  window.__codexPlusDictationGlobalToggle = () => {
    if (codexPlusDictation.phase === "requesting") { cancelCodexPlusDictation(); return; }
    if (!codexPlusDictationEnabled()) {
      if (codexPlusDictation.phase !== "idle") cancelCodexPlusDictation();
      return;
    }
    if (codexPlusDictation.phase === "idle" && codexPlusBackendSettings.chatgptCompatEnabled === true) {
      const editor = codexPlusDictationGlobalEditor();
      const scope = editor?.closest?.('[data-codex-composer-root], [data-composer-surface-variant], form');
      if (codexPlusNativeDictationButton(scope)) { toggleCodexPlusNativeDictation(scope); return; }
    }
    if (codexPlusDictation.phase === "recording") stopCodexPlusDictation("insert");
    else if (codexPlusDictation.phase === "idle") void startCodexPlusDictation(null);
    else if (["error", "result"].includes(codexPlusDictation.phase)) {
      cancelCodexPlusDictation();
      void startCodexPlusDictation(null);
    }
  };
  // 快捷键监听随内置拓展「语音听写」装卸（96-builtin-extensions.js 里经 ctx.listen 挂上）。
  const codexPlusDictationDispose = () => {
    cancelCodexPlusDictation();
    document.removeEventListener("keydown", codexPlusDictationKeyHandler, true);
    document.querySelectorAll('[data-codex-plus-ext="builtin-dictation"]').forEach((node) => node.remove());
  };
  window.addEventListener("pagehide", codexPlusDictationDispose, { once: true });
  window.__codexPlusDictationRuntime = { dispose: () => {
    window.removeEventListener("pagehide", codexPlusDictationDispose);
    codexPlusDictationDispose();
  } };
