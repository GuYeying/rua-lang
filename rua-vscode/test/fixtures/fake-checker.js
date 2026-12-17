'use strict';

// 供 tooling.test.js 调用的假检查器：模拟协议成功 / 有诊断 / 超时 / 非法输出 / 超大输出。
const mode = process.argv[2] || 'good';

process.stdout.on('error', () => {});
process.stderr.on('error', () => {});

function emit(obj) {
  process.stdout.write(`${JSON.stringify(obj)}\n`);
}

switch (mode) {
  case 'good': {
    emit({
      protocolVersion: 1,
      tool: 'fake',
      version: '0.1.0',
      ok: true,
      errors: 0,
      warnings: 0,
      modules: 1,
      cycles: 0,
      diagnostics: [],
    });
    process.exit(0);
    break;
  }
  case 'bad': {
    process.stderr.write('fake checker log line\n');
    emit({
      protocolVersion: 1,
      ok: false,
      errors: 1,
      warnings: 0,
      diagnostics: [
        {
          path: process.argv[3] || 'sample.rua',
          line: 2,
          col: 3,
          endLine: 2,
          endCol: 8,
          severity: 'error',
          message: 'type mismatch',
          notes: ['expected int'],
          phase: 'check',
        },
      ],
    });
    process.exit(1);
    break;
  }
  case 'sleep': {
    setTimeout(() => {
      emit({ protocolVersion: 1, ok: true, diagnostics: [] });
      process.exit(0);
    }, 5000);
    break;
  }
  case 'garbage': {
    process.stdout.write('not json at all\n');
    process.exit(0);
    break;
  }
  case 'huge': {
    process.stdout.write('x'.repeat(200000));
    process.exit(0);
    break;
  }
  default: {
    process.stderr.write(`unknown fake mode: ${mode}\n`);
    process.exit(2);
  }
}