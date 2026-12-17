'use strict';

const DEFAULT_ARGS = Object.freeze(['check', '{file}', '--message-format=json']);
const PROTOCOL_VERSION = 1;
const DEFAULT_MAX_OUTPUT_BYTES = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT_MS = 15000;

/**
 * 把配置模板里的占位符替换成实际路径。
 * 支持：${workspaceFolder}、${file}、{file}（{file} 是给 CLI 参数用的简写）。
 */
function expandTemplate(template, ctx) {
  const values = {
    workspaceFolder: ctx.workspaceFolder || ctx.fileDir || '',
    file: ctx.file || '',
  };
  return String(template ?? '').replace(
    /\$\{workspaceFolder\}|\$\{file\}|\{file\}/g,
    (token) => {
      if (token === '${workspaceFolder}') return values.workspaceFolder;
      return values.file;
    }
  );
}

/**
 * 计算 cwd：展开占位符后，相对路径按 workspaceFolder（没有则用文件目录）解析。
 */
function resolveWorkingDirectory(rawValue, ctx, pathModule) {
  const path = pathModule || require('path');
  const base = ctx.workspaceFolder || ctx.fileDir || process.cwd();
  const expanded = expandTemplate(rawValue ?? '${workspaceFolder}', ctx).trim();
  if (!expanded) return base;
  return path.isAbsolute(expanded) ? path.normalize(expanded) : path.resolve(base, expanded);
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function protocolError(message) {
  const err = new Error(message);
  err.name = 'ProtocolError';
  return err;
}

function requirePositiveInteger(value, field, index) {
  if (!Number.isInteger(value) || value < 1) {
    throw protocolError(
      `第 ${index + 1} 条诊断的字段 \`${field}\` 必须是 >= 1 的整数，实际是 ${JSON.stringify(value)}`
    );
  }
  return value;
}

/**
 * 解析并校验 `rua check --message-format=json` 协议 v1 的输出。
 * 任何协议不兼容都会抛出 ProtocolError，方便编辑器明确提示而不是悄悄吞掉诊断。
 */
function parseCheckerOutput(stdout, options = {}) {
  let text = String(stdout ?? '');
  if (text.charCodeAt(0) === 0xfeff) text = text.slice(1);
  text = text.trim();
  if (!text) {
    throw protocolError('检查器没有在 stdout 输出 JSON（标准输出为空）');
  }

  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (err) {
    throw protocolError(`检查器输出不是合法 JSON：${err.message}`);
  }
  if (!isPlainObject(parsed)) {
    throw protocolError('检查器输出必须是单个 JSON 对象');
  }
  if (typeof parsed.protocolVersion !== 'number') {
    throw protocolError('检查器输出缺少 protocolVersion（当前协议版本为 1）');
  }
  if (parsed.protocolVersion !== PROTOCOL_VERSION) {
    throw protocolError(
      `不兼容的 Rua 检查协议版本：期望 ${PROTOCOL_VERSION}，实际 ${parsed.protocolVersion}`
    );
  }
  if (typeof parsed.ok !== 'boolean') {
    throw protocolError('检查器输出缺少布尔字段 `ok`');
  }
  if (!Array.isArray(parsed.diagnostics)) {
    throw protocolError('检查器输出缺少数组字段 `diagnostics`');
  }

  const diagnostics = parsed.diagnostics.map((raw, index) => {
    if (!isPlainObject(raw)) {
      throw protocolError(`第 ${index + 1} 条诊断必须是对象`);
    }
    if (typeof raw.path !== 'string' || !raw.path.trim()) {
      throw protocolError(`第 ${index + 1} 条诊断缺少非空字符串字段 \`path\``);
    }
    const line = requirePositiveInteger(raw.line, 'line', index);
    const col = requirePositiveInteger(raw.col, 'col', index);
    const hasEndLine = raw.endLine !== undefined && raw.endLine !== null;
    const hasEndCol = raw.endCol !== undefined && raw.endCol !== null;
    const endLine = hasEndLine ? requirePositiveInteger(raw.endLine, 'endLine', index) : line;
    let endCol = hasEndCol ? requirePositiveInteger(raw.endCol, 'endCol', index) : col;
    if (endLine < line || (endLine === line && endCol < col)) {
      throw protocolError(`第 ${index + 1} 条诊断的结束位置早于开始位置`);
    }
    if (endLine === line && endCol === col) {
      // 零宽诊断在编辑器里几乎看不见下划线，至少覆盖一个字符。
      endCol += 1;
    }
    if (typeof raw.message !== 'string') {
      throw protocolError(`第 ${index + 1} 条诊断缺少字符串字段 \`message\``);
    }
    const severity = raw.severity;
    if (severity !== 'error' && severity !== 'warning' && severity !== 'note') {
      throw protocolError(
        `第 ${index + 1} 条诊断的 severity 必须是 error / warning / note，实际是 ${JSON.stringify(severity)}`
      );
    }
    const notes = raw.notes === undefined ? [] : raw.notes;
    if (!Array.isArray(notes) || notes.some((n) => typeof n !== 'string')) {
      throw protocolError(`第 ${index + 1} 条诊断的 \`notes\` 必须是字符串数组`);
    }
    const phase = raw.phase === undefined ? 'check' : raw.phase;
    if (typeof phase !== 'string') {
      throw protocolError(`第 ${index + 1} 条诊断的 \`phase\` 必须是字符串`);
    }
    return {
      path: raw.path,
      line,
      col,
      endLine,
      endCol,
      severity,
      message: raw.message,
      notes: notes.slice(),
      phase,
    };
  });

  const errors = diagnostics.filter((d) => d.severity === 'error').length;
  const warnings = diagnostics.filter((d) => d.severity === 'warning').length;
  return {
    protocolVersion: parsed.protocolVersion,
    tool: typeof parsed.tool === 'string' ? parsed.tool : undefined,
    version: typeof parsed.version === 'string' ? parsed.version : undefined,
    ok: parsed.ok,
    errors: diagnostics.length ? errors : (Number.isInteger(parsed.errors) ? parsed.errors : 0),
    warnings: diagnostics.length ? warnings : (Number.isInteger(parsed.warnings) ? parsed.warnings : 0),
    modules: Number.isInteger(parsed.modules) ? parsed.modules : undefined,
    cycles: Number.isInteger(parsed.cycles) ? parsed.cycles : undefined,
    diagnostics,
  };
}

/**
 * 运行检查器进程。不经过 shell，超时 / 超量输出 / AbortSignal 都会终止进程。
 * 返回 { code, signal, stdout, stderr, timedOut }；启动失败时 reject（例如 ENOENT）。
 */
function runChecker(options, deps = {}) {
  const { spawnImpl = require('child_process').spawn } = deps;
  const {
    command,
    args = [],
    cwd,
    timeoutMs = DEFAULT_TIMEOUT_MS,
    maxOutputBytes = DEFAULT_MAX_OUTPUT_BYTES,
  } = options;
  // AbortSignal 是运行控制参数（测试可注入），也允许直接放在 options.signal 里。
  const signal = deps.signal || options.signal;
  if (!command || typeof command !== 'string') {
    return Promise.reject(new Error('检查器命令为空'));
  }

  return new Promise((resolve, reject) => {
    let child;
    try {
      child = spawnImpl(command, args, {
        cwd,
        shell: false,
        windowsHide: true,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
    } catch (err) {
      reject(err);
      return;
    }

    const stdoutChunks = [];
    const stderrChunks = [];
    let stdoutBytes = 0;
    let stderrBytes = 0;
    let settled = false;
    let timedOut = false;
    let outputLimitExceeded = false;
    let aborted = false;
    let killTimer = null;
    let timeoutTimer = null;

    const cleanup = () => {
      if (timeoutTimer) clearTimeout(timeoutTimer);
      if (killTimer) clearTimeout(killTimer);
      if (signal) signal.removeEventListener('abort', onAbort);
    };
    const terminate = () => {
      try {
        child.kill();
      } catch {
        // 进程可能已经退出。
      }
      if (!killTimer) {
        killTimer = setTimeout(() => {
          if (!settled) {
            settled = true;
            cleanup();
            if (aborted) {
              const err = new Error('检查已取消');
              err.name = 'AbortError';
              reject(err);
            } else {
              reject(new Error('检查器没有在终止后退出'));
            }
          }
        }, 1000);
      }
    };
    const onAbort = () => {
      if (settled) return;
      aborted = true;
      terminate();
    };

    const collect = (chunks, chunk, which) => {
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk));
      if (which === 'stdout') {
        stdoutBytes += buf.length;
        if (stdoutBytes > maxOutputBytes) {
          outputLimitExceeded = true;
          terminate();
          return;
        }
      } else {
        stderrBytes += buf.length;
        if (stderrBytes > maxOutputBytes) {
          // 只保留前 maxOutputBytes，stderr 超量不应阻止拿到诊断。
          const room = Math.max(0, maxOutputBytes - (stderrBytes - buf.length));
          if (room > 0) chunks.push(buf.subarray(0, room));
          return;
        }
      }
      chunks.push(buf);
    };

    if (child.stdout) {
      child.stdout.on('data', (chunk) => collect(stdoutChunks, chunk, 'stdout'));
    }
    if (child.stderr) {
      child.stderr.on('data', (chunk) => collect(stderrChunks, chunk, 'stderr'));
    }

    child.once('error', (err) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
    });

    child.once('close', (code, closeSignal) => {
      if (settled) return;
      settled = true;
      cleanup();
      if (aborted) {
        const err = new Error('检查已取消');
        err.name = 'AbortError';
        reject(err);
        return;
      }
      if (outputLimitExceeded) {
        reject(new Error(`检查器输出超过 ${maxOutputBytes} 字节上限`));
        return;
      }
      resolve({
        code,
        signal: closeSignal,
        stdout: Buffer.concat(stdoutChunks).toString('utf8'),
        stderr: Buffer.concat(stderrChunks).toString('utf8'),
        timedOut,
      });
    });

    if (timeoutMs > 0) {
      timeoutTimer = setTimeout(() => {
        if (settled) return;
        timedOut = true;
        terminate();
      }, timeoutMs);
    }
    if (signal) {
      if (signal.aborted) {
        onAbort();
      } else {
        signal.addEventListener('abort', onAbort, { once: true });
      }
    }
  });
}

function mapSeverity(severity) {
  switch (severity) {
    case 'error':
      return 'error';
    case 'warning':
      return 'warning';
    default:
      return 'information';
  }
}

function formatDiagnosticMessage(diagnostic) {
  const notes = Array.isArray(diagnostic.notes) ? diagnostic.notes : [];
  if (!notes.length) return diagnostic.message;
  return [diagnostic.message, ...notes.map((note) => `提示: ${note}`)].join('\n');
}

module.exports = {
  DEFAULT_ARGS,
  DEFAULT_MAX_OUTPUT_BYTES,
  DEFAULT_TIMEOUT_MS,
  PROTOCOL_VERSION,
  expandTemplate,
  formatDiagnosticMessage,
  mapSeverity,
  parseCheckerOutput,
  resolveWorkingDirectory,
  runChecker,
};