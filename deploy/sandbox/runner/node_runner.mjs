// Runs one Node snippet with `page`, `context` and `browser` (Playwright) in scope, top-level
// await, and the value of the last expression reported on fd 3.
import fs from 'node:fs';
import { createRequire } from 'node:module';
import { inspect } from 'node:util';
import * as acorn from 'acorn';
import { chromium } from 'playwright-core';

const require = createRequire('/opt/runner/');
const AsyncFunction = (async () => {}).constructor;

function compile(code) {
  const ast = acorn.parse(code, {
    ecmaVersion: 'latest', sourceType: 'script',
    allowAwaitOutsideFunction: true, allowReturnOutsideFunction: true, allowHashBang: true,
  });
  const last = ast.body.at(-1);
  if (last?.type === 'ExpressionStatement') {
    const text = code.slice(last.start, last.end).replace(/;\s*$/, '');
    code = `${code.slice(0, last.start)}return (${text}\n);`;
  }
  // A block, so user code may declare its own `page`, `browser` or `context`.
  return new AsyncFunction('browser', 'context', 'page', 'require', `{\n${code}\n}`);
}

function text(value) {
  if (value === undefined) return null;
  if (typeof value === 'string') return value;
  try { return JSON.stringify(value) ?? String(value); } catch { return inspect(value); }
}

function report(body, exitCode) {
  let rest = Buffer.from(JSON.stringify(body));
  while (rest.length) {
    try { rest = rest.subarray(fs.writeSync(3, rest)); } catch (error) {
      if (error.code !== 'EAGAIN') throw error;
    }
  }
  process.exit(exitCode);
}

try {
  const fn = compile(fs.readFileSync(process.argv[2], 'utf8'));
  const browser = await chromium.connectOverCDP('http://127.0.0.1:9222');
  const context = browser.contexts()[0];
  const page = context.pages()[0] ?? await context.newPage();
  report({ result: text(await fn(browser, context, page, require)) }, 0);
} catch (error) {
  console.error(error?.stack ?? String(error));
  report({ error: String(error?.message ?? error) }, 1);
}
