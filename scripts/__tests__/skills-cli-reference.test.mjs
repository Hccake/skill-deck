import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

test("the installed skills CLI matches Skill Deck's exact reference version", async () => {
  const root = new URL("../../", import.meta.url);
  const readJson = async (path) => JSON.parse(await readFile(new URL(path, root), "utf8"));
  const { devDependencies } = await readJson("package.json");
  const installed = await readJson("node_modules/skills/package.json");
  assert.equal(devDependencies.skills, installed.version);
});
