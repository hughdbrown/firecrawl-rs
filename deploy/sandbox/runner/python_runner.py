"""Runs one Python snippet with Playwright's async `page`, `context` and `browser` in scope,
top-level await, and the value of the last expression reported on fd 3."""

import ast
import asyncio
import inspect
import json
import os
import sys
import traceback

from playwright.async_api import async_playwright


def text(value):
    if value is None or isinstance(value, str):
        return value
    try:
        return json.dumps(value)
    except (TypeError, ValueError):
        return repr(value)


async def evaluate(code, scope):
    tree = ast.parse(code, "<code>", "exec")
    last = tree.body.pop() if tree.body and isinstance(tree.body[-1], ast.Expr) else None
    flags = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
    body = eval(compile(tree, "<code>", "exec", flags=flags), scope)
    if inspect.iscoroutine(body):
        await body
    if last is None:
        return None
    value = eval(compile(ast.Expression(last.value), "<code>", "eval", flags=flags), scope)
    return await value if inspect.iscoroutine(value) else value


async def main():
    with open(sys.argv[1], encoding="utf-8") as file:
        code = file.read()
    playwright = await async_playwright().start()
    browser = await playwright.chromium.connect_over_cdp("http://127.0.0.1:9222")
    context = browser.contexts[0]
    page = context.pages[0] if context.pages else await context.new_page()
    scope = {"__name__": "__main__", "page": page, "context": context, "browser": browser}
    return await evaluate(code, scope)


def report(body, exit_code):
    sys.stdout.flush()
    sys.stderr.flush()
    rest = json.dumps(body).encode()
    while rest:
        rest = rest[os.write(3, rest):]
    os._exit(exit_code)


try:
    report({"result": text(asyncio.run(main()))}, 0)
except BaseException as error:  # noqa: BLE001 - SystemExit and KeyboardInterrupt too
    if isinstance(error, SystemExit):
        report({"result": None}, error.code if isinstance(error.code, int) else int(bool(error.code)))
    traceback.print_exc()
    report({"error": f"{type(error).__name__}: {error}"}, 1)
