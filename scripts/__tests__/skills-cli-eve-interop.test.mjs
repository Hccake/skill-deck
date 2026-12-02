import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { access, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import test from "node:test";

const repoRoot = fileURLToPath(new URL("../..", import.meta.url));
const skillsBinary = join(
  repoRoot,
  "node_modules",
  "skills",
  "bin",
  "cli.mjs",
);
const skillName = "interop-skill";

function run(command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: options.cwd,
    encoding: "utf8",
    env: options.env ?? process.env,
    timeout: 30_000,
  });

  assert.equal(
    result.status,
    0,
    [
      `${command} ${args.join(" ")} failed with status ${result.status}`,
      result.stdout,
      result.stderr,
    ].filter(Boolean).join("\n"),
  );

  return result;
}

async function pathExists(path) {
  try {
    await access(path);
    return true;
  } catch {
    return false;
  }
}

async function writeJson(path, value) {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, `${JSON.stringify(value, null, 2)}\n`, "utf8");
}

async function writeSkill(sourceRoot, body) {
  const skillRoot = join(sourceRoot, skillName);
  await mkdir(skillRoot, { recursive: true });
  await writeFile(
    join(skillRoot, "SKILL.md"),
    `---\nname: ${skillName}\ndescription: CLI interoperability fixture\n---\n\n${body}\n`,
    "utf8",
  );
  await writeFile(join(skillRoot, "payload.txt"), `${body}\n`, "utf8");
}

async function createFixture(t) {
  const root = await mkdtemp(join(tmpdir(), "skill-deck-skills-cli-"));
  const home = join(root, "home");
  const project = join(root, "project");
  const source = join(root, "source");

  t.after(async () => {
    await rm(root, { recursive: true, force: true });
  });

  await mkdir(join(project, "agent"), { recursive: true });
  await mkdir(home, { recursive: true });
  await writeJson(join(project, "package.json"), {
    private: true,
    dependencies: { eve: "0.0.0" },
  });
  await writeSkill(source, "version one");

  return { root, home, project, source };
}

function cliEnvironment(home, inherited = process.env) {
  const essentials = new Set([
    "PATH", "PATHEXT", "SYSTEMROOT", "COMSPEC", "WINDIR", "TMPDIR", "TEMP", "TMP",
    "LANG", "LC_ALL", "TZ",
  ]);
  return {
    ...Object.fromEntries(Object.entries(inherited).filter(([name]) => essentials.has(name.toUpperCase()))),
    HOME: home,
    USERPROFILE: home,
    XDG_CONFIG_HOME: join(home, ".config"),
    XDG_DATA_HOME: join(home, ".local", "share"),
    XDG_STATE_HOME: join(home, ".local", "state"),
    XDG_CACHE_HOME: join(home, ".cache"),
    APPDATA: join(home, "AppData", "Roaming"),
    LOCALAPPDATA: join(home, "AppData", "Local"),
    CODEX_HOME: join(home, ".codex"),
    CLAUDE_CONFIG_DIR: join(home, ".claude"),
    GIT_CONFIG_GLOBAL: join(home, ".gitconfig"),
    GIT_CONFIG_NOSYSTEM: "1",
    DISABLE_TELEMETRY: "1",
    DO_NOT_TRACK: "1",
    FORCE_COLOR: "0",
    NO_COLOR: "1",
  };
}

test("CLI subprocesses cannot inherit developer Agent paths or credentials", async (t) => {
  const fixture = await createFixture(t);
  const env = cliEnvironment(fixture.home, {
    ...process.env,
    CODEX_HOME: join(fixture.root, "outside"),
    CLAUDE_CONFIG_DIR: join(fixture.root, "outside"),
    XDG_CONFIG_HOME: join(fixture.root, "outside"),
    GITHUB_TOKEN: "test-token",
    NODE_OPTIONS: "--trace-warnings",
    AI_AGENT: "codex",
  });
  const result = run(process.execPath, ["-e", "console.log(JSON.stringify(process.env))"], { env });
  const child = JSON.parse(result.stdout);
  assert.equal(child.CODEX_HOME, join(fixture.home, ".codex"));
  assert.equal(child.CLAUDE_CONFIG_DIR, join(fixture.home, ".claude"));
  assert.equal(child.XDG_CONFIG_HOME, join(fixture.home, ".config"));
  assert.equal(child.GITHUB_TOKEN, undefined);
  assert.equal(child.NODE_OPTIONS, undefined);
  assert.equal(child.AI_AGENT, undefined);
});

function runSkills(fixture, args) {
  return run(process.execPath, [skillsBinary, ...args], {
    cwd: fixture.project,
    env: cliEnvironment(fixture.home),
  });
}

function installFrom(fixture, source, { agents = ["eve"], subagents = [] } = {}) {
  const args = [
    "add",
    source,
    "--skill",
    skillName,
    "--agent",
    ...agents,
  ];
  if (subagents.length > 0) {
    args.push("--subagent", ...subagents);
  }
  args.push("--copy", "--yes");
  runSkills(fixture, args);
}

async function readProjectLock(project) {
  return JSON.parse(await readFile(join(project, "skills-lock.json"), "utf8"));
}

function eveSkillPath(project, subagent) {
  return subagent
    ? join(project, "agent", "subagents", subagent, "skills", skillName)
    : join(project, "agent", "skills", skillName);
}

test("uses the pinned Vercel Skills CLI", () => {
  const result = run(process.execPath, [skillsBinary, "--version"], {
    cwd: repoRoot,
    env: cliEnvironment(join(repoRoot, ".tmp-skills-cli-home")),
  });

  assert.equal(result.stdout.trim(), "1.10.0");
});

test("defaults to a private copy for one explicit Agent without creating a canonical installation", async (t) => {
  const fixture = await createFixture(t);
  runSkills(fixture, [
    "add", fixture.source, "--skill", skillName, "--agent", "claude-code", "--yes",
  ]);

  assert.equal(
    await pathExists(join(fixture.project, ".claude", "skills", skillName, "SKILL.md")),
    true,
  );
  assert.equal(await pathExists(join(fixture.project, ".agents", "skills", skillName)), false);
  assert.ok((await readProjectLock(fixture.project)).skills[skillName]);
});

test("CLI preserves old global sources and converts their records when saving", async (t) => {
  const fixture = await createFixture(t);
  const lockPath = join(fixture.home, ".local", "state", "skills", ".skill-lock.json");
  await mkdir(join(fixture.home, ".claude"), { recursive: true });
  for (const version of [1, 2]) {
    await writeJson(lockPath, {
      version,
      futureRoot: { keep: true },
      skills: {
        missing: { source: "owner/repo", sourceType: "github", contentHash: "obsolete", future: true },
        invalid: { source: "owner/repo", sourceType: "github", skillFolderHash: 42 },
        known: { source: "owner/repo", sourceType: "github", skillFolderHash: "tree", installMode: "copy" },
      },
    });
    runSkills(fixture, ["add", fixture.source, "--skill", skillName, "--agent", "claude-code", "--global", "--copy", "--yes"]);
    const lock = JSON.parse(await readFile(lockPath, "utf8"));
    assert.equal(lock.version, 3);
    assert.deepEqual(lock.skills.missing, { source: "owner/repo", sourceType: "github", skillFolderHash: "", future: true });
    assert.equal(lock.skills.invalid.skillFolderHash, "");
    assert.equal(lock.skills.known.skillFolderHash, "tree");
    assert.equal(lock.skills.known.installMode, "copy");
    assert.deepEqual(lock.futureRoot, { keep: true });
    assert.ok(lock.skills[skillName]);
  }
});

test("copies into two private-only Agent directories without creating a canonical installation", async (t) => {
  const fixture = await createFixture(t);
  installFrom(fixture, fixture.source, { agents: ["codebuddy", "minimax-code"] });

  for (const agentRoot of [".codebuddy", ".minimax"]) {
    assert.equal(
      await pathExists(join(fixture.project, agentRoot, "skills", skillName, "SKILL.md")),
      true,
    );
  }
  assert.equal(await pathExists(join(fixture.project, ".agents", "skills", skillName)), false);
  assert.ok((await readProjectLock(fixture.project)).skills[skillName]);
});

test("installs Eve root placement using the current CLI format", async (t) => {
  const fixture = await createFixture(t);

  installFrom(fixture, fixture.source, { subagents: ["root"] });

  const lock = await readProjectLock(fixture.project);
  assert.equal(await pathExists(join(eveSkillPath(fixture.project), "SKILL.md")), true);
  assert.equal("subagents" in lock.skills[skillName], false);
  const markdown = await readFile(join(eveSkillPath(fixture.project), "SKILL.md"), "utf8");
  assert.match(markdown, /^name: interop-skill$/m);
  assert.match(markdown, /^description:/m);
});

test("records and installs a named Eve subagent", async (t) => {
  const fixture = await createFixture(t);

  installFrom(fixture, fixture.source, { subagents: ["builder"] });

  const lock = await readProjectLock(fixture.project);
  assert.deepEqual(lock.skills[skillName].subagents, ["builder"]);
  assert.equal(
    await pathExists(join(eveSkillPath(fixture.project, "builder"), "SKILL.md")),
    true,
  );
  assert.equal(await pathExists(eveSkillPath(fixture.project)), false);
});

test("preserves multiple Eve targets in CLI order", async (t) => {
  const fixture = await createFixture(t);

  installFrom(fixture, fixture.source, {
    subagents: ["root", "builder", "reviewer"],
  });

  const lock = await readProjectLock(fixture.project);
  assert.deepEqual(lock.skills[skillName].subagents, ["", "builder", "reviewer"]);
  for (const target of [undefined, "builder", "reviewer"]) {
    assert.equal(
      await pathExists(join(eveSkillPath(fixture.project, target), "SKILL.md")),
      true,
    );
  }
});

test("does not create Eve placement when Eve is not targeted", async (t) => {
  const fixture = await createFixture(t);

  installFrom(fixture, fixture.source, { agents: ["claude-code"] });

  const lock = await readProjectLock(fixture.project);
  assert.equal("subagents" in lock.skills[skillName], false);
  assert.equal(
    await pathExists(join(fixture.project, ".claude", "skills", skillName, "SKILL.md")),
    true,
  );
  assert.equal(await pathExists(eveSkillPath(fixture.project)), false);
});

test("replays Eve placement when updating from an offline Git source", async (t) => {
  const fixture = await createFixture(t);
  const gitSource = join(fixture.root, "source-repository.git");
  await writeSkill(gitSource, "version one");
  await writeFile(join(gitSource, ".gitattributes"), "* -text\n", "utf8");
  const git = (args) => run("git", args, { cwd: gitSource, env: cliEnvironment(fixture.home) });
  git(["init"]);
  git(["config", "user.email", "skill-deck@example.invalid"]);
  git(["config", "user.name", "Skill Deck Test"]);
  git(["add", "."]);
  git(["commit", "-m", "fixture: version one"]);

  installFrom(fixture, pathToFileURL(gitSource).href, {
    subagents: ["root", "builder"],
  });

  await writeSkill(gitSource, "version two");
  git(["add", "."]);
  git(["commit", "-m", "fixture: version two"]);
  runSkills(fixture, ["update", "--project", "--yes"]);

  const lock = await readProjectLock(fixture.project);
  assert.deepEqual(lock.skills[skillName].subagents, ["", "builder"]);
  for (const target of [undefined, "builder"]) {
    assert.equal(
      await readFile(join(eveSkillPath(fixture.project, target), "payload.txt"), "utf8"),
      "version two\n",
    );
  }
});
