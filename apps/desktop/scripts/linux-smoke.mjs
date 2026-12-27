// Drives the real app on Linux (WebKitGTK) through WebKitWebDriver: opens a file, runs SQL, keeps a password, runs a job while closed.
//   xvfb-run -a dbus-run-session -- node scripts/linux-smoke.mjs <program> [folder for screenshots]
// SMOKE_KEYRING=1: a password store is running (else the app must say that none is). SMOKE_SYSTEMD=1: also test the systemd timer.
// Uses its own data folder. Needs WebKitWebDriver (package webkit2gtk-driver) and sqlite3.
import { spawn, execFileSync } from "node:child_process";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const program = path.resolve(process.argv[2]);
const shots = path.resolve(process.argv[3] ?? "linux-shots");
fs.mkdirSync(shots, { recursive: true });
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "mylodb-smoke-"));
const dataDir = path.join(dir, "data");
const file = path.join(dir, "shop.sqlite");
execFileSync("sqlite3", [file, "CREATE TABLE fruit(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO fruit(name) VALUES ('apple'),('pear'),('plum');"]);
const keyring = process.env.SMOKE_KEYRING === "1", systemd = process.env.SMOKE_SYSTEMD === "1";
let step = 0;
let failed = 0;
/** One part of the check: a failure is reported and the next part still runs, so one run shows everything that is wrong. */
const part = async (name, job) => {
  try { await job(); ok(name); }
  catch (e) { failed++; console.error(`NOT OK ${name}\n`, e); await shot(`failed-${failed}`).catch(() => {}); }
};
const ok = (m) => console.log(`ok ${++step} ${m}`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const driver = spawn("WebKitWebDriver", ["--port=4455"], { stdio: "inherit", env: { ...process.env, TAURI_WEBVIEW_AUTOMATION: "true", MYLODB_DATA_DIR: dataDir } });
const wd = async (method, url, body) => {
  const r = await fetch(`http://127.0.0.1:4455${url}`, { method, body: body === undefined ? undefined : JSON.stringify(body) });
  const j = await r.json();
  if (!r.ok) throw new Error(`${method} ${url}: ${JSON.stringify(j.value).slice(0, 600)}`);
  return j.value;
};
let s;
const run = (script, ...args) => wd("POST", `${s}/execute/sync`, { script, args });
const invoke = async (cmd, args = {}) => {
  const r = await wd("POST", `${s}/execute/async`, { script: "const [c, a, done] = arguments; window.__TAURI_INTERNALS__.invoke(c, a).then((v) => done({ v }), (e) => done({ e: String(e?.message ?? e) }));", args: [cmd, args] });
  if ("e" in r) throw new Error(r.e);
  return r.v;
};
const until = async (what, script, ...args) => {
  for (let i = 0; i < 100; i++) { const v = await run(script, ...args); if (v) return v; await sleep(200); }
  await shot("failed"); throw new Error(`waited 20 s for: ${what}`);
};
const find = async (css) => { await until(css, "return !!document.querySelector(arguments[0])", css); return Object.values(await wd("POST", `${s}/element`, { using: "css selector", value: css }))[0]; };
const click = async (css) => wd("POST", `${s}/element/${await find(css)}/click`, {});
// WebKitWebDriver cannot click the entries of a drop-down list: set the value and tell the page, as a choice by hand does
const choose = async (css, value) => {
  await until(`${css} = ${value}`, "return [...(document.querySelector(arguments[0])?.options ?? [])].some((o) => o.value === arguments[1])", css, String(value));
  await run("const e = document.querySelector(arguments[0]); e.value = arguments[1]; e.dispatchEvent(new Event('change', { bubbles: true }));", css, String(value));
};
const type = async (css, text) => wd("POST", `${s}/element/${await find(css)}/value`, { text });
const shot = async (name) => fs.writeFileSync(path.join(shots, `${name}.png`), Buffer.from(await wd("GET", `${s}/screenshot`), "base64"));
const start = async () => {
  const v = await wd("POST", "/session", { capabilities: { alwaysMatch: { "webkitgtk:browserOptions": { binary: program, args: [] } } } });
  s = `/session/${v.sessionId}`;
  await until("the toolbar", "return !!document.querySelector('header.topbar')");
};
const conn = { id: null, name: "Shop file", color: "#4f8cff", engine: "sqlite", file, host: "", port: 0, user: "", database: null, ssl: "disabled" };

try {
  for (let i = 0; ; i++) { try { await wd("GET", "/status"); break; } catch (e) { if (i > 50) throw e; await sleep(200); } }
  await start();
  assert.equal(await wd("GET", `${s}/title`), "MyLoDB");
  console.log(await run("return navigator.platform + ' | ' + navigator.userAgent"));
  await shot("1-start");
  execFileSync("import", ["-window", "root", path.join(shots, "1-screen.png")]); // the whole screen: the menu bar is not part of the page
  ok("the window opens and draws the app");

  const id = await invoke("save_connection", { connection: conn });
  await run("localStorage.setItem('mylodb.tourDone', '1')"); // no Quick Tour over the page
  await wd("POST", `${s}/refresh`, {});
  await choose(".conn-bar select", id);
  await click(".tree .db");
  await until("the table in the tree", "return document.querySelector('.tree')?.innerText.includes('fruit')");
  ok("a SQLite file opens and lists its table");

  const [query] = [await run("return [...document.querySelectorAll('header.topbar button')].find((b) => /New query/.test(b.innerText))")];
  await wd("POST", `${s}/element/${Object.values(query)[0]}/click`, {});
  await type(".cm-content", "SELECT upper(name) AS loud FROM fruit ORDER BY id");
  await type(".cm-content", "\uE009\uE007"); // Ctrl+Enter
  await until("the result", "return ['APPLE', 'PEAR', 'PLUM'].every((w) => document.body.innerText.includes(w))");
  await shot("2-result");
  ok("Ctrl+Enter runs SQL and the grid shows the rows");

  await part("Copy as CSV reaches the clipboard of the desktop", async () => {
    await choose("select[title='Copy the result as…']", "csv");
    assert.match(await until("a note about copying", "return document.querySelector('.grid-tools')?.innerText.match(/Cop(ied|y failed).*/)?.[0]"), /Copied 3 row/);
    assert.match(execFileSync("xclip", ["-selection", "clipboard", "-o"], { encoding: "utf8", timeout: 5000 }), /loud\s+APPLE\s+PEAR\s+PLUM/);
  });

  const secret = { ...conn, name: "Server", engine: "mysql", file: null, host: "127.0.0.1", port: 1, user: "u", new_password: "s3cret ü" };
  await part(keyring ? "a password is kept in the system's password store, and moves to the encrypted file and back" : "without a password store the app says so, and the encrypted file works", async () => { if (keyring) {
    await invoke("save_connection", { connection: secret });
    assert.equal(await invoke("secrets_use_file", { password: "a good master" }), 1, "the password was read from the password store");
    assert.equal(await invoke("secrets_use_keychain"), 1);
  } else {
    await assert.rejects(invoke("save_connection", { connection: secret }), /no password store/);
    assert.equal((await invoke("list_connections")).length, 1, "the refused connection was not added");
    await invoke("secrets_use_file", { password: "a good master" });
    await invoke("save_connection", { connection: secret });
  } });

  const out = path.join(dir, "out");
  if (systemd) {
    fs.mkdirSync(out);
    assert.equal((await invoke("background_jobs_status")).supported, true);
    const job = { id: "", name: "Fruit", connection_id: id, databases: ["main"], kind: "export", sql: "SELECT * FROM fruit", format: "csv", dir: out, rule: { kind: "hours", hours: 1 }, keep: 3, created: "" };
    await invoke("schedule_save", { job });
    assert.equal((await invoke("background_jobs_set", { enabled: true })).enabled, true);
    assert.match(execFileSync("systemctl", ["--user", "list-timers", "--all"], { encoding: "utf8" }), /mylodb-jobs\.timer/);
    ok("switching on background jobs starts a systemd timer");
  }
  await wd("DELETE", s);

  if (systemd) {
    // the job is an hour old by now, and the app is closed
    const f = path.join(dataDir, "schedules.json");
    const raw = fs.readFileSync(f, "utf8").replace(/("created":\s*)"[^"]*"/, '$1"2020-01-01 00:00:00"');
    fs.writeFileSync(f, raw);
    execFileSync("systemctl", ["--user", "set-environment", `MYLODB_DATA_DIR=${dataDir}`, `DISPLAY=${process.env.DISPLAY}`, `XAUTHORITY=${process.env.XAUTHORITY ?? ""}`]);
    try { execFileSync("systemctl", ["--user", "start", "mylodb-jobs.service"], { stdio: "inherit", timeout: 60000 }); }
    catch (e) { console.log(execFileSync("systemctl", ["--user", "status", "--no-pager", "mylodb-jobs.service"], { encoding: "utf8" })); throw e; }
    const files = fs.readdirSync(out);
    assert.equal(files.length, 1, `one export, found ${files}`);
    assert.match(fs.readFileSync(path.join(out, files[0]), "utf8"), /apple[\s\S]*pear[\s\S]*plum/);
    ok("the systemd service runs the due job with the app closed");
    await start();
    assert.equal((await invoke("background_jobs_set", { enabled: false })).enabled, false);
    await wd("DELETE", s);
    assert.ok(!fs.existsSync(path.join(process.env.XDG_CONFIG_HOME ?? path.join(os.homedir(), ".config"), "systemd/user/mylodb-jobs.timer")));
    ok("switching it off removes the timer");
  }
  if (failed) throw new Error(`${failed} part(s) failed, see above`);
  console.log("ALL LINUX CHECKS PASSED");
} catch (e) {
  console.error(e);
  try { await shot("failed"); console.error((await run("return document.body.innerText")).slice(0, 1500)); } catch { /* no window to show */ }
  process.exitCode = 1;
} finally {
  driver.kill();
  fs.rmSync(dir, { recursive: true, force: true });
}
