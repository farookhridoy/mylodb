// The object browser keeps what is on screen usable. A double-click on a table of another database opens that table: the first click locks the browser to the database, and the other databases
// must not disappear (moving every row) before the second click.
import { chromium } from "playwright-core";
import fs from "node:fs";
import assert from "node:assert/strict";
const browser = await chromium.launch({ executablePath: process.env.CHROME_PATH || undefined, headless: true });
const page = await browser.newPage({ viewport: { width: 1400, height: 900 } });
const errors = [];
page.on("pageerror", (e) => errors.push("pageerror: " + e.message));
await page.addInitScript({ content: "localStorage.setItem('mylodb.tourDone','1'); window.__bigServer = { dbs: 2, tables: 3 };\n" + fs.readFileSync(new URL("./mock.js", import.meta.url), "utf8") });
await page.goto(process.env.APP_URL || "http://localhost:1420/");
await page.selectOption(".conn-bar select", "1");
await page.waitForSelector(".tree .db:has-text('db0001')");

// open the last database with its arrow, which selects nothing
await page.locator(".tree .db:has-text('db0001') .chev").click();
const group = page.locator(".tree li.under-root:has(.db:has-text('db0001')) .row-item:has-text('Tables')").first();
await group.waitFor();
const leaf = page.locator(".row-item.leaf:has-text('t_00001')").first();
if (!(await leaf.isVisible())) await group.click();
await leaf.waitFor();
const at = await leaf.boundingBox();
const [x, y] = [at.x + 60, at.y + at.height / 2];

await page.mouse.move(x, y);
await page.mouse.down({ clickCount: 1 }); await page.mouse.up({ clickCount: 1 });
await page.waitForTimeout(200); // a slow double-click
assert.deepEqual(await leaf.boundingBox(), at, "the row stays under the pointer");
await page.mouse.down({ clickCount: 2 }); await page.mouse.up({ clickCount: 2 });
await page.waitForSelector(".qtab:has-text('t_00001')");
console.log("ok 1 the double-clicked table opens");

await page.waitForFunction(() => document.querySelectorAll(".tree .db").length === 1);
assert.match(await page.locator(".tree .db").innerText(), /db0001/);
console.log("ok 2 then only its database is listed");

// after a refresh the open tables and sizes are read again, without closing and opening them
await page.locator(".tree .root").click();
await page.locator(".tree .db:has-text('shop')").click();
const orders = page.locator(".row-item.leaf:has-text('orders')").first();
await orders.locator(".chev").click();
await page.waitForSelector(".row-item.leaf:has-text('orders') .size");
const types = await page.locator(".row-item.col .ctype").count();
assert.ok(types > 0);
const asked = (cmd) => page.evaluate((c) => window.__calls.filter((x) => x.cmd === c).length, cmd);
const before = await asked("db_table_stats");
await page.click(".filter button[title*='efresh']");
await page.waitForFunction((n) => window.__calls.filter((x) => x.cmd === "db_table_stats").length > n, before, { timeout: 5000 });
await page.waitForSelector(".row-item.leaf:has-text('orders') .size", { timeout: 5000 });
await page.waitForFunction((n) => document.querySelectorAll(".row-item.col .ctype").length === n, types, { timeout: 5000 });
assert.equal(await page.locator(".row-item:has-text('loading columns')").count(), 0);
console.log("ok 3 a refresh reads the open rows again");

assert.deepEqual(errors, []);
await browser.close();
console.log("ALL TREE STATE CHECKS PASSED");
