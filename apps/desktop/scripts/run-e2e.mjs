// Runs the UI suites of `npm run e2e` several at a time: `node scripts/run-e2e.mjs [suite …]`. Each suite has a browser of its own and its
// own fake backend, so they do not share anything but the dev server. JOBS sets how many run together (default 4). A failed suite's whole
// output is printed, every suite runs, and nothing is retried.
import { spawn } from "node:child_process";
import fs from "node:fs";
const root = new URL("../", import.meta.url);
const pkg = JSON.parse(fs.readFileSync(new URL("package.json", root), "utf8"));
const all = [...pkg.scripts.e2e.matchAll(/node e2e\/(\w+)\.mjs/g)].map((m) => m[1]);
const asked = process.argv.slice(2);
const unknown = asked.filter((s) => !all.includes(s));
if (unknown.length || all.length === 0) { console.error(`no such suite: ${unknown.join(", ")}`); process.exit(2); }
const queue = asked.length ? asked : all;
const total = queue.length;
const jobs = Math.max(1, Number(process.env.JOBS) || 4);
const failed = [];
const times = [];
const started = Date.now();
const run = (suite) => new Promise((done) => {
  const t = Date.now();
  let out = "";
  const p = spawn(process.execPath, [`e2e/${suite}.mjs`], { cwd: root, env: process.env });
  p.stdout.on("data", (d) => { out += d; });
  p.stderr.on("data", (d) => { out += d; });
  p.on("close", (code) => {
    const s = (Date.now() - t) / 1000;
    times.push([suite, s]);
    if (code !== 0) { failed.push(suite); console.log(`\n--- FAILED ${suite} (exit ${code})\n${out}`); } else console.log(`ok ${suite} ${s.toFixed(1)}s`);
    done();
  });
});
const rest = [...queue];
await Promise.all(Array.from({ length: jobs }, async () => { while (rest.length) await run(rest.shift()); }));
times.sort((a, b) => b[1] - a[1]);
console.log(`\n${total - failed.length} of ${total} suites passed in ${((Date.now() - started) / 1000).toFixed(0)} s; slowest: ${times.slice(0, 5).map(([n, s]) => `${n} ${s.toFixed(0)}s`).join(", ")}`);
if (failed.length) { console.error(`FAILED: ${failed.join(", ")}`); process.exit(1); }
