import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import { runFocused } from "../test-focused.mjs";

const file = "src/a directory/example.test.ts";

function fixture(t) {
  const root = mkdtempSync(path.join(os.tmpdir(), "focused test "));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
  writeFileSync(path.join(root, file), "");
  const suite = {
    name: path.join(root, file), status: "passed",
    assertionResults: [{ status: "passed" }, { status: "skipped" }],
  };
  const report = {
    success: true, numPassedTests: 1, numFailedTests: 0, numPendingTests: 1, numTodoTests: 0,
    testResults: [suite],
  };
  function run(data = report, result = { status: 0 }, args = [file]) {
    return runFocused(args, root, (command, argv, options) => {
      assert.equal(command, process.execPath);
      assert.equal(options.cwd, root);
      assert.ok(argv.includes(suite.name));
      const output = argv.find(arg => arg.startsWith("--outputFile=")).slice("--outputFile=".length);
      if (data !== null) writeFileSync(output, typeof data === "string" ? data : JSON.stringify(data));
      return result;
    });
  }
  return { root, suite, report, run };
}

test("only accepts one existing test file and an optional nonempty name filter", t => {
  const { root } = fixture(t);
  for (const args of [[], ["src/missing.test.ts"], ["src"], [file, file], [file, "-t", ""], [file, "-t", "["], [file, "--watch"]]) {
    const result = runFocused(args, root, () => assert.fail("invalid target started Vitest"));
    assert.notEqual(result.code, 0);
    assert.match(result.message, /未验证/);
  }
});

test("accepts a real match with skipped siblings and isolates each report", t => {
  const { run } = fixture(t);
  const first = run();
  assert.equal(first.code, 0);
  assert.match(first.message, /通过 1.*跳过 1/);
  const second = run(null);
  assert.equal(second.code, 3);
  assert.match(second.message, /未验证/);
});

test("rejects a malformed, unrelated or ambiguous report", t => {
  const { run, suite, report } = fixture(t);
  for (const data of ["{", {}, { ...report, numPassedTests: "1" },
    { ...report, testResults: [{ ...suite, name: "other.test.ts" }] },
    { ...report, testResults: [suite, suite] }, { ...report, testResults: [] },
    { ...report, testResults: [{ ...suite, assertionResults: [] }] }]) {
    assert.equal(run(data).code, 3);
  }
});

test("zero executed tests cannot pass even when Vitest reports success", t => {
  const { run, report, suite } = fixture(t);
  suite.assertionResults = [{ status: "skipped" }];
  const result = run({ ...report, numPassedTests: 0 });
  assert.equal(result.code, 3);
  assert.match(result.message, /未验证.*跳过 1/);
});

test("preserves exit codes and reports only the first failure", t => {
  const { run, suite, report } = fixture(t);
  suite.status = "failed";
  suite.assertionResults = [{ status: "failed", failureMessages: ["first error\nstack", "second"] }];
  const data = { ...report, success: false, numPassedTests: 0, numPendingTests: 0, numFailedTests: 1 };
  const result = run(data, { status: 7 });
  assert.equal(result.code, 7);
  assert.match(result.message, /first error/);
  assert.doesNotMatch(result.message, /stack|second/);
  assert.equal(run(data).code, 1);
  assert.equal(run(null, { status: 9 }).code, 9);
});

test("a signal or spawn error overrides even a complete report", t => {
  const { run, report } = fixture(t);
  for (const result of [{ status: null, signal: "SIGTERM" }, { status: null, error: new Error("spawn") }]) {
    assert.notEqual(run(report, result).code, 0);
  }
});

test("real Vitest distinguishes a match, a missed filter and a failure in paths with spaces", t => {
  const root = mkdtempSync(path.resolve(".tmp-skill-deck-focused test "));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(path.join(root, "vitest.config.mjs"), "export default {};");
  const target = "with spaces.test.js";
  writeFileSync(path.join(root, target), `
    import { it, expect } from "vitest";
    it("first test", () => expect(1).toBe(1));
    it("second test", () => expect(1).toBe(2));
  `);
  for (const [name, code] of [["first test", 0], ["absent", 3], ["0", 3], ["second test", 1]]) {
    const result = runFocused([target, "-t", name], root);
    assert.equal(result.code, code, result.message);
  }
});
