'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');

const {
  expandTemplate,
  formatDiagnosticMessage,
  parseCheckerOutput,
  resolveWorkingDirectory,
  runChecker,
} = require('../lib/tooling');

const FIXTURE = path.join(__dirname, 'fixtures', 'fake-checker.js');

test('expandTemplate replaces workspace and file placeholders', () => {
  const ctx = { workspaceFolder: 'D:\\game', file: 'D:\\game\\main.rua' };
  assert.equal(
    expandTemplate('${workspaceFolder}\\tools\\check.exe --file {file} ${file}', ctx),
    'D:\\game\\tools\\check.exe --file D:\\game\\main.rua D:\\game\\main.rua'
  );
  assert.equal(expandTemplate('--unknown=${other}', ctx), '--unknown=${other}');
});

test('resolveWorkingDirectory expands and resolves relative paths', () => {
  const ctx = { workspaceFolder: 'D:\\game', file: 'D:\\game\\src\\main.rua' };
  assert.equal(resolveWorkingDirectory('${workspaceFolder}', ctx), path.resolve('D:\\game'));
  assert.equal(resolveWorkingDirectory('tools', ctx), path.resolve('D:\\game', 'tools'));
  assert.equal(resolveWorkingDirectory('', ctx), path.resolve('D:\\game'));
  const noWorkspace = { workspaceFolder: 'D:\\game\\src', fileDir: 'D:\\game\\src', file: 'D:\\game\\src\\main.rua' };
  assert.equal(
    resolveWorkingDirectory('${workspaceFolder}/check', noWorkspace),
    path.resolve('D:\\game\\src', 'check')
  );
});

test('parseCheckerOutput normalizes valid v1 diagnostics', () => {
  const parsed = parseCheckerOutput(
    JSON.stringify({
      protocolVersion: 1,
      tool: 'rua',
      version: '0.4.0',
      ok: false,
      errors: 1,
      warnings: 1,
      modules: 2,
      cycles: 0,
      diagnostics: [
        {
          path: 'C:\\game\\main.rua',
          line: 4,
          col: 18,
          endLine: 4,
          endCol: 23,
          severity: 'error',
          message: 'local variable type mismatch',
          notes: ['expected int'],
          phase: 'check',
        },
        {
          path: 'C:\\game\\main.rua',
          line: 8,
          col: 5,
          severity: 'warning',
          message: 'unused thing',
        },
      ],
    })
  );
  assert.equal(parsed.ok, false);
  assert.equal(parsed.diagnostics.length, 2);
  assert.equal(parsed.errors, 1);
  assert.equal(parsed.warnings, 1);
  assert.deepEqual(parsed.diagnostics[1], {
    path: 'C:\\game\\main.rua',
    line: 8,
    col: 5,
    endLine: 8,
    endCol: 6,
    severity: 'warning',
    message: 'unused thing',
    notes: [],
    phase: 'check',
  });
});

test('parseCheckerOutput accepts UTF-8 BOM and rejects incompatible output', () => {
  assert.equal(
    parseCheckerOutput('\uFEFF{"protocolVersion":1,"ok":true,"diagnostics":[]}').ok,
    true
  );
  assert.throws(() => parseCheckerOutput(''), /标准输出为空/);
  assert.throws(() => parseCheckerOutput('not json'), /不是合法 JSON/);
  assert.throws(
    () => parseCheckerOutput('{"ok":true,"diagnostics":[]}'),
    /缺少 protocolVersion/
  );
  assert.throws(
    () => parseCheckerOutput('{"protocolVersion":2,"ok":true,"diagnostics":[]}'),
    /不兼容的 Rua 检查协议版本/
  );
  assert.throws(
    () =>
      parseCheckerOutput(
        '{"protocolVersion":1,"ok":true,"diagnostics":[{"path":"a.rua","line":1,"col":1,"message":"x","severity":"fatal"}]}'
      ),
    /severity 必须是 error \/ warning \/ note/
  );
  assert.throws(
    () =>
      parseCheckerOutput(
        '{"protocolVersion":1,"ok":true,"diagnostics":[{"path":"a.rua","line":3,"col":5,"endLine":2,"endCol":1,"message":"x","severity":"error"}]}'
      ),
    /结束位置早于开始位置/
  );
});

test('formatDiagnosticMessage appends notes as hint lines', () => {
  assert.equal(formatDiagnosticMessage({ message: 'bad', notes: [] }), 'bad');
  assert.equal(
    formatDiagnosticMessage({ message: 'bad', notes: ['fix it', 'see docs'] }),
    'bad\n提示: fix it\n提示: see docs'
  );
});

test('runChecker parses successful process output', async () => {
  const result = await runChecker({
    command: process.execPath,
    args: [FIXTURE, 'bad', 'C:\\game\\main.rua'],
    cwd: __dirname,
    timeoutMs: 5000,
  });
  assert.equal(result.code, 1);
  assert.equal(result.timedOut, false);
  assert.match(result.stderr, /fake checker log line/);
  const parsed = parseCheckerOutput(result.stdout);
  assert.equal(parsed.diagnostics[0].message, 'type mismatch');
  assert.equal(parsed.diagnostics[0].notes[0], 'expected int');
});

test('runChecker rejects garbage stdout at protocol layer', async () => {
  const result = await runChecker({
    command: process.execPath,
    args: [FIXTURE, 'garbage'],
    cwd: __dirname,
    timeoutMs: 5000,
  });
  assert.equal(result.code, 0);
  assert.throws(() => parseCheckerOutput(result.stdout), /不是合法 JSON/);
});

test('runChecker kills timed-out checker', async () => {
  const started = Date.now();
  const result = await runChecker({
    command: process.execPath,
    args: [FIXTURE, 'sleep'],
    cwd: __dirname,
    timeoutMs: 150,
  });
  assert.equal(result.timedOut, true);
  assert.ok(Date.now() - started < 4000);
});

test('runChecker supports AbortSignal', async () => {
  const controller = new AbortController();
  setTimeout(() => controller.abort(), 50);
  await assert.rejects(
    runChecker(
      {
        command: process.execPath,
        args: [FIXTURE, 'sleep'],
        cwd: __dirname,
        timeoutMs: 5000,
      },
      { signal: controller.signal }
    ),
    (err) => err.name === 'AbortError'
  );
});

test('runChecker enforces stdout size limit', async () => {
  await assert.rejects(
    runChecker({
      command: process.execPath,
      args: [FIXTURE, 'huge'],
      cwd: __dirname,
      timeoutMs: 5000,
      maxOutputBytes: 1000,
    }),
    /超过 1000 字节上限/
  );
});

test('runChecker rejects missing executable with ENOENT', async () => {
  await assert.rejects(
    runChecker({
      command: path.join(__dirname, 'does-not-exist-xyz.exe'),
      args: [],
      cwd: __dirname,
      timeoutMs: 1000,
    }),
    (err) => err.code === 'ENOENT'
  );
});