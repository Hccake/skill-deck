import { spawnSync } from "node:child_process";
import { closeSync, mkdirSync, mkdtempSync, openSync, readFileSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const vitest = fileURLToPath(new URL("./vitest.mjs", import.meta.resolve("vitest/package.json")));

function checkReport(report, target) {
  const suite = report?.testResults?.[0];
  const { numPassedTests: passed, numFailedTests: failed, numPendingTests: skipped, numTodoTests: todo } = report ?? {};
  if (!Array.isArray(report?.testResults) || report.testResults.length !== 1 ||
      typeof suite?.name !== "string" || path.relative(target, suite.name) !== "" ||
      !Array.isArray(suite.assertionResults) || typeof report.success !== "boolean" ||
      ![passed, failed, skipped, todo].every(n => Number.isSafeInteger(n) && n >= 0)) {
    return { code: 3, message: "未验证，报告无效或与目标文件不符" };
  }

  const stats = `通过 ${passed}，失败 ${failed}，跳过 ${skipped}，待办 ${todo}`;
  const assertions = suite.assertionResults;
  const failure = assertions.find(item => item?.status === "failed");
  if (!report.success || failed || failure || suite.status === "failed") {
    const reason = failure?.failureMessages?.[0] || suite.message || "请检查运行日志";
    return { code: 1, message: `${stats}。${String(reason).split(/\r?\n/, 1)[0].slice(0, 300)}` };
  }
  if (suite.status !== "passed" || !passed ||
      assertions.some(item => !["passed", "skipped", "todo"].includes(item?.status)) ||
      assertions.filter(item => item?.status === "passed").length !== passed ||
      assertions.length !== passed + skipped + todo) {
    return { code: 3, message: `未验证，${stats}` };
  }
  return { code: 0, message: stats };
}

export function runFocused(args, root, run = spawnSync) {
  const [file, flag, pattern] = args;
  if (!file || file.startsWith("-") || (args.length !== 1 &&
      (args.length !== 3 || flag !== "-t" || !pattern.trim()))) {
    return { code: 2, message: "未验证，请使用 pnpm test:focused <测试文件> [-t <名称正则>]" };
  }
  const target = path.resolve(root, file);
  if (!statSync(target, { throwIfNoEntry: false })?.isFile()) {
    return { code: 3, message: `未验证，找不到测试文件 ${file}` };
  }
  if (pattern) {
    try {
      new RegExp(pattern);
    } catch (error) {
      return { code: 2, message: `未验证，名称正则无效。${error.message}` };
    }
  }

  // 每次使用独立目录，避免并行任务或中断后遗留的报告影响判断。
  const logs = path.join(root, "logs");
  mkdirSync(logs, { recursive: true });
  const directory = mkdtempSync(path.join(logs, "focused-"));
  const report = path.join(directory, "result.json");
  const output = openSync(path.join(directory, "vitest.log"), "w");
  const start = Date.now();
  let child;
  try {
    child = run(process.execPath, [
      // Vitest 会把纯数字参数转成数值，导致筛选条件 0 被忽略。
      vitest, "run", target, ...(pattern ? [`--testNamePattern=(?:${pattern})`] : []),
      "--reporter=json", `--outputFile=${report}`,
    ], { cwd: root, stdio: ["ignore", output, output] });
  } finally {
    closeSync(output);
  }

  let result;
  if (child.error || child.signal || child.status === null) {
    result = { code: 1, message: `未验证，Vitest 未正常结束 ${child.error?.message ?? child.signal}` };
  } else {
    try {
      result = checkReport(JSON.parse(readFileSync(report, "utf8")), target);
    } catch {
      result = { code: 3, message: "未验证，报告缺失或无法解析" };
    }
  }
  const code = child.status || result.code;
  const message = child.status && !result.code ? `Vitest 异常退出（${child.status}）` : result.message;
  return { code, message: `${message}，耗时 ${Date.now() - start} ms。报告与日志见 ${directory}` };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const result = runFocused(process.argv.slice(2), process.cwd());
  console.log(result.message);
  process.exitCode = result.code;
}
