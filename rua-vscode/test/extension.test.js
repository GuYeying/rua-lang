'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const Module = require('node:module');

const FIXTURE = path.join(__dirname, 'fixtures', 'fake-checker.js');

class MockPosition {
  constructor(line, character) {
    this.line = line;
    this.character = character;
  }
}

class MockRange {
  constructor(startLine, startChar, endLine, endChar) {
    this.start = new MockPosition(startLine, startChar);
    this.end = new MockPosition(endLine, endChar);
  }
}

class MockDiagnostic {
  constructor(range, message, severity) {
    this.range = range;
    this.message = message;
    this.severity = severity;
    this.source = undefined;
    this.code = undefined;
  }
}

class MockUri {
  constructor(fsPath) {
    this.scheme = 'file';
    this.fsPath = fsPath;
  }
  static file(p) {
    return new MockUri(path.resolve(p));
  }
  toString() {
    return `file:///${this.fsPath.replace(/\\/g, '/')}`;
  }
}

function createMockVscode(options = {}) {
  const config = {
    enabled: true,
    command: process.execPath,
    args: [FIXTURE, 'bad', '{file}'],
    cwd: '${workspaceFolder}',
    timeoutMs: 5000,
    runOnChange: true,
    ...options.config,
  };
  const listeners = new Map();
  const collectionData = new Map();
  const logLines = [];
  const notifications = [];
  const statusBar = {
    text: '',
    tooltip: '',
    command: '',
    visible: false,
    show() {
      this.visible = true;
    },
    hide() {
      this.visible = false;
    },
  };

  const workspaceFolderUri = MockUri.file(options.workspace || path.join(__dirname, '..'));
  const mock = {
    Position: MockPosition,
    Range: MockRange,
    Diagnostic: MockDiagnostic,
    Uri: MockUri,
    DiagnosticSeverity: { Error: 0, Warning: 1, Information: 2 },
    StatusBarAlignment: { Left: 1, Right: 2 },
    ThemeColor: class ThemeColor {
      constructor(id) {
        this.id = id;
      }
    },
    workspace: {
      isTrusted: options.trusted !== false,
      textDocuments: [],
      getConfiguration(section) {
        assert.equal(section, 'rua.tooling');
        return {
          get(key, fallback) {
            return Object.prototype.hasOwnProperty.call(config, key) ? config[key] : fallback;
          },
        };
      },
      getWorkspaceFolder(uri) {
        if (!uri.fsPath.startsWith(workspaceFolderUri.fsPath)) return undefined;
        return { uri: workspaceFolderUri };
      },
      onDidOpenTextDocument(cb) {
        listeners.set('open', cb);
        return { dispose() {} };
      },
      onDidSaveTextDocument(cb) {
        listeners.set('save', cb);
        return { dispose() {} };
      },
      onDidChangeTextDocument(cb) {
        listeners.set('change', cb);
        return { dispose() {} };
      },
      onDidCloseTextDocument(cb) {
        listeners.set('close', cb);
        return { dispose() {} };
      },
      onDidChangeConfiguration(cb) {
        listeners.set('config', cb);
        return { dispose() {} };
      },
      onDidGrantWorkspaceTrust(cb) {
        listeners.set('trust', cb);
        return { dispose() {} };
      },
    },
    window: {
      activeTextEditor: options.activeEditor,
      createOutputChannel() {
        return {
          appendLine(line) {
            logLines.push(line);
          },
          show() {},
        };
      },
      createStatusBarItem() {
        return statusBar;
      },
      showErrorMessage(message, ...items) {
        notifications.push({ type: 'error', message, items });
        return Promise.resolve(undefined);
      },
      showInformationMessage(message, ...items) {
        notifications.push({ type: 'info', message, items });
        return Promise.resolve(undefined);
      },
      onDidChangeActiveTextEditor(cb) {
        listeners.set('active', cb);
        return { dispose() {} };
      },
    },
    languages: {
      createDiagnosticCollection() {
        return {
          clear() {
            collectionData.clear();
          },
          set(uri, items) {
            collectionData.set(uri.toString(), items);
          },
          delete(uri) {
            collectionData.delete(uri.toString());
          },
          get(uri) {
            return collectionData.get(uri.toString());
          },
        };
      },
    },
    commands: {
      registerCommand(name, cb) {
        listeners.set(`command:${name}`, cb);
        return { dispose() {} };
      },
    },
  };

  return { mock, listeners, collectionData, logLines, notifications, statusBar, config };
}

async function waitFor(predicate, timeoutMs = 4000) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error('timed out waiting for condition');
}

test('extension runs configured checker and publishes cross-file diagnostics', async () => {
  const workspace = path.join(__dirname, '..');
  const file = path.join(workspace, 'main.rua');
  const doc = {
    uri: MockUri.file(file),
    languageId: 'rua',
    version: 1,
    isClosed: false,
    fsPath: file,
  };
  const { mock, listeners, collectionData, logLines, statusBar, notifications } =
    createMockVscode({
      workspace,
      activeEditor: { document: doc },
      config: { command: process.execPath, args: [FIXTURE, 'bad', '{file}'] },
    });

  const originalLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === 'vscode') return mock;
    return originalLoad.apply(this, arguments);
  };
  let extensionPath = require.resolve('../extension.js');
  delete require.cache[extensionPath];

  try {
    const extension = require('../extension.js');
    const context = { subscriptions: [] };
    extension.activate(context);
    await waitFor(() => collectionData.has(doc.uri.toString()));

    const diags = collectionData.get(doc.uri.toString());
    assert.equal(diags.length, 1);
    assert.equal(diags[0].source, 'rua');
    assert.equal(diags[0].severity, 0); // Error
    assert.equal(diags[0].message, 'type mismatch\n提示: expected int');
    assert.equal(diags[0].range.start.line, 1); // 1-based 2 -> 0-based 1
    assert.equal(diags[0].range.start.character, 2); // 1-based 3 -> 0-based 2
    assert.equal(diags[0].range.end.character, 7);
    assert.match(statusBar.text, /\$\(error\) Rua/);
    assert.ok(statusBar.tooltip.includes('1 个错误'));
    assert.ok(logLines.some((l) => l.includes('fake-checker.js')));
    assert.equal(notifications.length, 0);

    // 保存事件会带 force 重跑，结果仍应更新到同一诊断集合。
    listeners.get('save')(doc);
    await waitFor(() => (collectionData.get(doc.uri.toString()) || []).length === 1);
    assert.equal(notifications.length, 0);

    for (const disposable of context.subscriptions) {
      if (disposable && typeof disposable.dispose === 'function') disposable.dispose();
    }
  } finally {
    Module._load = originalLoad;
  }
});

test('extension surfaces invalid protocol output as a visible error', async () => {
  const workspace = path.join(__dirname, '..');
  const file = path.join(workspace, 'main.rua');
  const doc = {
    uri: MockUri.file(file),
    languageId: 'rua',
    version: 1,
    isClosed: false,
    fsPath: file,
  };
  const { mock, collectionData, notifications } = createMockVscode({
    workspace,
    activeEditor: { document: doc },
    config: { command: process.execPath, args: [FIXTURE, 'garbage'] },
  });

  const originalLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === 'vscode') return mock;
    return originalLoad.apply(this, arguments);
  };
  const extensionPath = require.resolve('../extension.js');
  delete require.cache[extensionPath];

  try {
    const extension = require('../extension.js');
    const context = { subscriptions: [] };
    extension.activate(context);
    await waitFor(() => collectionData.has(doc.uri.toString()));
    const diags = collectionData.get(doc.uri.toString());
    assert.equal(diags.length, 1);
    assert.match(diags[0].message, /不符合 Rua 诊断协议 v1/);
    assert.ok(notifications.some((n) => n.type === 'error' && /协议/.test(n.message)));
    for (const disposable of context.subscriptions) {
      if (disposable && typeof disposable.dispose === 'function') disposable.dispose();
    }
  } finally {
    Module._load = originalLoad;
  }
});