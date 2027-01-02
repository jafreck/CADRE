import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { Session, task } from "@cadre-dev/sdk";

const directory = process.argv[2];
if (!directory) throw new Error("Usage: node ledger.mjs DIRECTORY");
const files = { red: "Red apples\n", green: "Green pears\n" };
using db = new DatabaseSync(join(directory, "ledger.db"));
db.exec("CREATE TABLE IF NOT EXISTS exports (name TEXT PRIMARY KEY, body TEXT NOT NULL, done INTEGER DEFAULT 0)");
const begin = db.prepare("INSERT INTO exports(name, body) VALUES (?, ?) ON CONFLICT(name) DO NOTHING");
const finish = db.prepare("UPDATE exports SET done = 1 WHERE name = ?");

const remaining = [];
for (const [name, body] of Object.entries(files)) {
  const path = join(directory, `${name}.txt`);
  const row = db.prepare("SELECT body, done FROM exports WHERE name = ?").get(name);
  if (row && row.body !== body) throw new Error(`Changed intent for ${name}`);
  if (existsSync(path)) {
    if (!row || readFileSync(path, "utf8") !== body) throw new Error(`Unexpected file: ${path}`);
    if (!row.done) finish.run(name); // The write succeeded before the hook could record it.
    continue;
  }
  if (row?.done) throw new Error(`Missing export: ${path}`);
  remaining.push(task(name, () => writeFileSync(path, body, { flag: "wx" })));
}

if (remaining.length) {
  await using session = await Session.open({
    onBeforeAttempt(event) { begin.run(event.task, files[event.task]); },
    onAttemptCompleted(event) { finish.run(event.task); },
  });
  const run = await session.start(remaining);
  await run.result;
}
console.log(`Exported ${remaining.length} files`);
