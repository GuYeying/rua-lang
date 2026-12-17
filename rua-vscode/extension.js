'use strict';

const path = require('path');
const vscode = require('vscode');

const {
  DEFAULT_ARGS,
  DEFAULT_TIMEOUT_MS,
  expandTemplate,
  formatDiagnosticMessage,
  parseCheckerOutput,
  resolveWorkingDirectory,
  runChecker,
} = require('./lib/tooling');

const DIAG_SOURCE = 'rua';
const CHANGE_DEBOUNCE_MS = 500;

let diagnosticCollection;
let output;
let statusBar;

let generation = 0;
let activeCheck = null; // { abort }
let timers = new Map(); // document uri -> Timeout
let checkedVersions = new Map(); // document uri -> version
let docSummaries = new Map(); // document uri -> { kind, text }
let lastShownError = '';
let trustNoticeShown = false;

function isRuaDocument(doc) {
  return Boolean(doc && doc.languageId === 'rua');
}

function isLocalRuaDocument(doc) {
  return isRuaDocument(doc) && doc.uri && doc.uri.scheme === 'file';
}

function configFor(doc) {
  return vscode.workspace.getConfiguration('rua.tooling', doc.uri);
}

function buildContext(doc) {
  const folder = vscode.workspace.getWorkspaceFolder(doc.uri);
  const file = doc.uri.fsPath;
  const fileDir = path.dirname(file);
  // 单文件（没有打开文件夹）时，${workspaceFolder} 回退到文件所在目录。
  const workspaceFolder = folder ? folder.uri.fsPath : fileDir;
  return { file, fileDir, workspaceFolder };
}

function setStatus(kind, text) {
  if (!statusBar) return;
  const icons = {
    checking: '$(sync~spin)',
    ok: '$(check)',
    warning: '$(warning)',
    error: '$(error)',
    untrusted: '$(lock)',
    idle: '$(code)',
  };
  statusBar.text = `${icons[kind] || icons.idle} Rua`;
  statusBar.tooltip = text || 'Rua';
  statusBar.command = 'rua.recheck';
  statusBar.backgroundColor =
    kind === 'error'
      ? new vscode.ThemeColor('statusBarItem.errorBackground')
      : kind === 'warning'
        ? new vscode.ThemeColor('statusBarItem.warningBackground')
        : undefined;
  statusBar.show();
}

function setSummary(doc, kind, text) {
  docSummaries.set(doc.uri.toString(), { kind, text });
  setStatus(kind, text);
}

function applyBackendError(doc, message) {
  output.appendLine(`error: ${message}`);
  diagnosticCollection.clear();
  const diag = new vscode.Diagnostic(
    new vscode.Range(0, 0, 0, 1),
    message,
    vscode.DiagnosticSeverity.Error
  );
  diag.source = DIAG_SOURCE;
  diagnosticCollection.set(doc.uri, [diag]);
  setSummary(doc, 'error', `Rua: ${firstLine(message)}`);

  if (message !== lastShownError) {
    lastShownError = message;
    const action = '查看日志';
    vscode.window.showErrorMessage(`Rua: ${firstLine(message, 300)}`, action).then((choice) => {
      if (choice === action) output.show(true);
    });
  }
}

function firstLine(text, maxLength = 500) {
  const line = String(text || '').trim().split(/\r?\n/)[0] || '';
  return line.length > maxLength ? `${line.slice(0, maxLength)}…` : line;
}

function backendFailureMessage(err, command, cwd) {
  if (err && err.code === 'ENOENT') {
    return `无法启动检查器（command: ${command}，cwd: ${cwd}）：找不到可执行文件或工作目录。请确认 Rua CLI 已安装并在 PATH 中，或配置 rua.tooling.command。`;
  }
  return `无法启动检查器（command: ${command}）：${err && err.message ? err.message : String(err)}`;
}

function showTrustNoticeOnce() {
  if (trustNoticeShown) return;
  trustNoticeShown = true;
  vscode.window
    .showInformationMessage('Rua: 当前工作区尚未受信任，已暂停运行检查器。信任工作区后会恢复检查。')
    .then(undefined, () => {});
}

function applyDiagnostics(parsed, cwd) {
  diagnosticCollection.clear();
  const groups = new Map();
  for (const d of parsed.diagnostics) {
    const absPath = path.isAbsolute(d.path) ? path.normalize(d.path) : path.resolve(cwd, d.path);
    const uri = vscode.Uri.file(absPath);
    const startLine = Math.max(0, d.line - 1);
    const startCol = Math.max(0, d.col - 1);
    let endLine = Math.max(0, d.endLine - 1);
    let endCol = Math.max(0, d.endCol - 1);
    if (endLine < startLine || (endLine === startLine && endCol <= startCol)) {
      endLine = startLine;
      endCol = startCol + 1;
    }
    const severity =
      d.severity === 'error'
        ? vscode.DiagnosticSeverity.Error
        : d.severity === 'warning'
          ? vscode.DiagnosticSeverity.Warning
          : vscode.DiagnosticSeverity.Information;
    const diag = new vscode.Diagnostic(
      new vscode.Range(startLine, startCol, endLine, endCol),
      formatDiagnosticMessage(d),
      severity
    );
    diag.source = DIAG_SOURCE;
    if (d.phase && d.phase !== 'check') diag.code = d.phase;
    const key = uri.toString();
    let group = groups.get(key);
    if (!group) {
      group = { uri, items: [] };
      groups.set(key, group);
    }
    group.items.push(diag);
  }
  for (const { uri, items } of groups.values()) {
    diagnosticCollection.set(uri, items);
  }
}

async function checkDocument(doc, options = {}) {
  if (!doc || doc.isClosed || !isRuaDocument(doc)) return;
  const key = doc.uri.toString();

  if (doc.uri.scheme !== 'file') {
    setSummary(doc, 'idle', 'Rua: 暂只支持本地 file:// 文件');
    return;
  }

  const cfg = configFor(doc);
  if (!cfg.get('enabled', true)) {
    checkedVersions.delete(key);
    docSummaries.delete(key);
    if (activeCheck) {
      activeCheck.abort();
      activeCheck = null;
    }
    diagnosticCollection.clear();
    statusBar.hide();
    return;
  }

  if (vscode.workspace.isTrusted === false) {
    setSummary(doc, 'untrusted', 'Rua: 工作区未受信任，检查已暂停');
    showTrustNoticeOnce();
    return;
  }

  if (!options.force && checkedVersions.get(key) === doc.version) {
    const summary = docSummaries.get(key);
    setStatus(summary ? summary.kind : 'idle', summary ? summary.text : 'Rua: 尚未检查');
    return;
  }

  const ctx = buildContext(doc);
  const rawCommand = String(cfg.get('command', '') || '').trim();
  const command = expandTemplate(rawCommand || 'rua', ctx);
  const argsTemplate = cfg.get('args', DEFAULT_ARGS);
  if (!Array.isArray(argsTemplate) || argsTemplate.some((a) => typeof a !== 'string')) {
    applyBackendError(doc, '配置 `rua.tooling.args` 必须是字符串数组。');
    return;
  }
  const args = argsTemplate.map((a) => expandTemplate(a, ctx));
  const cwd = resolveWorkingDirectory(cfg.get('cwd', '${workspaceFolder}'), ctx);
  const timeoutRaw = Number(cfg.get('timeoutMs', DEFAULT_TIMEOUT_MS));
  const timeoutMs =
    Number.isFinite(timeoutRaw) && timeoutRaw >= 1000
      ? Math.min(timeoutRaw, 120000)
      : DEFAULT_TIMEOUT_MS;
  const checkedVersion = doc.version;

  if (activeCheck) {
    try {
      activeCheck.abort();
    } catch {
      // 旧检查已经结束。
    }
    activeCheck = null;
  }
  const myGeneration = ++generation;
  const abort = new AbortController();
  activeCheck = abort;

  setStatus('checking', 'Rua: 正在检查…');
  output.appendLine(`[${new Date().toLocaleTimeString()}] check ${doc.uri.fsPath}`);
  output.appendLine(`  ${command} ${args.join(' ')}`);
  output.appendLine(`  cwd: ${cwd}`);

  let result;
  try {
    result = await runChecker(
      { command, args, cwd, timeoutMs },
      { signal: abort.signal }
    );
  } catch (err) {
    if (err && err.name === 'AbortError') return;
    if (myGeneration !== generation) return;
    if (activeCheck === abort) activeCheck = null;
    applyBackendError(doc, backendFailureMessage(err, command, cwd));
    return;
  }

  if (myGeneration !== generation || doc.isClosed) return;
  if (activeCheck === abort) activeCheck = null;

  const stderr = String(result.stderr || '').trim();
  if (stderr) output.appendLine(stderr);
  if (result.timedOut) {
    applyBackendError(doc, `检查超时（超过 ${timeoutMs} ms），已终止检查器。`);
    return;
  }

  if (!result.stdout.trim()) {
    const codeText = result.code === null ? result.signal || '未知' : String(result.code);
    const detail = stderr ? `：${firstLine(stderr)}` : '';
    applyBackendError(doc, `检查器没有输出诊断 JSON（退出码 ${codeText}）${detail}`);
    return;
  }

  let parsed;
  try {
    parsed = parseCheckerOutput(result.stdout);
  } catch (err) {
    applyBackendError(doc, `检查器输出不符合 Rua 诊断协议 v1：${err.message}`);
    return;
  }

  if (result.code !== 0 && result.code !== 1) {
    output.appendLine(`warning: 检查器退出码为 ${result.code}，但输出符合协议，已采用其诊断。`);
  }

  applyDiagnostics(parsed, cwd);
  checkedVersions.set(key, checkedVersion);

  const errors = parsed.diagnostics.filter((d) => d.severity === 'error').length;
  const warnings = parsed.diagnostics.filter((d) => d.severity === 'warning').length;
  if (errors > 0) {
    setSummary(
      doc,
      'error',
      `Rua: ${errors} 个错误${warnings ? `，${warnings} 个警告` : ''}`
    );
  } else if (warnings > 0) {
    setSummary(doc, 'warning', `Rua: ${warnings} 个警告`);
  } else {
    setSummary(doc, 'ok', 'Rua: 检查通过');
  }
  lastShownError = '';
}

function scheduleCheck(doc, delayMs = 0, options = {}) {
  const key = doc.uri.toString();
  const existing = timers.get(key);
  if (existing) clearTimeout(existing);
  const run = () => {
    timers.delete(key);
    checkDocument(doc, options).catch((err) => {
      output.appendLine(`internal error: ${err && err.stack ? err.stack : err}`);
    });
  };
  if (delayMs <= 0) {
    run();
  } else {
    timers.set(key, setTimeout(run, delayMs));
  }
}

function clearTimerFor(doc) {
  const key = doc.uri.toString();
  const timer = timers.get(key);
  if (timer) {
    clearTimeout(timer);
    timers.delete(key);
  }
}

function updateStatusForEditor(editor) {
  const doc = editor && editor.document;
  if (!doc || !isRuaDocument(doc)) {
    statusBar.hide();
    return;
  }
  if (doc.uri.scheme !== 'file') {
    setStatus('idle', 'Rua: 暂只支持本地 file:// 文件');
    return;
  }
  if (vscode.workspace.isTrusted === false) {
    setStatus('untrusted', 'Rua: 工作区未受信任，检查已暂停');
    return;
  }
  const summary = docSummaries.get(doc.uri.toString());
  if (summary) {
    setStatus(summary.kind, summary.text);
  } else {
    setStatus('idle', 'Rua: 等待检查');
  }
}

function activate(context) {
  diagnosticCollection = vscode.languages.createDiagnosticCollection('rua');
  output = vscode.window.createOutputChannel('Rua');
  statusBar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 20);
  statusBar.name = 'Rua';
  context.subscriptions.push(diagnosticCollection, output, statusBar);

  context.subscriptions.push(
    vscode.commands.registerCommand('rua.recheck', () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor || !isLocalRuaDocument(editor.document)) {
        vscode.window.showInformationMessage('Rua: 当前编辑器不是本地 Rua 文件。');
        return;
      }
      const doc = editor.document;
      checkedVersions.delete(doc.uri.toString());
      scheduleCheck(doc, 0, { force: true });
    }),
    vscode.commands.registerCommand('rua.showOutput', () => output.show(true)),

    vscode.workspace.onDidOpenTextDocument((doc) => {
      if (isRuaDocument(doc)) scheduleCheck(doc, 0);
    }),
    vscode.workspace.onDidSaveTextDocument((doc) => {
      if (isRuaDocument(doc)) scheduleCheck(doc, 0, { force: true });
    }),
    vscode.workspace.onDidChangeTextDocument((event) => {
      const doc = event.document;
      if (!isRuaDocument(doc)) return;
      if (!configFor(doc).get('runOnChange', true)) return;
      scheduleCheck(doc, CHANGE_DEBOUNCE_MS);
    }),
    vscode.workspace.onDidCloseTextDocument((doc) => {
      clearTimerFor(doc);
      checkedVersions.delete(doc.uri.toString());
      docSummaries.delete(doc.uri.toString());
      diagnosticCollection.delete(doc.uri);
      const editor = vscode.window.activeTextEditor;
      if (!editor || !isRuaDocument(editor.document)) statusBar.hide();
    }),
    vscode.window.onDidChangeActiveTextEditor((editor) => {
      if (editor && isLocalRuaDocument(editor.document)) {
        scheduleCheck(editor.document, 0);
      } else {
        updateStatusForEditor(editor);
      }
    }),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (!event.affectsConfiguration('rua.tooling')) return;
      checkedVersions.clear();
      docSummaries.clear();
      lastShownError = '';
      if (activeCheck) {
        activeCheck.abort();
        activeCheck = null;
      }
      const editor = vscode.window.activeTextEditor;
      if (editor && isLocalRuaDocument(editor.document)) {
        scheduleCheck(editor.document, 0, { force: true });
      } else {
        diagnosticCollection.clear();
        updateStatusForEditor(editor);
      }
    }),
    vscode.workspace.onDidGrantWorkspaceTrust(() => {
      trustNoticeShown = false;
      checkedVersions.clear();
      lastShownError = '';
      const editor = vscode.window.activeTextEditor;
      if (editor && isLocalRuaDocument(editor.document)) {
        scheduleCheck(editor.document, 0, { force: true });
      } else {
        for (const doc of vscode.workspace.textDocuments) {
          if (isLocalRuaDocument(doc) && !doc.isClosed) {
            scheduleCheck(doc, 0, { force: true });
            break;
          }
        }
      }
    }),
    {
      dispose() {
        if (activeCheck) {
          try {
            activeCheck.abort();
          } catch {
            // 已结束。
          }
          activeCheck = null;
        }
        for (const timer of timers.values()) clearTimeout(timer);
        timers.clear();
      },
    }
  );

  const activeEditor = vscode.window.activeTextEditor;
  if (activeEditor && isLocalRuaDocument(activeEditor.document)) {
    scheduleCheck(activeEditor.document, 0);
  }
}

function deactivate() {
  if (activeCheck) {
    try {
      activeCheck.abort();
    } catch {
      // 已结束。
    }
  }
}

module.exports = { activate, deactivate };