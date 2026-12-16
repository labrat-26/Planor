// Node built-in test runner checks for `runNotes` in scripts/lib/workflow.mts.
// Run: node --test scripts/lib/workflow.test.mts
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { type TestContext } from "node:test";
import { desktopGuardWarning } from "./desktop_guard.mts";
import { runNotes } from "./workflow.mts";

/** A throwaway repository root with a docs folder; removed when the test ends. */
function tempRoot(t: TestContext, schema: string | null): string {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "planor-notes-test-"));
  fs.mkdirSync(path.join(root, "docs"), { recursive: true });
  if (schema !== null) {
    fs.writeFileSync(path.join(root, "docs", "DB_SCHEMA.sql"), schema, "utf8");
  }
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  return root;
}

const SCHEMA = [
  "CREATE TABLE IF NOT EXISTS notes (",
  "  id INTEGER PRIMARY KEY",
  ");",
  "CREATE TABLE IF NOT EXISTS incidents (",
  "  id INTEGER PRIMARY KEY",
  ");",
  "",
].join("\n");

test("notes check passes with the SQLite notes and incidents tables and no legacy tracker", (t) => {
  const root = tempRoot(t, SCHEMA);
  assert.equal(
    runNotes(root, "check"),
    "notes ok: Win+W reports use planor.db; no JSON tracker",
  );
});

test("notes check accepts the table statements regardless of case or spacing", (t) => {
  const root = tempRoot(
    t,
    "create table if not exists Notes (\n  id integer\n);\ncreate table if not exists INCIDENTS(\n  id integer\n);\n",
  );
  assert.match(runNotes(root, "check"), /^notes ok:/);
});

test("notes check rejects a legacy docs/notes.json tracker", (t) => {
  const root = tempRoot(t, SCHEMA);
  fs.writeFileSync(path.join(root, "docs", "notes.json"), '{"notes":[]}\n', "utf8");
  assert.throws(
    () => runNotes(root, "check"),
    (error: unknown) => {
      assert.ok(error instanceof Error);
      assert.match(error.message, /Legacy tracker docs\/notes\.json still exists/);
      assert.match(error.message, /planor\.db/);
      return true;
    },
  );
});

test("notes check rejects a legacy docs/NOTES_OPEN.md tracker", (t) => {
  const root = tempRoot(t, SCHEMA);
  fs.writeFileSync(path.join(root, "docs", "NOTES_OPEN.md"), "# Open notes\n", "utf8");
  assert.throws(
    () => runNotes(root, "check"),
    (error: unknown) => {
      assert.ok(error instanceof Error);
      assert.match(error.message, /Legacy tracker docs\/NOTES_OPEN\.md still exists/);
      return true;
    },
  );
});

test("notes check rejects a schema without the notes table", (t) => {
  const root = tempRoot(
    t,
    "CREATE TABLE IF NOT EXISTS incidents (\n  id INTEGER PRIMARY KEY\n);\n",
  );
  assert.throws(() => runNotes(root, "check"), /Missing SQLite notes table in docs\/DB_SCHEMA\.sql/);
});

test("notes check rejects a schema without the incidents table", (t) => {
  const root = tempRoot(
    t,
    "CREATE TABLE IF NOT EXISTS notes (\n  id INTEGER PRIMARY KEY\n);\n",
  );
  assert.throws(
    () => runNotes(root, "check"),
    /Missing SQLite incidents table in docs\/DB_SCHEMA\.sql/,
  );
});

test("notes check does not accept a table whose name only starts with notes", (t) => {
  const root = tempRoot(
    t,
    "CREATE TABLE IF NOT EXISTS notes_archive (\n  id INTEGER\n);\nCREATE TABLE IF NOT EXISTS incidents (\n  id INTEGER\n);\n",
  );
  assert.throws(() => runNotes(root, "check"), /Missing SQLite notes table/);
});

test("notes check reports a missing schema file", (t) => {
  const root = tempRoot(t, null);
  assert.throws(() => runNotes(root, "check"), /ENOENT/);
});

test("the retired tracker commands are refused before anything is read", (t) => {
  // No docs folder content is needed: the action is rejected first, even with a legacy file there.
  const root = tempRoot(t, null);
  for (const action of ["add", "close", "generate", ""]) {
    assert.throws(
      () => runNotes(root, action),
      /JSON note tracking is retired/,
      `action ${JSON.stringify(action)}`,
    );
  }
  fs.writeFileSync(path.join(root, "docs", "notes.json"), '{"notes":[]}\n', "utf8");
  assert.throws(() => runNotes(root, "add"), /JSON note tracking is retired/);
});

test("desktop guard warns about a non-ignored test that shows a real window", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "planor-guard-test-"));
  fs.mkdirSync(path.join(root, "src"), { recursive: true });
  fs.writeFileSync(
    path.join(root, "src", "sample.rs"),
    "#[test]\nfn safe_test() { assert_eq!(1, 1); }\n#[test]\nfn bad_test() { unsafe { ShowWindow(hwnd, SW_SHOW); } }\n",
    "utf8",
  );
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const warning = desktopGuardWarning(root);
  assert.ok(warning);
  assert.match(warning, /src\/sample\.rs:3 bad_test \(ShowWindow\)/);
});

test("desktop guard ignores pure tests, ignored tests and test-window helper internals", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "planor-guard-test-"));
  fs.mkdirSync(path.join(root, "src"), { recursive: true });
  fs.writeFileSync(
    path.join(root, "src", "win32.rs"),
    "#[test]\nfn pure_test() { assert_eq!(1, 1); }\n#[test]\n#[ignore]\nfn live_test() { unsafe { ShowWindow(hwnd, SW_SHOW); } }\n#[cfg(test)]\nmod test_windows {\n    fn helper() { unsafe { CreateWindowExW(0, c, t, 0, x, y, w, h, p, m, i, l); } }\n}\n",
    "utf8",
  );
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  assert.equal(desktopGuardWarning(root), null);
});
