import { useCallback, useEffect, useMemo, useState } from "react";
import Select from "./Select";
import Icon from "./Icon";
import { describeError, pgRoleApi, type Node, type PgGrant, type PgRole } from "./api";
import { ConfirmDialog } from "./SidePanels";

const PRIVS: Record<PgGrant["kind"], string[]> = {
  table: ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"],
  schema: ["USAGE", "CREATE"],
  database: ["CONNECT", "CREATE", "TEMPORARY"],
};
/** MAINTAIN exists from PostgreSQL 17 on: offered where the role already holds it. */
const privsOf = (g: PgGrant, before: PgGrant[]) => (g.kind === "table" && before.some((b) => keyOf(b) === keyOf(g) && b.privileges.includes("MAINTAIN")) ? [...PRIVS.table, "MAINTAIN"] : PRIVS[g.kind]);
const keyOf = (g: PgGrant) => `${g.kind}:${g.schema}.${g.name}`;
const label = (g: PgGrant) => (g.kind === "table" ? `Table ${g.schema}.${g.name}` : g.kind === "schema" ? `Schema ${g.schema}` : `Database ${g.name}`);
const blank = (): PgRole => ({ name: "", login: true, superuser: false, createdb: false, createrole: false, replication: false, inherit: true, connection_limit: -1, valid_until: null, member_of: [], system: false });

interface Draft { original: PgRole | null; role: PgRole; password: string; before: PgGrant[]; grants: PgGrant[] }

/** Roles and privileges for PostgreSQL: attributes, membership and the privileges on schemas, tables and the database. */
export default function PgRoles(props: { connectionId: number; nodes: Node[]; readOnly: boolean; databaseName: string }) {
  const cid = props.connectionId;
  const [roles, setRoles] = useState<PgRole[]>([]);
  const [filter, setFilter] = useState("");
  const [draft, setDraft] = useState<Draft | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // the reviewed SQL counts only for the exact draft it was made from: any later edit has to be reviewed again before it can run
  const [plan, setPlan] = useState<{ draft: Draft; sql: string[] } | null>(null);
  const sql = plan && plan.draft === draft ? plan.sql : null;
  const [confirmDrop, setConfirmDrop] = useState(false);
  const [busy, setBusy] = useState(false);
  const [adding, setAdding] = useState<{ kind: PgGrant["kind"]; schema: string; table: string } | null>(null);

  const schemas = useMemo(() => props.nodes.filter((n) => n.kind === "database").map((n) => n.name), [props.nodes]);
  const tablesOf = (s: string) => props.nodes.filter((n) => n.database === s && (n.kind === "table" || n.kind === "view")).map((n) => n.name);
  const dbName = props.databaseName || "postgres"; // the database an empty connection setting means

  const reload = useCallback(async () => {
    try { setRoles(await pgRoleApi.list(cid)); setError(null); } catch (e) { setError(describeError(e)); }
  }, [cid]);
  useEffect(() => { reload(); }, [reload]);

  const choose = async (r: PgRole) => {
    setNotice(null);
    try {
      const grants = await pgRoleApi.grants(cid, r.name);
      setDraft({ original: r, role: structuredClone(r), password: "", before: grants, grants: structuredClone(grants) });
      setError(null);
    } catch (e) { setError(describeError(e)); }
  };

  const shown = roles.filter((r) => !filter || r.name.toLowerCase().includes(filter.toLowerCase()));
  const set = (p: Partial<PgRole>) => draft && setDraft({ ...draft, role: { ...draft.role, ...p } });
  const others = roles.filter((r) => r.name !== draft?.role.name);
  const args = (d: Draft) => [cid, d.original, { ...d.role, valid_until: d.role.valid_until?.trim() || null }, d.password || null, d.before, d.grants] as const;

  const preview = async () => {
    if (!draft) return;
    try { const statements = await pgRoleApi.preview(...args(draft)); setPlan({ draft, sql: statements }); setError(null); } catch (e) { setPlan(null); setError(describeError(e)); }
  };
  const apply = async () => {
    if (!draft) return;
    setBusy(true);
    try {
      await pgRoleApi.apply(...args(draft));
      setNotice(draft.original ? `Role ${draft.role.name} changed.` : `Role ${draft.role.name} created.`);
      setDraft(null); await reload();
    } catch (e) { setError(describeError(e)); }
    setBusy(false);
  };
  const drop = async () => {
    if (!draft?.original) return;
    setConfirmDrop(false);
    try { await pgRoleApi.drop(cid, draft.original.name); setNotice(`Role ${draft.original.name} dropped.`); setDraft(null); await reload(); } catch (e) { setError(describeError(e)); }
  };

  const toggle = (g: PgGrant, p: string, on: boolean) => draft && setDraft({
    ...draft, grants: draft.grants.map((x) => (keyOf(x) === keyOf(g) ? { ...x, privileges: on ? [...x.privileges, p] : x.privileges.filter((y) => y !== p) } : x)),
  });
  // an object the role already has stays listed, empty, so that the change revokes it; one added just now disappears
  const remove = (g: PgGrant) => draft && setDraft({
    ...draft, grants: draft.before.some((b) => keyOf(b) === keyOf(g)) ? draft.grants.map((x) => (keyOf(x) === keyOf(g) ? { ...x, privileges: [] } : x)) : draft.grants.filter((x) => keyOf(x) !== keyOf(g)),
  });
  const add = () => {
    if (!draft || !adding) return;
    const g: PgGrant = adding.kind === "table" ? { kind: "table", schema: adding.schema, name: adding.table, privileges: [] }
      : adding.kind === "schema" ? { kind: "schema", schema: adding.schema, name: "", privileges: [] } : { kind: "database", schema: "", name: dbName, privileges: [] };
    if (adding.kind === "table" && !adding.table) return;
    if (!draft.grants.some((x) => keyOf(x) === keyOf(g))) setDraft({ ...draft, grants: [...draft.grants, g] });
    setAdding(null);
  };

  const readOnly = props.readOnly || !!draft?.original?.system;
  return (
    <div className="users pg-roles" style={{ display: "flex", gap: 12, height: "100%", padding: 12 }}>
      <div style={{ width: 240, display: "flex", flexDirection: "column", gap: 6 }}>
        <div className="dg-toolbar">
          <input placeholder="Filter roles…" value={filter} onChange={(e) => setFilter(e.target.value)} />
          <button title="New role" aria-label="New role" disabled={props.readOnly} onClick={() => { setNotice(null); setDraft({ original: null, role: blank(), password: "", before: [], grants: [] }); }}><Icon name="plus" size={12} /></button>
        </div>
        <div className="dg-scroll" aria-label="Roles">
          {shown.map((r) => (
            <div key={r.name} role="button" tabIndex={0} className={`user-row${draft?.original?.name === r.name ? " active" : ""}`} onClick={() => choose(r)} style={{ padding: "4px 8px", cursor: "pointer" }}>
              <b>{r.name}</b> <span className="dim small">{r.superuser ? "superuser" : r.login ? "login" : "group"}</span>
            </div>
          ))}
        </div>
      </div>
      <div style={{ flex: 1, overflow: "auto" }}>
        {error && <div className="banner bad">{error}</div>}
        {notice && <div className="banner ok">{notice}</div>}
        {!draft && <div className="empty">Choose a role, or add one with +</div>}
        {draft && (
          <div className="xfer-form">
            <h4>{draft.original ? `Role ${draft.original.name}` : "New role"}{draft.original?.system && <span className="dim small"> (provided by PostgreSQL, read-only)</span>}</h4>
            <label>Name<input aria-label="Role name" value={draft.role.name} disabled={readOnly} onChange={(e) => set({ name: e.target.value })} /></label>
            <label>{draft.original ? "New password (leave empty to keep)" : "Password"}<input aria-label="Role password" type="password" autoComplete="new-password" disabled={readOnly} value={draft.password} onChange={(e) => setDraft({ ...draft, password: e.target.value })} /></label>
            <div className="row" style={{ flexWrap: "wrap", gap: 12 }}>
              {([["login", "Can log in"], ["superuser", "Superuser"], ["createdb", "Create databases"], ["createrole", "Create roles"], ["replication", "Replication"], ["inherit", "Inherit privileges"]] as const).map(([k, l]) => (
                <label key={k} className="check"><input type="checkbox" disabled={readOnly} checked={draft.role[k]} onChange={(e) => set({ [k]: e.target.checked })} /> {l}</label>
              ))}
            </div>
            <div className="row">
              <label>Connection limit<input aria-label="Connection limit" type="number" min={-1} disabled={readOnly} value={draft.role.connection_limit} onChange={(e) => set({ connection_limit: Number(e.target.value) })} /></label>
              <label>Valid until<input aria-label="Valid until" placeholder="e.g. 2027-01-31 (empty: never)" disabled={readOnly} value={draft.role.valid_until ?? ""} onChange={(e) => set({ valid_until: e.target.value })} /></label>
            </div>
            <h4>Member of</h4>
            <div className="row" style={{ flexWrap: "wrap", gap: 12 }}>
              {others.length === 0 && <span className="dim small">No other roles.</span>}
              {others.map((r) => (
                <label key={r.name} className="check"><input type="checkbox" disabled={readOnly} checked={draft.role.member_of.includes(r.name)} onChange={(e) => set({ member_of: e.target.checked ? [...draft.role.member_of, r.name] : draft.role.member_of.filter((x) => x !== r.name) })} /> {r.name}</label>
              ))}
            </div>
            <h4>Privileges</h4>
            <div className="dim small">Privileges granted to this role directly. Those it gets through the roles above are not listed.</div>
            <table className="grid" aria-label="Privileges">
              <tbody>
                {draft.grants.map((g) => (
                  <tr key={keyOf(g)}>
                    <td>{label(g)}</td>
                    <td>{privsOf(g, draft.before).map((p) => <label key={p} className="check" style={{ marginRight: 10 }}><input type="checkbox" disabled={readOnly} checked={g.privileges.includes(p)} onChange={(e) => toggle(g, p, e.target.checked)} /> {p}</label>)}</td>
                    <td><button className="mini" title="Remove all privileges on this object" aria-label="Remove object" disabled={readOnly} onClick={() => remove(g)}><Icon name="close" size={10} /></button></td>
                  </tr>
                ))}
                {draft.grants.length === 0 && <tr><td className="dim">None.</td></tr>}
              </tbody>
            </table>
            {!readOnly && (adding ? (
              <div className="row">
                <Select aria-label="Object kind" value={adding.kind} onChange={(e) => setAdding({ ...adding, kind: e.target.value as PgGrant["kind"] })}><option value="table">Table or view</option><option value="schema">Schema</option><option value="database">This database</option></Select>
                {adding.kind !== "database" && <Select aria-label="Schema" value={adding.schema} onChange={(e) => setAdding({ ...adding, schema: e.target.value, table: "" })}>{schemas.map((s) => <option key={s}>{s}</option>)}</Select>}
                {adding.kind === "table" && <Select aria-label="Table" value={adding.table} onChange={(e) => setAdding({ ...adding, table: e.target.value })}><option value="">(choose)</option>{tablesOf(adding.schema).map((t) => <option key={t}>{t}</option>)}</Select>}
                <button onClick={add}>Add</button><button onClick={() => setAdding(null)}>Cancel</button>
              </div>
            ) : <button onClick={() => setAdding({ kind: "table", schema: schemas[0] ?? "public", table: "" })}>Add an object…</button>)}
            {sql && <pre className="sql-preview" aria-label="SQL to run">{sql.length ? sql.join("\n") : "-- nothing changes"}</pre>}
            <div className="row">
              <button onClick={preview} disabled={readOnly}>Preview SQL</button>
              <button className="primary" disabled={readOnly || busy || !draft.role.name.trim() || (sql !== null && sql.length === 0)} onClick={sql ? apply : preview}>{sql ? (draft.original ? "Apply changes" : "Create role") : "Review changes…"}</button>
              {draft.original && !draft.original.system && <button className="danger" disabled={props.readOnly} onClick={() => setConfirmDrop(true)}>Drop role…</button>}
            </div>
          </div>
        )}
      </div>
      {confirmDrop && draft?.original && <ConfirmDialog message={`Drop the role ${draft.original.name}? It must own nothing and hold no privileges; PostgreSQL refuses otherwise.`} confirmLabel="Drop" onCancel={() => setConfirmDrop(false)} onConfirm={drop} />}
    </div>
  );
}
