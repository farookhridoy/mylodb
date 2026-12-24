import { useCallback, useEffect, useState } from "react";
import { open as pickPath } from "@tauri-apps/plugin-dialog";
import { plainError, scheduleApi, type BackgroundStatus, type ImportMode, type Schedule, type ScheduleRule } from "./api";
import Icon from "./Icon";

const FORMATS: [string, string][] = [["csv", "CSV"], ["json", "JSON"], ["json_lines", "JSON Lines"], ["xlsx", "Excel (XLSX)"], ["sql_insert", "SQL INSERT"], ["xml", "XML"], ["html", "HTML table"]];
const DAYS = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const MODES: [ImportMode, string][] = [["insert", "Stop: nothing is imported"], ["ignore", "Skip those rows"], ["update", "Update them"], ["replace", "Replace them"]];
const isScript = (path: string) => /\.(sql|zip)$/i.test(path.trim());
const two = (n: number) => String(n).padStart(2, "0");

const describe = (r: ScheduleRule) =>
  r.kind === "hours" ? `every ${r.hours} hour${r.hours === 1 ? "" : "s"}` : r.kind === "daily" ? `every day at ${two(r.hour)}:${two(r.minute)}` : `every ${DAYS[r.weekday]} at ${two(r.hour)}:${two(r.minute)}`;

function blank(connectionId: number, databases: string[]): Schedule {
  return { id: "", name: "", connection_id: connectionId, databases: databases.slice(0, 1), kind: "backup", sql: "", format: "csv", source: "", table: "", mode: "insert", replace_all: false, only_if_changed: true, dir: "", rule: { kind: "daily", hour: 3, minute: 0 }, keep: 7, compress: true, data: true, enabled: true, created: "", last_run: null, log: [] };
}

/** The "when" part of the form: how often, on which day, at what time. */
function RuleFields({ rule, onChange }: { rule: ScheduleRule; onChange(r: ScheduleRule): void }) {
  return (
    <>
      <label>When
        <select value={rule.kind} aria-label="When" onChange={(e) => onChange(e.target.value === "hours" ? { kind: "hours", hours: 6 } : e.target.value === "daily" ? { kind: "daily", hour: 3, minute: 0 } : { kind: "weekly", weekday: 0, hour: 3, minute: 0 })}>
          <option value="daily">Every day</option><option value="weekly">Every week</option><option value="hours">Every few hours</option></select></label>
      {rule.kind === "hours" && <label>Every <input type="number" min={1} max={720} value={rule.hours} onChange={(e) => onChange({ kind: "hours", hours: Number(e.target.value) })} /> hours</label>}
      {rule.kind === "weekly" && <label>On <select value={rule.weekday} onChange={(e) => onChange({ ...rule, weekday: Number(e.target.value) })} aria-label="Day">{DAYS.map((d, i) => <option key={d} value={i}>{d}</option>)}</select></label>}
      {rule.kind !== "hours" && (
        <label>At <input type="time" value={`${two(rule.hour)}:${two(rule.minute)}`} onChange={(e) => { const [h, m] = e.target.value.split(":").map(Number); if (!Number.isNaN(h)) onChange({ ...rule, hour: h, minute: m }); }} /></label>
      )}
    </>
  );
}

/** What a job does, in a line of the list. */
function summary(j: Schedule) {
  if (j.kind === "import") return `import of ${j.source.split(/[\\/]/).pop()} into ${j.databases[0] ?? "?"}${isScript(j.source) ? "" : `.${j.table}`}`;
  if (j.kind === "export") return `export of a query in ${j.databases[0] ?? "?"} as ${FORMATS.find((f) => f[0] === j.format)?.[1] ?? j.format}`;
  return `backup of ${j.databases.join(", ")}`;
}

/** Scheduled jobs: a list, each with when it runs, what it reads or writes, and its log. */
export default function SchedulesDialog(props: { connectionId: number; connectionName: string; databases: string[]; /** The "databases" are schemas, and a compressed backup is pg_dump's archive. */ postgres?: boolean; onClose(): void }) {
  const [jobs, setJobs] = useState<Schedule[]>([]);
  const [edit, setEdit] = useState<Schedule | null>(null);
  const [open, setOpen] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [background, setBackground] = useState<BackgroundStatus | null>(null);
  const [switching, setSwitching] = useState(false);
  useEffect(() => { scheduleApi.background().then(setBackground).catch(() => {}); }, []);
  const switchBackground = async (on: boolean) => {
    setSwitching(true); setError(null);
    try { setBackground(await scheduleApi.setBackground(on)); } catch (e) { setError(plainError(e)); }
    setSwitching(false);
  };
  const chooseFile = async () => { const p = await pickPath({ multiple: false, filters: [{ name: "Data or SQL", extensions: ["csv", "tsv", "txt", "json", "jsonl", "ndjson", "sql", "zip"] }] }); if (typeof p === "string" && edit) setEdit({ ...edit, source: p }); };
  const refresh = useCallback(() => scheduleApi.list().then(setJobs).catch((e) => setError(plainError(e))), []);
  useEffect(() => { refresh(); const t = setInterval(refresh, 5000); return () => clearInterval(t); }, [refresh]);
  useEffect(() => {
    const on = (e: KeyboardEvent) => { if (e.key === "Escape") { e.stopPropagation(); if (edit) setEdit(null); else props.onClose(); } };
    window.addEventListener("keydown", on, true);
    return () => window.removeEventListener("keydown", on, true);
  }, [props, edit]);

  const save = async () => {
    if (!edit) return;
    try { setJobs(await scheduleApi.save(edit)); setEdit(null); setError(null); } catch (e) { setError(plainError(e)); }
  };
  const run = async (j: Schedule) => {
    setBusy(j.id); setError(null);
    try { await scheduleApi.runNow(j.id); } catch (e) { setError(plainError(e)); }
    setBusy(null); refresh();
  };
  const remove = async (j: Schedule) => { try { setJobs(await scheduleApi.remove(j.id)); } catch (e) { setError(plainError(e)); } };
  const toggle = async (j: Schedule) => { try { setJobs(await scheduleApi.save({ ...j, enabled: !j.enabled })); } catch (e) { setError(plainError(e)); } };
  const chooseDir = async () => { const p = await pickPath({ directory: true, multiple: false }); if (typeof p === "string" && edit) setEdit({ ...edit, dir: p }); };
  const setRule = (r: ScheduleRule) => edit && setEdit({ ...edit, rule: r });

  return (
    <div className="overlay" onMouseDown={props.onClose}>
      <div className="dialog schedules-dialog" role="dialog" aria-label="Scheduled jobs" onMouseDown={(e) => e.stopPropagation()}>
        <h3>Scheduled jobs</h3>
        <p className="dim small">Back up databases, export the result of a query, or import a file, on a timetable. Older backups and exports of a job beyond its limit are deleted. A run that was missed happens at the next chance.</p>
        {error && <div className="banner bad" role="alert">{error}</div>}
        {!edit ? (
          <>
            {jobs.length === 0 && <div className="empty">No scheduled jobs yet.</div>}
            <ul className="sched-list">
              {jobs.map((j) => (
                <li key={j.id} className={j.enabled ? "" : "off"}>
                  <div className="sched-row">
                    <div className="sched-main">
                      <b>{j.name}</b> <span className="dim small">{summary(j)} · {describe(j.rule)}{j.kind === "import" ? "" : ` · keep ${j.keep}`}</span>
                      <div className="dim small">{j.running ? "Running now…" : j.enabled ? (j.next_run ? `Next: ${j.next_run}` : "") : "Paused"}{j.last_run ? ` · Last: ${j.last_run}` : ""}</div>
                      <div className="dim small sched-dir" title={j.kind === "import" ? j.source : j.dir}>{j.kind === "import" ? j.source : j.dir}</div>
                    </div>
                    <div className="sched-actions">
                      <button onClick={() => run(j)} disabled={busy === j.id || j.running} title="Run it now">{busy === j.id || j.running ? "Running…" : "Run now"}</button>
                      <button onClick={() => setEdit({ ...j })}>Edit</button>
                      <button onClick={() => toggle(j)}>{j.enabled ? "Pause" : "Resume"}</button>
                      <button onClick={() => setOpen(open === j.id ? null : j.id)} aria-expanded={open === j.id}>Log ({j.log.length})</button>
                      <button className="danger" onClick={() => remove(j)} title="Delete the job (its files stay)"><Icon name="trash" size={13} /></button>
                    </div>
                  </div>
                  {open === j.id && (
                    <ul className="sched-log">{j.log.length === 0 && <li className="dim">Nothing has run yet.</li>}
                      {j.log.map((l, i) => <li key={i} className={l.ok ? "ok" : "bad"}><span className="dim">{l.time}</span> {l.ok ? "✓" : "✗"} {l.message}</li>)}</ul>
                  )}
                </li>
              ))}
            </ul>
            {background?.supported && (
              <div className="sched-bg">
                <label className="check"><input type="checkbox" checked={background.enabled} disabled={switching} onChange={(e) => switchBackground(e.target.checked)} /> Run jobs while MyLoDB is closed</label>
                <p className="dim small">{background.enabled
                  ? `Your computer checks every ${background.every_minutes} minutes while you are logged in. If your passwords are in the encrypted file, jobs that need one wait until you open MyLoDB and unlock it.`
                  : "Off: jobs run only while MyLoDB is open."}</p>
              </div>
            )}
            <div className="actions">
              <button onClick={props.onClose}>Close</button>
              <button className="primary" onClick={() => setEdit(blank(props.connectionId, props.databases))}>New scheduled job…</button>
            </div>
          </>
        ) : (
          <form className="sched-form" onSubmit={(e) => { e.preventDefault(); save(); }}>
            <label>Name<input value={edit.name} onChange={(e) => setEdit({ ...edit, name: e.target.value })} placeholder="Nightly shop backup" autoFocus /></label>
            <p className="dim small">Connection: <b>{edit.connection_id === props.connectionId ? props.connectionName : `#${edit.connection_id}`}</b></p>
            <label>What it does
              <select value={edit.kind} aria-label="What it does" onChange={(e) => setEdit({ ...edit, kind: e.target.value as Schedule["kind"], databases: edit.databases.slice(0, 1) })}>
                <option value="backup">Back up databases (SQL dump)</option><option value="export">Export the result of a query to a file</option><option value="import">Import a file</option></select></label>
            {edit.kind === "backup" ? (
              <fieldset><legend>{props.postgres ? "Schemas" : "Databases"}</legend>
                <div className="sched-dbs">{props.databases.map((d) => (
                  <label key={d} className="check"><input type="checkbox" checked={edit.databases.includes(d)} onChange={(e) => setEdit({ ...edit, databases: e.target.checked ? [...edit.databases, d] : edit.databases.filter((x) => x !== d) })} /> {d}</label>
                ))}</div>
              </fieldset>
            ) : edit.kind === "import" ? (
              <>
                <label>File to import
                  <span className="sched-dirpick"><input value={edit.source} aria-label="File to import" onChange={(e) => setEdit({ ...edit, source: e.target.value })} placeholder="/Users/you/Incoming/orders.csv" spellCheck={false} /><button type="button" onClick={chooseFile}>Choose…</button></span></label>
                <label>{props.postgres ? "Into schema" : "Into database"}
                  <select value={edit.databases[0] ?? ""} aria-label="Into database" onChange={(e) => setEdit({ ...edit, databases: e.target.value ? [e.target.value] : [] })}>
                    <option value="">(choose)</option>{props.databases.map((d) => <option key={d} value={d}>{d}</option>)}</select></label>
                {isScript(edit.source) ? (
                  <p className="banner warn">{props.postgres ? "The statements of this script (.sql) run as they are, every time, with psql and in one transaction: an error undoes all of them." : "The statements of this script run as they are, every time, and stop at the first error. What ran before the error is not undone."}</p>
                ) : (
                  <>
                    <label>Table<input value={edit.table} aria-label="Table" onChange={(e) => setEdit({ ...edit, table: e.target.value })} placeholder="orders" spellCheck={false} /></label>
                    <p className="dim small">The file's first row (or the JSON keys) names the columns. A bad row stops the import and nothing is changed.</p>
                    <label>When a row's key already exists
                      <select value={edit.mode} aria-label="Existing rows" onChange={(e) => setEdit({ ...edit, mode: e.target.value as ImportMode })}>{MODES.filter(([v]) => !props.postgres || v !== "replace").map(([v, l]) => <option key={v} value={v}>{l}</option>)}</select></label>
                    <label className="check"><input type="checkbox" checked={edit.replace_all} onChange={(e) => setEdit({ ...edit, replace_all: e.target.checked })} /> Replace the table's rows with the file's (deletes the rows that are there)</label>
                  </>
                )}
                <label className="check"><input type="checkbox" checked={edit.only_if_changed} onChange={(e) => setEdit({ ...edit, only_if_changed: e.target.checked })} /> Only when the file has changed</label>
              </>
            ) : (
              <>
                <label>{props.postgres ? "Run in schema" : "Run in database"}
                  <select value={edit.databases[0] ?? ""} aria-label="Run in database" onChange={(e) => setEdit({ ...edit, databases: e.target.value ? [e.target.value] : [] })}>
                    <option value="">(choose)</option>{props.databases.map((d) => <option key={d} value={d}>{d}</option>)}</select></label>
                <label>The SELECT to export
                  <textarea rows={4} value={edit.sql} onChange={(e) => setEdit({ ...edit, sql: e.target.value })} placeholder="SELECT id, total FROM orders WHERE placed >= CURDATE() - INTERVAL 1 DAY" spellCheck={false} /></label>
                <label>File format
                  <select value={edit.format} aria-label="File format" onChange={(e) => setEdit({ ...edit, format: e.target.value })}>{FORMATS.map(([v, l]) => <option key={v} value={v}>{l}</option>)}</select></label>
              </>
            )}
            <RuleFields rule={edit.rule} onChange={setRule} />
            {edit.kind !== "import" && (<>
            <label>Folder
              <span className="sched-dirpick"><input value={edit.dir} onChange={(e) => setEdit({ ...edit, dir: e.target.value })} placeholder="/Users/you/Backups" spellCheck={false} /><button type="button" onClick={chooseDir}>Choose…</button></span></label>
            <label>Keep the last <input type="number" min={1} max={999} value={edit.keep} onChange={(e) => setEdit({ ...edit, keep: Number(e.target.value) })} /> {edit.kind === "export" ? "files" : "backups"}</label>
            </>)}
            {edit.kind === "backup" && <label className="check"><input type="checkbox" checked={edit.compress} onChange={(e) => setEdit({ ...edit, compress: e.target.checked })} /> {props.postgres ? "Compressed archive (.dump) instead of a SQL script" : "Compress into a .zip"}</label>}
            {edit.kind === "backup" && <label className="check"><input type="checkbox" checked={edit.data} onChange={(e) => setEdit({ ...edit, data: e.target.checked })} /> Include the rows (not only the structure)</label>}
            <div className="actions"><button type="button" onClick={() => setEdit(null)}>Cancel</button><button className="primary" type="submit">Save</button></div>
          </form>
        )}
      </div>
    </div>
  );
}
