/**
 * Claude 中文化 —— 主进程 hook（本地化副本专用）
 *
 * 由 inject-cn.js 通过 Node inspector 在副本主进程里 require 进来：
 *   require('/Users/mac/.claude-cn/hook.js')
 *
 * 作用：给默认 session 上导航到 claude.ai / claude.com 的 webContents 挂调试器，
 *      用 Page.addScriptToEvaluateOnNewDocument 注入 page-shim.js（在任何页面脚本之前运行），
 *      让 SPA 把界面语言当成 zh-Hans，从而下载官方中文词表。
 *
 * 内置浏览器面板、预览窗口等 App 自己要用调试器的页面一概不碰。
 * 日志：~/.claude-cn/hook.log
 */

'use strict';

const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');

const DIR = __dirname;
const LOG = path.join(DIR, 'hook.log');
const SHIM_FILE = path.join(DIR, 'page-shim.js');
const DICTATION_FILE = path.join(DIR, 'page-dictation.js');
/**
 * 要注入页面的内容（Codex++ 写，见 claude_localization.rs 的 write_page_injection）：一份注入计划。
 *
 * 计划由 claude-local 渲染（ClaudeMom 仓库 crates/claude-local/src/extensions/plan.rs），页面运行时、每个拓展包的
 * 包装、旧格式页面扩展的包装都已经在里面；这里只做「读文件、拼接、执行」，不认识清单也不认识包装：
 *   - legacy：旧格式（manifest.json）页面扩展，一个文件一段，在页面脚本之前执行；
 *   - runtime + packages：Codex++ 拓展包（codexpp.json）的页面运行时和每个包，页面解析完后执行；
 *   - binding：页面调后台用的 binding 名和结果回投函数名。
 * 一段脚本由若干片拼成：{ text } 原样拼上，{ file } 读包里的文件拼上（json 为真时先 JSON.stringify）。
 */
const PAGE_INJECT_FILE = path.join(DIR, 'page-inject.json');
const PACKAGE_FILE = /^(?:[\w-][\w.-]*\/)*[\w-][\w.-]*$/;

function readPagePlan() {
  try {
    const plan = JSON.parse(fs.readFileSync(PAGE_INJECT_FILE, 'utf8'));
    if (!plan || plan.version !== 1 || plan.transport !== 'binding') return null;
    return plan;
  } catch (e) {
    return null;
  }
}

/** 读包里的一个文件：只认合法的相对路径，不跟符号链接，不出包自己的文件夹。读不到返回 null。 */
function readInside(root, file) {
  if (typeof root !== 'string' || !root || typeof file !== 'string' || file.length > 256 || !PACKAGE_FILE.test(file)) return null;
  try {
    const full = path.join(root, file);
    if (!fs.lstatSync(full).isFile()) return null;
    const real = fs.realpathSync(full);
    if (!real.startsWith(fs.realpathSync(root) + path.sep)) return null;
    return fs.readFileSync(real, 'utf8');
  } catch (e) {
    return null;
  }
}

/** 把若干片拼成一段脚本；有文件读不到时返回 null。 */
function renderPieces(pieces, root) {
  if (!Array.isArray(pieces)) return null;
  let out = '';
  for (const piece of pieces) {
    if (piece && typeof piece.text === 'string') {
      out += piece.text;
    } else if (piece && typeof piece.file === 'string') {
      const body = readInside(root, piece.file);
      if (body === null) return null;
      out += piece.json ? JSON.stringify(body) : body;
    } else {
      return null;
    }
  }
  return out;
}

/** 旧格式页面扩展的注入脚本，一个文件一段：某个扩展出错也只坏它自己。启动时读一次，和以前一样重启副本生效。 */
function pageExtensionSources(plan) {
  return (plan && Array.isArray(plan.legacy) ? plan.legacy : [])
    .map((segment) => renderPieces(segment && segment.pieces, segment && segment.root))
    .filter((source) => typeof source === 'string');
}

/**
 * Codex++ launcher 写的听写凭据：helper 端口 + 能力令牌。
 * 文件名必须与 crates/codex-plus-core/src/launcher.rs 的 DICTATION_HELPER_RECEIPT 一致。
 *
 * launcher 把它写在状态目录（default_app_state_dir），而本脚本装在
 * `<状态目录>/claude-localization`（claude_localization.rs 的 runtime_dir），所以先读上一级。
 * 状态目录可被 CODEX_PLUS_STATE_DIR 改掉（本地构建、多开实例），写死家目录会读不到；
 * 家目录那份只作手工部署（hook 不在 runtime_dir 下）时的兜底。
 */
const RECEIPT_NAME = 'dictation-helper.json';
const RECEIPTS = [
  path.join(path.dirname(DIR), RECEIPT_NAME),
  path.join(os.homedir(), '.codex-session-delete', RECEIPT_NAME),
].filter((file, index, all) => all.indexOf(file) === index);
/** 页面调用主进程的 binding 名（page-dictation.js 按同名字面量调用）。 */
const BINDING = '__claudeCnDictationCall';
const MAX_DICTATION_AUDIO_BYTES = 25 * 1024 * 1024;
const MAX_DICTATION_AUDIO_BASE64_CHARS = Math.ceil(MAX_DICTATION_AUDIO_BYTES / 3) * 4;
const MAX_DICTATION_CALL_CHARS = MAX_DICTATION_AUDIO_BASE64_CHARS + 128 * 1024;
const MAX_DICTATION_RESPONSE_BYTES = 1024 * 1024;

/**
 * 拓展后台的凭据：Codex++ 的常驻 helper 写的端口和令牌。
 * 文件名必须与 crates/codex-plus-core/src/claude_page_host.rs 的 RECEIPT_FILE 一致；位置同听写凭据。
 */
const EXT_RECEIPT_NAME = 'claude-ext-host.json';
const EXT_RECEIPTS = [
  path.join(path.dirname(DIR), EXT_RECEIPT_NAME),
  path.join(os.homedir(), '.codex-session-delete', EXT_RECEIPT_NAME),
].filter((file, index, all) => all.indexOf(file) === index);
/** 页面能发的操作（与 claude-local 的页面接口同一组）。 */
const EXT_OPS = ['call', 'events', 'stop', 'route', 'status', 'config'];
const EXT_MAX_BODY = 1024 * 1024;
const EXT_MAX_REPLY = 4 * 1024 * 1024;
// JSON.stringify 可能把非 ASCII 字符转成六字符的 \u 转义，给解析前的字符串留出固定余量，
// 但不让页面把任意大的 binding payload 交给 JSON.parse。
const EXT_MAX_CALL_CHARS = 8 * 1024 * 1024;

function readExtReceipt() {
  for (const file of EXT_RECEIPTS) {
    try {
      const value = JSON.parse(fs.readFileSync(file, 'utf8'));
      if (
        value &&
        Number.isInteger(value.port) &&
        value.port > 0 &&
        value.port < 65536 &&
        typeof value.token === 'string' &&
        /^[0-9a-f-]{36}$/i.test(value.token)
      ) {
        return value;
      }
    } catch (e) {}
  }
  return null;
}

/**
 * 把页面的一次调用转给 Codex++ 的 helper（POST /claude-ext/v1/<op>），回它的答复。
 * 这里只是通道：拓展有没有启用、方法有没有声明，都由 helper 按清单校验。
 */
function forwardExtensionCall(op, body) {
  return new Promise((resolve) => {
    const receipt = readExtReceipt();
    if (!receipt) {
      resolve({ ok: false, error: '拓展后台由 Codex++ 托管，但它没有在运行：请先启动 Codex++', code: 'host_offline' });
      return;
    }
    let payload;
    try {
      payload = Buffer.from(JSON.stringify(body == null ? {} : body));
    } catch (e) {
      resolve({ ok: false, error: '请求内容无法序列化' });
      return;
    }
    if (payload.length > EXT_MAX_BODY) {
      resolve({ ok: false, error: '请求体太大' });
      return;
    }
    const request = http.request(
      {
        host: '127.0.0.1',
        port: receipt.port,
        method: 'POST',
        path: '/claude-ext/v1/' + op,
        headers: { 'Content-Type': 'application/json', 'Content-Length': payload.length, 'X-Codex-Plus-Claude-Ext': receipt.token },
      },
      (response) => {
        const chunks = [];
        let size = 0;
        let tooLarge = false;
        response.on('data', (chunk) => {
          if (tooLarge) return;
          size += chunk.length;
          if (size > EXT_MAX_REPLY) {
            tooLarge = true;
            response.destroy();
            resolve({ ok: false, error: '后台返回的内容太大' });
            return;
          }
          chunks.push(chunk);
        });
        response.on('error', (error) => {
          if (!tooLarge) resolve({ ok: false, error: '读取后台答复失败：' + ((error && error.message) || error) });
        });
        response.on('end', () => {
          if (tooLarge) return;
          let reply = null;
          try {
            reply = JSON.parse(Buffer.concat(chunks).toString('utf8'));
          } catch (e) {}
          if (reply && typeof reply === 'object' && typeof reply.ok === 'boolean') resolve(reply);
          else resolve({ ok: false, error: 'Codex++ 返回 ' + response.statusCode });
        });
      },
    );
    request.on('error', (error) =>
      resolve({ ok: false, error: '连不上 Codex++ 的拓展后台：' + ((error && error.message) || error), code: 'host_offline' }),
    );
    request.setTimeout(30000, () => request.destroy(new Error('超时')));
    request.end(payload);
  });
}

function log(msg) {
  try {
    if (fs.existsSync(LOG) && fs.statSync(LOG).size > 2 * 1024 * 1024) fs.writeFileSync(LOG, '');
    fs.appendFileSync(LOG, new Date().toISOString() + ' ' + msg + '\n');
  } catch (e) {}
}

/** 读取 launcher 落下的听写凭据；helper 没运行时返回 null。 */
function readReceipt() {
  for (const file of RECEIPTS) {
    try {
      const value = JSON.parse(fs.readFileSync(file, 'utf8'));
      if (
        value &&
        Number.isInteger(value.port) &&
        value.port > 0 &&
        value.port < 65536 &&
        typeof value.token === 'string' &&
        value.token
      ) {
        return value;
      }
    } catch (e) {}
  }
  return null;
}

/** 文件名与 MIME 会拼进 multipart 头，按白名单收敛，别让页面塞进换行。 */
function safeFilename(name) {
  const text = String(name || '');
  return /^[A-Za-z0-9._-]{1,64}$/.test(text) ? text : 'dictation.wav';
}

function safeMime(type) {
  const text = String(type || '').trim().toLowerCase();
  return /^[a-z]+\/[a-z0-9.+-]{1,32}$/.test(text) ? text : 'audio/wav';
}

/**
 * 把页面传来的音频交给 Codex++ 的 helper 转写（本地 SenseVoice 或用户配置的 ASR）。
 *
 * 走 node:http 而不是全局 fetch：主进程可能挂着系统代理，loopback 请求不该被代理接管。
 */
function transcribe(payload) {
  return new Promise((resolve, reject) => {
    const receipt = readReceipt();
    if (!receipt) {
      reject(new Error('Codex++ 语音服务未运行，请先启动 Codex++'));
      return;
    }
    const encoded = String((payload && payload.audioBase64) || '');
    if (encoded.length > MAX_DICTATION_AUDIO_BASE64_CHARS) {
      reject(new Error('录音超过 25 MiB 限制'));
      return;
    }
    let audio;
    try {
      audio = Buffer.from(encoded, 'base64');
    } catch (e) {
      reject(new Error('录音数据无法解码'));
      return;
    }
    if (!audio.length) {
      reject(new Error('录音为空'));
      return;
    }
    if (audio.length > MAX_DICTATION_AUDIO_BYTES) {
      reject(new Error('录音超过 25 MiB 限制'));
      return;
    }
    const boundary = 'codex-plus-claude-' + Date.now().toString(16);
    const head = Buffer.from(
      `--${boundary}\r\nContent-Disposition: form-data; name="file"; filename="${safeFilename(payload.filename)}"\r\n` +
        `Content-Type: ${safeMime(payload.mimeType)}\r\n\r\n`,
    );
    const tail = Buffer.from(`\r\n--${boundary}--\r\n`);
    const body = Buffer.concat([head, audio, tail]);
    const request = http.request(
      {
        host: '127.0.0.1',
        port: receipt.port,
        method: 'POST',
        path: '/dictation/transcribe',
        headers: {
          'Content-Type': `multipart/form-data; boundary=${boundary}`,
          'Content-Length': body.length,
          'X-Codex-Plus-Dictation-Token': receipt.token,
        },
      },
      (response) => {
        const chunks = [];
        let responseBytes = 0;
        let responseTooLarge = false;
        response.on('data', (chunk) => {
          if (responseTooLarge) return;
          responseBytes += chunk.length;
          if (responseBytes > MAX_DICTATION_RESPONSE_BYTES) {
            responseTooLarge = true;
            response.destroy();
            reject(new Error('语音服务响应过大'));
            return;
          }
          chunks.push(chunk);
        });
        response.on('error', (error) => {
          if (!responseTooLarge) reject(new Error('语音服务响应读取失败：' + ((error && error.message) || error)));
        });
        response.on('end', () => {
          if (responseTooLarge) return;
          const text = Buffer.concat(chunks).toString('utf8');
          let parsed = null;
          try {
            parsed = JSON.parse(text);
          } catch (e) {}
          if (response.statusCode !== 200) {
            reject(new Error((parsed && parsed.message) || `语音服务返回 ${response.statusCode}`));
            return;
          }
          if (!parsed || typeof parsed.text !== 'string') {
            reject(new Error('语音服务没有返回文本'));
            return;
          }
          resolve(parsed.text);
        });
      },
    );
    request.on('error', (error) => reject(new Error('无法连接语音服务：' + (error && error.message))));
    request.setTimeout(180000, () => request.destroy(new Error('语音转写超时')));
    request.end(body);
  });
}

/** 把结果投回页面；页面按 id 匹配自己那一次请求。 */
function deliver(wc, id, message) {
  try {
    if (!wc || wc.isDestroyed()) {
      log('deliver skipped ' + id + ': webContents gone');
      return;
    }
    const expression =
      'globalThis.__claudeCnDictationDeliver && globalThis.__claudeCnDictationDeliver(' +
      JSON.stringify(id) +
      ',' +
      JSON.stringify(message) +
      ')';
    // 用 electron 的 executeJavaScript 而不是 wc.debugger.sendCommand：后者会往
    // debugger 会话里插命令，实测在 bindingCalled 的回调里发出后页面收不到。
    Promise.resolve(wc.executeJavaScript(expression)).catch((error) =>
      log('deliver failed ' + id + ': ' + ((error && error.message) || error)),
    );
  } catch (e) {
    log('deliver error ' + id + ': ' + (e && e.message));
  }
}

/**
 * 放行麦克风。
 *
 * Claude 自己（3p 部署）会拒绝媒体权限，这里只放行受管 Claude 页面上的麦克风，
 * 避免默认 session 中的其他页面获得无关权限。
 */
function allowMicrophone(target, isAllowedWebContents) {
  try {
    const allowed = typeof isAllowedWebContents === 'function' ? isAllowedWebContents : () => false;
    const isMicrophonePermission = (permission, details) => {
      if (permission === 'microphone') return true;
      if (permission === 'media') {
        const mediaTypes = details && Array.isArray(details.mediaTypes) ? details.mediaTypes : [];
        return mediaTypes.length === 1 && (mediaTypes[0] === 'audio' || mediaTypes[0] === 'microphone');
      }
      return false;
    };
    target.setPermissionRequestHandler((wc, permission, callback, details) => {
      callback(allowed(wc) && isMicrophonePermission(permission, details));
    });
    target.setPermissionCheckHandler((wc, permission, _origin, details) => {
      return allowed(wc) && isMicrophonePermission(permission, details);
    });
  } catch (e) {
    log('microphone permission handler failed: ' + (e && e.message));
  }
}

/**
 * Computer Use 授权自检（仅 macOS、仅勾选了 Computer Use 制作的副本）。
 *
 * 由副本自己查自己的授权：isTrustedAccessibilityClient / getMediaAccessStatus
 * 查的是调用进程本身，不需要读 TCC.db，也就不需要「完全磁盘访问」。
 * 缺授权时 Computer Use 用不了，弹窗引导用户去系统设置；每次启动最多提醒一次。
 */
const CU_MARKER = '.cu-patched';

function computerUsePermissions(electron) {
  const { systemPreferences } = electron;
  let accessibility = false;
  let screen = false;
  try { accessibility = systemPreferences.isTrustedAccessibilityClient(false) === true; } catch (e) {}
  try { screen = systemPreferences.getMediaAccessStatus('screen') === 'granted'; } catch (e) {}
  return { accessibility, screen };
}

/** 让系统把副本登记进隐私列表并弹出官方提示，再打开对应设置页。 */
function requestComputerUsePermissions(electron, missing) {
  const { systemPreferences, desktopCapturer, shell } = electron;
  if (missing.accessibility) {
    // 传 true 会让 macOS 弹「去系统设置」提示，同时把副本加进辅助功能列表。
    try { systemPreferences.isTrustedAccessibilityClient(true); } catch (e) {}
  }
  if (missing.screen) {
    // 主动取一次屏幕源：系统会弹屏幕录制提示，并把副本加进列表。
    try {
      Promise.resolve(desktopCapturer.getSources({ types: ['screen'], thumbnailSize: { width: 1, height: 1 } }))
        .catch(() => {});
    } catch (e) {}
  }
  const anchor = missing.accessibility ? 'Privacy_Accessibility' : 'Privacy_ScreenCapture';
  shell.openExternal('x-apple.systempreferences:com.apple.preference.security?' + anchor).catch(() => {});
}

function checkComputerUsePermissions(electron) {
  if (process.platform !== 'darwin') return;
  if (!fs.existsSync(path.join(process.resourcesPath || '', CU_MARKER))) return;
  const { app, dialog, BrowserWindow } = electron;
  const granted = computerUsePermissions(electron);
  log('computer use permissions: accessibility=' + granted.accessibility + ' screen=' + granted.screen);
  if (granted.accessibility && granted.screen) return;
  const missing = { accessibility: !granted.accessibility, screen: !granted.screen };
  const names = [];
  if (missing.accessibility) names.push('辅助功能');
  if (missing.screen) names.push('屏幕录制');
  const parent = BrowserWindow.getFocusedWindow() || BrowserWindow.getAllWindows()[0];
  const options = {
    type: 'warning',
    buttons: ['去授权', '稍后'],
    defaultId: 0,
    cancelId: 1,
    message: 'Computer Use 还缺少系统授权，授权前无法使用',
    detail:
      '缺少：' + names.join('、') + '。\n\n' +
      '点「去授权」后在系统设置里打开「' + app.getName() + '」的开关。' +
      // 副本与官方版同一个 bundle id：列表里那一行可能是给官方版授的，副本照样过不了。
      '如果开关已经是打开的仍然提示，先用「−」删掉这一行，再重新打开本应用授权。' +
      (missing.screen ? '\n\n屏幕录制授权后需要退出并重新打开本应用才生效。' : ''),
  };
  const shown = parent ? dialog.showMessageBox(parent, options) : dialog.showMessageBox(options);
  Promise.resolve(shown)
    .then((result) => {
      if (result && result.response === 0) requestComputerUsePermissions(electron, missing);
    })
    .catch((e) => log('permission dialog failed: ' + (e && e.message)));
}

if (globalThis.__claudeCnHookInstalled) {
  log('already installed, skip');
} else {
  install();
}

function install() {
  let electron;
  try {
    electron = require('electron');
  } catch (e) {
    log('require("electron") failed: ' + (e && e.message));
    return;
  }
  const { app, session } = electron;
  if (!app) {
    log('no app object');
    return;
  }

  let SHIM = '';
  let DICTATION = '';
  try {
    SHIM = fs.readFileSync(SHIM_FILE, 'utf8');
    const locale = globalThis.__claudeCnTargetLocale || 'zh-Hans';
    SHIM = SHIM.replace("var LOCALE = 'zh-Hans';", 'var LOCALE = ' + JSON.stringify(locale) + ';');
  } catch (e) {
    log('cannot read ' + SHIM_FILE + ': ' + (e && e.message));
    return;
  }
  try {
    DICTATION = fs.readFileSync(DICTATION_FILE, 'utf8');
  } catch (e) {
    // 语音脚本缺失不该影响汉化本身，只记一条日志。
    log('cannot read ' + DICTATION_FILE + ': ' + (e && e.message));
  }
  // 管理器的「增强功能」开关：语音输入关掉时不注入入口，
  // 界面汉化关掉时不注入中文界面那一段（副本按原语言跑）。
  if (globalThis.__claudeCnVoiceInput === false) {
    DICTATION = '';
    log('voice input disabled by settings');
  }
  if (globalThis.__claudeCnLocalization === false) {
    SHIM = '';
    log('localization disabled by settings');
  }
  const PLAN = readPagePlan();
  const EXTENSIONS = pageExtensionSources(PLAN);
  if (EXTENSIONS.length) log('page extensions: ' + EXTENSIONS.length + ' file(s)');
  // 拓展包调后台的通道：名字由计划给出。计划每次页面加载现读，所以之后才启用的拓展也用得上这条通道。
  const EXT_BINDING = PLAN && PLAN.binding && typeof PLAN.binding.name === 'string' && typeof PLAN.binding.deliver === 'string'
    ? PLAN.binding
    : null;

  const HOST = /(^|\.)claude\.(ai|com)$/;
  const hostOf = (url) => {
    try {
      const u = new URL(url);
      if (HOST.test(u.hostname)) return true;
      // 本地主界面：app://localhost/...
      return u.protocol === 'app:' && u.hostname === 'localhost';
    } catch (e) {
      return false;
    }
  };

  const ARMED = new WeakSet();
  const ARM_REGISTRATIONS = new WeakMap();
  const RELOADED = new WeakSet();

  try {
    const timeoutReady = globalThis.__claudeCnBashTimeoutReady
      ?? require('./bash-timeout.js').beginTimeoutOverrides(globalThis.__claudeCnBashTimeout);
    Promise.resolve(timeoutReady).then((result) => {
      if (result?.error) log('Cowork Bash timeout unavailable: ' + result.error);
    }).catch((error) => log('Cowork Bash timeout unavailable: ' + String(error?.message || error)));
  } catch (error) {
    const result = { enabled: true, prepared: false, error: String(error?.message || error) };
    globalThis.__claudeCnBashTimeoutResult = result;
    globalThis.__claudeCnBashTimeoutReady = Promise.resolve(result);
    log('Cowork Bash timeout unavailable: ' + result.error);
  }

  const isDefaultSession = (wc) => {
    try {
      return wc.session === session.defaultSession;
    } catch (e) {
      return false;
    }
  };

  const isTrustedPage = (wc) => {
    try {
      return !!wc && !wc.isDestroyed() && isDefaultSession(wc) && ARMED.has(wc) && hostOf(wc.getURL());
    } catch (e) {
      return false;
    }
  };

  const clearArm = (wc, why) => {
    const registration = ARM_REGISTRATIONS.get(wc);
    ARM_REGISTRATIONS.delete(wc);
    ARMED.delete(wc);
    if (!registration || !wc || wc.isDestroyed()) return;
    const dbg = wc.debugger;
    for (const name of registration.bindingNames) {
      dbg.sendCommand('Runtime.removeBinding', { name }).catch(() => {});
    }
    for (const identifier of registration.scriptIds) {
      dbg.sendCommand('Page.removeScriptToEvaluateOnNewDocument', { identifier }).catch(() => {});
    }
    log('disarmed (' + why + ')');
  };

  const verify = (wc, tag) => {
    setTimeout(() => {
      try {
        if (!isTrustedPage(wc) || !wc.debugger.isAttached()) return;
        wc.debugger
          .sendCommand('Runtime.evaluate', {
            expression:
              'JSON.stringify({at:window.__claude_zh_locale_at__||null,' +
              'fixed:window.__claude_zh_locale_fixed__||0,' +
              'spa:localStorage.getItem("spa:locale"),' +
              'pref:localStorage.getItem("claude-zh:locale"),' +
              'lang:document.documentElement.lang})',
            returnByValue: true,
          })
          .then((r) => {
            const v = String((r && r.result && r.result.value) || '');
            log(tag + ' verify ' + v);
            let at = null;
            try {
              at = JSON.parse(v).at;
            } catch (e) {}
            if (SHIM && (at === null || at === undefined) && !RELOADED.has(wc)) {
              RELOADED.add(wc);
              log(tag + ' page script missed the document, reloading once');
              try { wc.reload(); } catch (e) {}
            }
          })
          .catch((e) => log(tag + ' verify failed: ' + (e && e.message)));
      } catch (e) {
        log(tag + ' verify error: ' + (e && e.message));
      }
    }, 3000);
  };

  /** 页面请求一次转写：解析 payload、转写、把结果投回去。 */
  const handleDictationCall = (wc, raw) => {
    if (!isTrustedPage(wc)) return;
    const serialized = String(raw || '');
    if (serialized.length > MAX_DICTATION_CALL_CHARS) {
      log('dictation request too large, ignored');
      return;
    }
    let message = null;
    try {
      message = JSON.parse(serialized);
    } catch (e) {}
    const id = message && typeof message.id === 'string' ? message.id : '';
    if (!id) return;
    const deliverIfTrusted = (message) => {
      if (isTrustedPage(wc)) deliver(wc, id, message);
    };
    if (message.action === 'status') {
      deliverIfTrusted({ ok: true, available: !!readReceipt() });
      return;
    }
    transcribe(message)
      .then((text) => {
        log('dictation ok ' + id + ' chars=' + text.length);
        deliverIfTrusted({ ok: true, text });
      })
      .catch((error) => {
        log('dictation failed ' + id + ': ' + ((error && error.message) || error));
        deliverIfTrusted({ ok: false, message: String((error && error.message) || error) });
      });
  };

  /** 把答复投回页面的拓展运行时；页面按 id 匹配自己那一次调用。 */
  const deliverExtension = (wc, id, reply) => {
    try {
      if (!isTrustedPage(wc) || !EXT_BINDING) return;
      const fn = 'globalThis[' + JSON.stringify(EXT_BINDING.deliver) + ']';
      // 和听写一样用 executeJavaScript 回投：在 bindingCalled 的回调里走 debugger 发命令，页面收不到。
      Promise.resolve(wc.executeJavaScript(fn + ' && ' + fn + '(' + JSON.stringify(id) + ',' + JSON.stringify(reply) + ')')).catch((error) =>
        log('extension deliver failed ' + id + ': ' + ((error && error.message) || error)),
      );
    } catch (e) {
      log('extension deliver error ' + id + ': ' + (e && e.message));
    }
  };

  /** 页面里的拓展调后台：{ id, op, body } → 转给 Codex++，把答复投回去。 */
  const handleExtensionCall = (wc, raw) => {
    if (!isTrustedPage(wc)) return;
    const serialized = String(raw || '');
    if (serialized.length > EXT_MAX_CALL_CHARS) {
      log('extension request too large, ignored');
      return;
    }
    let message = null;
    try {
      message = JSON.parse(serialized);
    } catch (e) {}
    const id = message && typeof message.id === 'string' && message.id.length <= 64 ? message.id : '';
    if (!id) return;
    if (EXT_OPS.indexOf(message.op) === -1) {
      deliverExtension(wc, id, { ok: false, error: '没有这个接口' });
      return;
    }
    forwardExtensionCall(message.op, message.body).then((reply) => deliverExtension(wc, id, reply));
  };

  /**
   * 给页面注入拓展运行时和每个拓展包：页面解析完后执行，每次现读计划（改了开关、配置刷新页面就生效）。
   * 一个包一段：语法错误、运行出错都只坏它自己，原因记到运行时里那个包的状态上。
   */
  const injectPackages = (wc, why) => {
    try {
      if (!wc || wc.isDestroyed() || !ARMED.has(wc) || !hostOf(wc.getURL())) return;
      const plan = readPagePlan();
      if (!plan || !plan.runtime || !Array.isArray(plan.packages) || !plan.packages.length) return;
      const runtime = renderPieces(plan.runtime.pieces, null);
      if (runtime === null) return;
      const markFailed = (key, reason) =>
        wc.executeJavaScript(
          'window.__codexPlusUserScripts && window.__codexPlusUserScripts.markFailed && window.__codexPlusUserScripts.markFailed(' +
            JSON.stringify(key) + ',' + JSON.stringify(String(reason).slice(0, 2000)) + ')',
        ).catch(() => {});
      let chain = Promise.resolve(wc.executeJavaScript(runtime)).then(
        () => true,
        (error) => {
          log('extension runtime failed: ' + ((error && error.message) || error));
          return false;
        },
      );
      for (const item of plan.packages) {
        chain = chain.then((ready) => {
          if (!ready || !isTrustedPage(wc)) return false;
          const source = renderPieces(item.pieces, item.root);
          if (source === null) return markFailed(item.key, '读不到拓展包里的文件').then(() => true);
          return Promise.resolve(wc.executeJavaScript(source)).then(
            () => true,
            (error) => markFailed(item.key, (error && error.message) || error).then(() => true),
          );
        });
      }
      chain.then((ready) => {
        if (ready) log('extension packages injected (' + why + '): ' + plan.packages.length);
      });
    } catch (e) {
      log('extension inject error: ' + (e && e.message));
    }
  };

  const arm = (wc, why) => {
    try {
      if (!wc || wc.isDestroyed() || ARMED.has(wc)) return;
      if (!isDefaultSession(wc) || !hostOf(wc.getURL())) return;
      const registration = { bindingNames: new Set(), scriptIds: new Set() };
      ARM_REGISTRATIONS.set(wc, registration);
      ARMED.add(wc);
      const dbg = wc.debugger;
      if (!dbg.isAttached()) dbg.attach('1.3');
      const addBinding = (name, label) => {
        dbg.sendCommand('Runtime.addBinding', { name }).then(() => {
          const current = ARM_REGISTRATIONS.get(wc);
          if (current !== registration || !ARMED.has(wc)) {
            dbg.sendCommand('Runtime.removeBinding', { name }).catch(() => {});
            return;
          }
          registration.bindingNames.add(name);
        }).catch((e) => {
          log(label + ' binding failed: ' + (e && e.message));
        });
      };
      const addScript = (source) => dbg.sendCommand('Page.addScriptToEvaluateOnNewDocument', { source }).then((result) => {
        const identifier = result && result.identifier;
        const current = ARM_REGISTRATIONS.get(wc);
        if (current !== registration || !ARMED.has(wc)) {
          if (identifier) dbg.sendCommand('Page.removeScriptToEvaluateOnNewDocument', { identifier }).catch(() => {});
          return false;
        }
        if (identifier) registration.scriptIds.add(identifier);
        return true;
      });
      // Runtime 域必须先打开，bindingCalled 事件才会派发。
      dbg.sendCommand('Runtime.enable').catch(() => {});
      // 语音输入关掉时连通道都不注册：页面里不会出现那个可调用的全局函数。
      if (DICTATION) {
        addBinding(BINDING, 'dictation');
        dbg.on('message', (_event, method, params) => {
          if (method !== 'Runtime.bindingCalled' || !params || params.name !== BINDING) return;
          if (!isTrustedPage(wc)) {
            clearArm(wc, 'untrusted binding call');
            return;
          }
          try {
            handleDictationCall(wc, params.payload);
          } catch (e) {
            log('dictation dispatch error: ' + (e && e.message));
          }
        });
      }
      // 拓展包调后台的通道。只认顶层页面主世界发来的调用：同站的子框架也看得到这个 binding，
      // 这里按执行上下文认出它们并丢掉。
      if (EXT_BINDING) {
        let mainFrame = null;
        const contexts = new Map();
        dbg.sendCommand('Page.getFrameTree').then((tree) => {
          mainFrame = (tree && tree.frameTree && tree.frameTree.frame && tree.frameTree.frame.id) || null;
        }).catch(() => {});
        addBinding(EXT_BINDING.name, 'extension');
        dbg.on('message', (_event, method, params) => {
          if (!params) return;
          if (method === 'Runtime.executionContextCreated' && params.context) {
            const aux = params.context.auxData || {};
            contexts.set(params.context.id, { frame: aux.frameId || null, main: aux.isDefault === true });
          } else if (method === 'Runtime.executionContextDestroyed') {
            contexts.delete(params.executionContextId);
          } else if (method === 'Runtime.executionContextsCleared') {
            contexts.clear();
          } else if (method === 'Page.frameNavigated' && params.frame && !params.frame.parentId) {
            mainFrame = params.frame.id;
          } else if (method === 'Runtime.bindingCalled' && params.name === EXT_BINDING.name) {
            if (!isTrustedPage(wc)) {
              clearArm(wc, 'untrusted binding call');
              return;
            }
            const context = contexts.get(params.executionContextId);
            if (!context || !context.main || !mainFrame || context.frame !== mainFrame) {
              log('extension call ignored: not the top page');
              return;
            }
            try {
              handleExtensionCall(wc, params.payload);
            } catch (e) {
              log('extension dispatch error: ' + (e && e.message));
            }
          }
        });
      }
      dbg.sendCommand('Page.enable').catch(() => {});
      addScript(SHIM + '\n;\n' + (DICTATION || '')).then((registered) => {
        if (!registered || !isTrustedPage(wc)) return;
        log('armed (' + why + ')');
        // 已经加载完的页面不会再走 addScriptToEvaluateOnNewDocument，这里补一次注入；
        // 脚本自身有幂等守卫，重复注入没有副作用。
        if (DICTATION && isTrustedPage(wc)) {
          dbg.sendCommand('Runtime.evaluate', { expression: DICTATION }).catch(() => {});
        }
        // 拓展包同理：页面已经解析完就补跑一次（运行时和每个包都只会生效一次）。
        if (!wc.isLoading() && isTrustedPage(wc)) injectPackages(wc, 'armed');
        verify(wc, '(armed)');
      })
        .catch((e) => {
          clearArm(wc, 'arm failed');
          log('arm failed: ' + (e && e.message));
        });
      // 页面扩展各自一段，和汉化 / 听写分开：哪段注册失败都不连累别的。已加载的页面同样补跑一次（有幂等守卫）。
      for (const source of EXTENSIONS) {
        addScript(source)
          .then((registered) => registered && isTrustedPage(wc) && dbg.sendCommand('Runtime.evaluate', { expression: source }))
          .catch((e) => log('page extension failed: ' + (e && e.message)));
      }
    } catch (e) {
      clearArm(wc, 'arm error');
      log('arm error: ' + (e && e.message));
    }
  };

  const watch = (wc) => {
    try {
      if (!wc || wc.isDestroyed() || !isDefaultSession(wc)) return;
      arm(wc, 'created');
      wc.on('did-start-navigation', (_e, url, _ip, main) => {
        if (!main) return;
        if (hostOf(url)) arm(wc, 'navigation');
        else clearArm(wc, 'navigation away');
      });
      wc.on('did-navigate', (_e, url) => {
        if (hostOf(url)) arm(wc, 'navigated');
        else clearArm(wc, 'navigated away');
      });
      wc.on('did-finish-load', () => {
        if (hostOf(wc.getURL())) verify(wc, '(load)');
      });
      // 顶层页面每次解析完都注入一遍拓展包（刷新页面、换地址都会重新来）。
      wc.on('dom-ready', () => injectPackages(wc, 'dom-ready'));
    } catch (e) {
      log('watch error: ' + (e && e.message));
    }
  };

  try {
    // 注入器连得够快时 hook 会在 app ready 之前装载，这时读 session.defaultSession 会抛
    // 「Session can only be received when app is ready」，整条 hook 跟着失败。
    // 监听器先挂上（webContents 都在 ready 之后才创建），麦克风放行等 ready 再做。
    app.on('web-contents-created', (_e, wc) => watch(wc));
    electron.webContents.getAllWebContents().forEach((wc) => watch(wc));
    globalThis.__claudeCnHookInstalled = true;
    log('hook installed (Claude ' + app.getVersion() + ', pid ' + process.pid + ')');
    app.whenReady()
      .then(() => allowMicrophone(session.defaultSession, (wc) => {
        try {
          return isDefaultSession(wc) && hostOf(wc.getURL());
        } catch (e) {
          return false;
        }
      }))
      .catch((e) => log('microphone permission handler failed: ' + (e && e.message)));
    // 等主窗口出来再查，弹窗才能挂在窗口上而不是孤零零浮在桌面。
    app.whenReady()
      .then(() => new Promise((resolve) => setTimeout(resolve, 2500)))
      .then(() => checkComputerUsePermissions(electron))
      .catch((e) => log('permission check failed: ' + (e && e.message)));
  } catch (e) {
    log('wire failed: ' + (e && e.message));
  }
}
