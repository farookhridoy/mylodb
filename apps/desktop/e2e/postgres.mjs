// PostgreSQL, first step: the connection dialog, browsing schemas, reading a table with PostgreSQL quoting, and what is not there yet.
import { chromium } from "playwright-core";
import fs from "node:fs";
import assert from "node:assert/strict";
const browser = await chromium.launch({ executablePath: process.env.CHROME_PATH || undefined, headless: true });
const page = await (await browser.newContext({ viewport: { width: 1400, height: 900 } })).newPage();
const errors = [];
page.on("pageerror", (e) => errors.push("pageerror: " + e.message));
const no = (reason) => ({ available: false, reason });
const yes = { available: true, reason: null };
const caps = { flavor: "postgres", schemas: yes, routines: yes, triggers: yes, events: no("PostgreSQL has no scheduled events"), users: yes,
  replication: yes, explain_analyze: yes, read_only_session: yes, row_estimates: yes, server_tools: yes,
  dump_restore: yes, data_export: yes, writes: yes };
const extra = [{ id: 8, name: "Pg shop", color: "#4f8cff", engine: "postgres", host: "127.0.0.1", port: 5432, user: "postgres", database: "shop", ssl: "disabled" }];
await page.addInitScript({ content: `localStorage.setItem('mylodb.tourDone','1'); window.__extraConns = ${JSON.stringify(extra)}; window.__caps = ${JSON.stringify(caps)};\n` + fs.readFileSync(new URL("./mock.js", import.meta.url), "utf8") });
await page.goto(process.env.APP_URL || "http://localhost:1420/");
let step = 0;
const calls = (cmd) => page.evaluate((c) => window.__calls.filter((x) => x.cmd === c).map((x) => x.args), cmd);
const ok = (m) => console.log(`ok ${++step} ${m}`);

// the dialog: choosing PostgreSQL brings its port and account, and a URL fills the form
await page.click("button[title='New connection']");
await page.waitForSelector(".conn-dialog");
await page.click(".conn-dialog .ss-trigger");
await page.click(".ss-opt:has-text('PostgreSQL')");
assert.equal(await page.locator(".conn-dialog input[type=number]").first().inputValue(), "5432");
assert.equal(await page.locator(".conn-dialog label:has-text('Show all databases')").count(), 0);
await page.click(".connect-by label:has-text('URL') input");
await page.fill("input[aria-label='Connection URL']", "postgresql://ann:pw@db.example.com:6000/sales?sslmode=verify-full");
await page.fill(".conn-dialog input >> nth=0", "Sales");
await page.click(".conn-dialog .actions button:has-text('Test connection')");
await page.waitForSelector(".banner.ok");
const tested = (await calls("test_connection")).at(-1).connection;
assert.deepEqual([tested.engine, tested.host, tested.port, tested.user, tested.database, tested.ssl, tested.new_password], ["postgres", "db.example.com", 6000, "ann", "sales", "required", "pw"]);
assert.doesNotMatch(await page.locator(".banner.ok").innerText(), /MySQL/);
await page.click(".conn-dialog .actions button:has-text('Cancel')");
ok("the dialog takes a PostgreSQL server or URL and tests it");

await page.selectOption(".conn-bar select", "8");
await page.waitForSelector(".tree .db");
await page.waitForFunction(() => document.querySelector("header.topbar button[title^='Server']") && !document.querySelector("header.topbar button[title^='Server']").disabled);
for (const label of ["Users", "Server", "Home"]) assert.equal(await page.locator(`header.topbar button:has-text('${label}')`).isDisabled(), false, label);
ok("the server pages are available for PostgreSQL");

// opening a table reads it in the console, quoted the PostgreSQL way
await page.click(".tree .db:has-text('shop')");
await page.locator(".row-item.leaf:has-text('orders')").first().click({ button: "right" });
assert.equal(await page.locator(".ctx >> text=Truncate").count() + await page.locator(".ctx >> text=Dump table").count(), 0, "no MySQL-only entries");
await page.click(".ctx >> text=Read data in SQL console");
await page.waitForFunction(() => window.__calls.some((c) => c.cmd === "run_query"));
const ran = (await calls("run_query")).at(-1);
assert.match(ran.sql, /FROM "[^"]+"\."orders" LIMIT 1000/);
assert.doesNotMatch(ran.sql, /`/);
ok("a table is read with a SELECT quoted for PostgreSQL");

// the grid opens, and copies rows as PostgreSQL SQL
await page.locator(".row-item.leaf:has-text('orders')").first().dblclick();
await page.waitForSelector("table.dg tbody tr");
assert.deepEqual((await page.locator(".subtabs button").allInnerTexts()).map((t) => t.trim()), ["Properties", "Data", "Diagram"]);
assert.equal(await page.locator("select[aria-label='Foreign key checks']").count(), 0);
ok("a table opens in the data grid, without the switches PostgreSQL does not have");

// Properties say what PostgreSQL says (type and owner, not engine and charset), and the diagram draws the keys
await page.evaluate(() => {
  const col = (name, i, column_type, key, extra) => ({ name, ordinal: i, column_type, nullable: false, key, default: null, extra, comment: "" });
  const fk = { name: "orders_customer_fkey", schema: "shop", table: "orders", columns: ["customer_id"], ref_schema: "shop", ref_table: "customers", ref_columns: ["id"], on_update: "NO ACTION", on_delete: "CASCADE" };
  window.__overview = {
    info: { is_view: false, engine: null, collation: null, charset: null, auto_increment: null, comment: "", partitioned: false, row_format: null, rows: 1234, avg_row_length: 80, data_length: 98304, index_length: 16384, data_free: null, created: null, updated: null,
      kind: "table", owner: "ann", facts: [["Dead rows", "1500"], ["Last vacuum", "never"]] },
    columns: [col("id", 1, "bigint", "PRI", "identity, always"), col("customer_id", 2, "bigint", "MUL", "")],
    indexes: [{ name: "PRIMARY", unique: true, kind: "BTREE", columns: ["id"] }],
    constraints: [{ name: "orders_total_check", kind: "CHECK", columns: ["total"], definition: "CHECK (total > 0)" }],
    outgoing: [fk], incoming: [], triggers: [], partitions: [], ddl: 'CREATE TABLE "shop"."orders" (\n  "id" bigint GENERATED ALWAYS AS IDENTITY NOT NULL\n)',
  };
});
await page.click(".subtabs button:has-text('Properties')");
await page.waitForSelector(".props-head");
assert.deepEqual((await page.locator(".props-head label").allInnerTexts()).map((t) => t.trim()), ["Table name", "Type", "Owner", "Partitioned", "Description"]);
assert.equal(await page.locator(".props-head label:has-text('Owner') input").inputValue(), "ann");
assert.equal(await page.locator(".props-pane tbody tr:first-child td:nth-child(5) svg").count(), 1, "an identity column numbers itself");
await page.click(".props-nav button:has-text('Constraints')");
assert.match(await page.locator(".props-pane").innerText(), /CHECK \(total > 0\)/);
await page.click(".props-nav button:has-text('Statistics')");
const stats = await page.locator(".props-pane").innerText();
assert.match(stats, /Dead rows\s+1,500/);
assert.doesNotMatch(stats, /MySQL|Row format/);
await page.click(".props-nav button:has-text('DDL')");
assert.match(await page.locator(".props-pane pre").innerText(), /GENERATED ALWAYS AS IDENTITY/);
await page.click(".subtabs button:has-text('Diagram')");
await page.waitForSelector(".dgm-edge");
assert.equal(await page.locator(".dgm-box").count(), 2);
await page.evaluate(() => { window.__overview = undefined; });
await page.click(".subtabs button:has-text('Data')");
await page.waitForSelector("table.dg tbody tr");
ok("Properties and Diagram show a PostgreSQL table");

// the designer uses PostgreSQL's types, offers no MySQL options, and keeps columns where they are
await page.locator(".row-item.leaf:has-text('orders')").first().click({ button: "right" });
await page.click(".ctx >> text=Design table");
await page.waitForSelector(".designer .dz-grid tbody tr");
assert.equal(await page.locator(".dz-grid th:has-text('Unsigned')").count(), 0);
assert.equal(await page.locator(".dz-actions button:text-is('↓')").isDisabled(), true, "columns cannot be moved");
await page.click(".dz-actions button:has-text('Add column')");
const types = await page.locator(".dz-grid tbody tr:last-child select option").allInnerTexts();
assert.ok(types.includes("timestamp with time zone") && types.includes("bytea") && !types.includes("tinyint"), types.join());
await page.waitForFunction(() => window.__calls.some((c) => c.cmd === "ddl_preview" && c.args.postgres === true && c.args.desired.columns.at(-1).data_type === "text"));
assert.equal(await page.locator(".dz-grid tbody tr:last-child .cell-input").first().inputValue() !== "", true, "the new column is at the end");
await page.click(".dz-tabs button:has-text('SQL')");
await page.waitForSelector(".dz-sql .preview");
ok("the table designer works with PostgreSQL's types and rules");

// functions and views have a definition and a drop; the database menu creates and backs up
await page.locator(".row-item:has-text('shop')").first().click({ button: "right" });
for (const entry of ["Create", "Back up this schema", "Restore a backup"]) assert.equal(await page.locator(`.ctx >> text=${entry}`).count(), 1, entry);
await page.hover(".ctx .ctx-item.sub:has-text('Create')");
await page.click(".ctx-nested .ctx-label:text-is('New function…')");
await page.waitForFunction(() => /LANGUAGE plpgsql/.test(document.querySelector(".cm-content")?.innerText ?? ""));
ok("the schema menu creates objects from PostgreSQL templates");

// Explain draws the PostgreSQL plan; Profile is not offered
await page.evaluate(() => (window.__pgPlan = JSON.stringify([{ Plan: { "Node Type": "Aggregate", "Total Cost": 60, "Plan Rows": 1, Plans: [{ "Node Type": "Seq Scan", "Relation Name": "orders", "Total Cost": 50, "Plan Rows": 3000, Filter: "(id > 1)" }] } }])));
await page.click("button[title^='Explain the selected statement']");
await page.waitForSelector(".plan-diagram");
const plan = await page.locator(".plan-diagram").innerText();
assert.match(plan, /Seq Scan on orders/);
assert.match(plan, /reads every row/);
ok("Explain shows the PostgreSQL plan as a diagram");

// Profile, and mistakes underlined by the server's own parser
await page.click("button[title^='Run the SELECT and show stage timings']");
await page.waitForSelector(".analysis.profile");
assert.match(await page.locator(".analysis.profile").innerText(), /Steps, each with its own time/);
assert.match(await page.locator(".analysis.profile").innerText(), /EXPLAIN ANALYZE/);
await page.evaluate(() => { window.__diag = [{ from: 0, to: 5, severity: "error", message: "syntax error at or near \"SELEC\"" }]; });
await page.click(".cm-content");
await page.keyboard.type(" ");
await page.waitForSelector(".cm-lintRange-error");
await page.evaluate(() => { window.__diag = []; });
ok("Profile lists the steps and mistakes are underlined");

// backup and restore
await page.click("header.topbar button:has-text('Transfer')");
await page.waitForSelector(".transfer .dz-tabs");
assert.deepEqual(await page.locator(".transfer .dz-tabs button").allInnerTexts(), ["Backup", "Restore", "Import CSV", "Export query"]);
await page.click(".transfer .dz-tabs button:has-text('Backup')");
await page.fill(".transfer input[placeholder='Choose a folder…']", "/Users/me/Backups");
await page.selectOption(".transfer label:has-text('Format') select", "custom");
await page.click(".transfer button:has-text('Start backup')");
await page.waitForSelector(".transfer .banner.ok");
const backup = (await calls("pg_backup_job")).at(-1);
assert.deepEqual([backup.options.format, backup.dir, backup.options.clean], ["custom", "/Users/me/Backups", false]);
await page.click(".transfer .dz-tabs button:has-text('Restore')");
await page.fill(".transfer input[aria-label='Backup file']", "/Users/me/Backups/shop.sql");
assert.equal(await page.locator(".transfer label:has-text('Drop each object')").count(), 0, "a script decides that itself");
await page.click(".transfer button:has-text('Restore…')");
assert.equal((await calls("pg_restore_job")).length, 0, "it asks first");
await page.click(".dialog button.primary:text-is('Restore'), .dialog button.danger:text-is('Restore')");
await page.waitForSelector(".transfer .banner.ok >> text=Restore complete");
assert.deepEqual((await calls("pg_restore_job")).at(-1).options, { clean: false, single_transaction: true, no_owner: false });
ok("backup writes with the chosen options, and restore asks before it runs");

// import CSV into a schema's table
await page.click(".transfer .dz-tabs button:has-text('Import CSV')");
assert.equal(await page.locator(".transfer label:has-text('Schema')").count(), 1, "schemas, not databases");
assert.equal(await page.locator(".transfer option[value='replace']").count(), 0, "PostgreSQL has no REPLACE");
await page.evaluate(() => { window.__nextOpen = "/Users/me/orders.csv"; });
await page.click(".transfer button:text-is('Browse…')");
await page.waitForSelector(".transfer .map-table");
await page.selectOption(".transfer label:has-text('Table') select", "orders");
await page.click(".transfer button.primary:has-text('Import')");
await page.waitForSelector(".transfer .result-card");
const imp = await page.evaluate(() => window.__import);
assert.deepEqual([imp.plan.database, imp.plan.table, imp.plan.mode], ["shop", "orders", "insert"]);
ok("CSV import runs against a schema's table");

// server tools
await page.click("header.topbar button:has-text('Server')");
await page.waitForSelector(".server-tools .dz-tabs");
assert.deepEqual(await page.locator(".server-tools .dz-tabs button").allInnerTexts(), ["Overview", "Charts", "Processes", "Settings", "Status", "Maintenance", "Logs", "Replication"]);
assert.match(await page.locator(".overview .cards").first().innerText(), /PostgreSQL/);
await page.click(".server-tools .dz-tabs button:has-text('Maintenance')");
assert.deepEqual(await page.locator(".maint select option").allInnerTexts().then((t) => t.filter((x) => /ANALYZE|VACUUM|CHECK|REPAIR/.test(x))), ["ANALYZE", "VACUUM (ANALYZE)"]);
ok("server tools show PostgreSQL's pages and maintenance");

// roles
await page.click("header.topbar button:has-text('Users')");
await page.waitForSelector(".pg-roles");
assert.deepEqual(await page.locator(".pg-roles [aria-label='Roles'] b").allInnerTexts(), ["app_rw", "staff", "pg_read_all_data"]);
await page.click(".pg-roles [aria-label='Roles'] >> text=app_rw");
await page.waitForSelector(".pg-roles [aria-label='Privileges']");
assert.match(await page.locator(".pg-roles [aria-label='Privileges']").innerText(), /Table public\.orders/);
await page.check(".pg-roles label:has-text('Create databases') input");
await page.click(".pg-roles button:text-is('Review changes…')");
await page.waitForSelector(".pg-roles [aria-label='SQL to run']");
assert.equal((await page.evaluate(() => window.__pgRolePreview)).desired.createdb, true);
await page.check(".pg-roles label:has-text('Create roles') input");
assert.equal(await page.locator(".pg-roles button:text-is('Apply changes')").count(), 0, "an edit after the review has to be reviewed again");
await page.click(".pg-roles button:text-is('Review changes…')");
await page.click(".pg-roles button:text-is('Apply changes')");
await page.waitForSelector(".pg-roles .banner.ok:has-text('changed')");
assert.equal((await page.evaluate(() => window.__pgRoleApplied)).desired.createdb, true);
await page.click("button[aria-label='New role']");
await page.fill(".pg-roles input[aria-label='Role name']", "reporting");
await page.fill(".pg-roles input[aria-label='Role password']", "s3cret");
await page.click(".pg-roles button:text-is('Review changes…')");
await page.waitForSelector(".pg-roles [aria-label='SQL to run']");
assert.doesNotMatch(await page.locator(".pg-roles [aria-label='SQL to run']").innerText(), /s3cret/, "the preview hides the password");
ok("roles are listed, changed and created through a previewed SQL");

// schemas page and structure page
await page.click("header.topbar button:has-text('Schemas')");
await page.waitForSelector(".admin-page h2:text-is('Schemas')");
assert.equal(await page.locator("select[aria-label='Collation'], [aria-label='Collation']").count(), 0, "no collation choice for a schema");
await page.fill("input[aria-label='New schema name']", "audit");
await page.click(".admin-page button:text-is('Create')");
await page.waitForFunction(() => window.__calls.some((c) => c.cmd === "build_plan" && c.args.op.op === "create_database"));
assert.deepEqual((await calls("build_plan")).at(-1).op, { op: "create_database", name: "audit", collation: null });
assert.match(await page.locator(".admin-page tfoot").innerText(), /\d+ schemas/);
await page.waitForSelector(".preview-dialog h3:has-text('Create schema audit')");
assert.equal(await page.locator(".preview-dialog label:has-text('foreign key checks')").count(), 0, "SET FOREIGN_KEY_CHECKS is MySQL's");
ok("the Schemas page creates a schema without a collation");

// search, diagram, builder, compare and copy are reached from the schema's menu
await page.click(".overlay button:text-is('Cancel')");

// a run that fails says that nothing was changed
await page.evaluate(() => { window.__planError = "cannot drop: other objects depend on it"; });
await page.check("input[aria-label='Select shop']");
await page.click(".admin-page button:has-text('Drop')");
await page.waitForSelector(".preview-dialog h3:has-text('Drop 1 schema')");
await page.click(".preview-dialog button.danger");
await page.waitForSelector(".preview-dialog .banner.warn:has-text('Nothing was changed')");
await page.click(".preview-dialog button:text-is('Close')");
await page.evaluate(() => { window.__planError = null; });
ok("a failed run says that the server undid it");

const schemaMenu = async (entry) => {
  await page.locator(".row-item:has-text('shop')").first().click({ button: "right" });
  await page.click(`.ctx >> text=${entry}`);
};
await schemaMenu("Search data");
await page.waitForSelector("h2:text-is('Data search')");
await page.fill("input[placeholder='text or number']", "ann");
await page.click(".admin-page button:text-is('Search')");
await page.waitForSelector("table[aria-label='Matches']");
assert.equal((await calls("search_data")).at(-1).request.needle, "ann");
await schemaMenu("ER diagram");
await page.waitForFunction(() => window.__calls.some((c) => c.cmd === "er_model"));
await schemaMenu("Query builder");
await page.waitForFunction(() => window.__calls.filter((c) => c.cmd === "er_model").length > 1);
const box = page.locator("input[aria-label='Name'], .compare-pickers input, input[type=text], input:not([type])").first();
await box.focus();
assert.deepEqual(await box.evaluate((i) => ["autocorrect", "autocapitalize", "spellcheck"].map((n) => i.getAttribute(n))), ["off", "off", "false"], "macOS must not correct what is typed");
ok("data search, the diagram and the query builder open for a schema");

await schemaMenu("Compare schemas");
await page.waitForSelector("h2:text-is('Compare schemas')");
assert.match(await page.locator(".admin-page:has(h2:text-is('Compare schemas'))").innerText(), /Source schema/);
await page.evaluate(() => { const run = (s) => ["SET LOCAL search_path TO \"public\", public", s]; window.__compare = { identical: 1, identical_objects: 4, warnings: [], changes: [
  { table: "orders", kind: "changed", statements: ["ALTER orders"], deferred: [], destructive: false, stage: 3 },
  { table: "base", object: "view", kind: "changed", before: run("DROP base"), statements: run("MAKE base"), deferred: [], destructive: false, stage: 6 },
  { table: "top", object: "view", kind: "changed", before: run("DROP top"), statements: run("MAKE top"), deferred: [], destructive: false, stage: 6 },
  { table: "mood", object: "type", kind: "added", statements: run("MAKE mood"), deferred: [], destructive: false, stage: 1 },
  { table: "old()", object: "function", kind: "removed", statements: run("DROP old"), deferred: [], destructive: true, stage: 2 }] }; });
const comparePage = page.locator(".admin-page:has(h2:text-is('Compare schemas'))");
await comparePage.locator("label:has-text('Source schema') .ss-trigger").click();
await page.locator(".ss-opt").nth(1).click();
await comparePage.locator("button:text-is('Compare')").click();
await page.waitForSelector("table[aria-label=Differences]");
assert.match(await comparePage.locator("p[aria-label=Summary]").innerText(), /5 differences, 1 table and 4 other objects identical/);
assert.equal(await page.locator("input[aria-label='Include function old()']").isChecked(), false, "a drop is never ticked beforehand");
await comparePage.locator("button:has-text('Preview and apply')").click();
await page.waitForSelector(".dialog");
const order = (await page.locator(".dialog").innerText()).match(/(DROP|MAKE|ALTER) \w+/g).slice(0, 6);
assert.deepEqual(order, ["DROP top", "DROP base", "MAKE mood", "ALTER orders", "MAKE base", "MAKE top"], "each in an order that works");
await page.locator(".dialog button:text-is('Cancel')").click();
await page.locator(".row-item.leaf:has-text('orders')").first().click({ button: "right" });
await page.click(".ctx >> text=Compare data with another table");
await page.waitForSelector(".datacompare");
assert.equal(await page.locator(".datacompare select[aria-label='Source table']").inputValue(), "orders");
await schemaMenu("Copy this schema");
await page.waitForSelector(".copydb-dialog");
await page.fill("input[aria-label='Target schema name']", "shop");
assert.equal(await page.locator(".copydb-dialog button.primary").isDisabled(), true, "not onto itself");
await page.evaluate(() => { window.__alsoFull = "archive"; });
await page.fill("input[aria-label='Target schema name']", "archive");
await page.waitForSelector(".copydb-dialog .banner.bad:has-text('already holds')");
assert.equal(await page.locator(".copydb-dialog button.primary").isDisabled(), true, "a schema that holds tables is never replaced");
await page.fill("input[aria-label='Target schema name']", "shop_copy");
await page.click(".copydb-dialog button.primary:text-is('Copy')");
await page.waitForSelector(".copydb-dialog .banner.ok");
const copied = (await calls("copy_database")).at(-1);
assert.deepEqual([copied.sourceId, copied.sourceDb, copied.targetId, copied.targetDb, copied.withData], [8, "shop", 8, "shop_copy", true]);
await page.click(".copydb-dialog button:text-is('Close')");
ok("schemas and data are compared, and a schema is copied but never over another");

// PostgreSQL's own processes are neither slow nor something to stop
await page.evaluate(() => { window.__procs = [
  { id: 21, user: "app", host: "10.0.0.5", db: "shop", command: "active", time: 9, state: null, info: "SELECT 1" },
  { id: 22, user: "app", host: "10.0.0.5", db: "shop", command: "idle", time: 900, state: "Client: ClientRead", info: "SELECT 2" },
  { id: 23, user: "", host: "local", db: null, command: "checkpointer", time: 900, state: "Activity: CheckpointerMain", info: null }]; });
await page.click("header.topbar button:has-text('Server')");
await page.click(".server-tools button:text-is('Processes')");
await page.waitForSelector(".proc-grid tr.slow:has-text('SELECT 1')");
assert.equal(await page.locator(".proc-grid tbody tr").count(), 1);
await page.uncheck(".proc label:has-text('Hide idle and background') input");
await page.waitForSelector(".proc-grid tr:has-text('checkpointer')");
assert.equal(await page.locator(".proc-grid tr.slow").count(), 1);
assert.equal(await page.locator(".proc-grid tr:has-text('checkpointer') button:not([disabled])").count(), 0);
await page.click(".server-tools button:text-is('Maintenance')");
assert.equal(await page.locator(".server-tools select").first().inputValue(), "shop", "the selected schema comes first");
ok("background processes are told apart, and maintenance starts on the selected schema");

// sequences, types and extensions have their groups; a materialized view says so and its data can be refreshed
await page.evaluate(() => {
  const n = (kind, name, parent = null) => ({ database: "shop", kind, name, parent });
  window.__extraNodes = [n("view", "mv_daily"), n("sequence", "orders_id_seq", "orders"), n("type", "mood"), n("extension", "citext")];
  window.__definitions = { "type:mood": "CREATE TYPE \"shop\".\"mood\" AS ENUM (\n  'ok'\n);\n" };
  window.__statKinds = { mv_daily: "materialized view" };
});
await page.locator(".tree .db:has-text('shop')").click({ button: "right" });
assert.equal(await page.locator(".ctx >> text=Refresh").count(), 1);
await page.click(".ctx >> text=Refresh");
await page.waitForSelector(".row-item.group:has-text('Extensions')");
for (const g of ["Sequences", "Types", "Extensions"]) await page.click(`.row-item.group:has-text('${g}')`);
assert.match(await page.locator(".row-item.leaf:has-text('orders_id_seq')").innerText(), /· orders/, "a serial column's sequence names its table");
await page.locator(".row-item.leaf:has-text('mood')").dblclick();
await page.waitForFunction(() => document.querySelector(".cm-content")?.innerText.includes("AS ENUM"));
await page.locator(".row-item.leaf:has-text('citext')").click({ button: "right" });
await page.click(".ctx >> text=Drop…");
await page.waitForSelector(".preview-dialog .preview-sql");
assert.deepEqual((await calls("build_plan")).at(-1).op, { op: "drop_object", db: "shop", kind: "extension", name: "citext" });
await page.click(".preview-dialog button:text-is('Cancel')");
if (!(await page.locator(".row-item.leaf:has-text('v_orders')").count())) await page.click(".row-item.group:has-text('Views')");
await page.waitForSelector(".row-item.leaf:has-text('mv_daily'):has-text('· materialized')");
await page.locator(".row-item.leaf:has-text('v_orders')").click({ button: "right" });
await page.waitForSelector(".ctx");
assert.equal(await page.locator(".ctx >> text=Refresh its data").count(), 0, "a plain view has nothing to refresh");
await page.keyboard.press("Escape");
await page.locator(".row-item.leaf:has-text('mv_daily')").click({ button: "right" });
await page.click(".ctx >> text=Refresh its data…");
await page.waitForSelector(".preview-dialog .preview-sql:has-text('REFRESH MATERIALIZED VIEW')");
await page.click("button:text-is('Refresh data')");
await page.waitForFunction(() => window.__calls.some((c) => c.cmd === "run_plan" && c.args.statements[0].startsWith("REFRESH")));
await page.click(".preview-dialog button:text-is('Done')");
ok("sequences, types and extensions are browsed, and a materialized view is refreshed");

// where a table is used, with what PostgreSQL does on a rename
await page.locator(".row-item.leaf:has-text('orders')").first().click({ button: "right" });
await page.click(".ctx >> text=Where is it used…");
await page.waitForSelector(".usages-dialog h4:has-text('trigger')");
assert.match(await page.locator(".usages-dialog").innerText(), /PostgreSQL keeps views/);
assert.equal((await calls("find_usages")).at(-1).table, "orders");
await page.selectOption(".usages-dialog select", "total");
await page.waitForFunction(() => window.__calls.filter((c) => c.cmd === "find_usages").at(-1).args.column === "total");
await page.click(".usages-dialog button:text-is('Close')");
ok("a table's uses are listed, and can be narrowed to a column");

// the index advisor opens for a schema
await page.locator(".tree .db:has-text('shop')").click({ button: "right" });
await page.click(".ctx >> text=Index advisor…");
await page.waitForSelector("table[aria-label=Findings]");
assert.match(await page.locator(".admin-page:has(h2:has-text('Index advisor'))").innerText(), /CREATE INDEX CONCURRENTLY/);
ok("the index advisor works on a schema");

// logs in PostgreSQL's words, and the replication page
await page.click("header.topbar button:has-text('Server')");
await page.click(".server-tools .dz-tabs button:text-is('Logs')");
assert.deepEqual(await page.locator(".logs .result-tabs button").allInnerTexts(), ["Error log", "Slow queries", "Top statements"]);
await page.waitForSelector(".logtable tr:has-text('Disk almost full')");
assert.deepEqual(await page.locator(".logs .dg-toolbar label").allInnerTexts().then((l) => l.map((x) => x.trim())), ["Error", "Warning", "Log"]);
await page.click(".server-tools .dz-tabs button:text-is('Replication')");
await page.waitForSelector("table[aria-label='Replication slots'] tr:has-text('old_standby')");
assert.match(await page.locator(".replication").innerText(), /does not follow a primary/);
ok("the log and the replication status have pages");

assert.deepEqual(errors, []);
await browser.close();
console.log("ALL POSTGRESQL CHECKS PASSED");
