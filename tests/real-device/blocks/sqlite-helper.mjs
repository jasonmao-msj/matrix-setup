import { spawnSync } from "node:child_process";

let cachedSqliteModule = undefined;

async function loadNodeSqlite() {
  if (cachedSqliteModule !== undefined) {
    return cachedSqliteModule;
  }
  try {
    cachedSqliteModule = await import("node:sqlite");
  } catch {
    cachedSqliteModule = null;
  }
  return cachedSqliteModule;
}

/**
 * Execute SQL write statements against a SQLite file using Node 22.5+ built-in `node:sqlite`,
 * falling back to python3 sqlite3 if an older Node 22.0-22.4 runtime is encountered.
 */
export async function sqliteExec(dbPath, sql) {
  const mod = await loadNodeSqlite();
  if (mod?.DatabaseSync) {
    const db = new mod.DatabaseSync(dbPath);
    try {
      db.exec(sql);
    } finally {
      db.close();
    }
    return;
  }

  const py = spawnSync(
    process.platform === "win32" ? "python" : "python3",
    [
      "-c",
      "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.executescript(sys.stdin.read()); c.commit(); c.close()",
      dbPath,
    ],
    { input: sql, encoding: "utf8" }
  );
  if (py.status !== 0) {
    throw new Error(`SQLite 执行失败: ${py.stderr || py.stdout || "unknown error"}`);
  }
}

/**
 * Run a read-only SELECT query and return array of plain row objects.
 */
export async function sqliteQueryAll(dbPath, sql, params = []) {
  const mod = await loadNodeSqlite();
  if (mod?.DatabaseSync) {
    const db = new mod.DatabaseSync(dbPath, { readOnly: true });
    try {
      const stmt = db.prepare(sql);
      return stmt.all(...params).map((row) => ({ ...row }));
    } finally {
      db.close();
    }
  }

  const payload = JSON.stringify({ dbPath, sql, params });
  const py = spawnSync(
    process.platform === "win32" ? "python" : "python3",
    [
      "-c",
      "import json,sqlite3,sys; d=json.loads(sys.stdin.read()); c=sqlite3.connect('file:'+d['dbPath']+'?mode=ro', uri=True); c.row_factory=sqlite3.Row; rows=[dict(r) for r in c.execute(d['sql'], d['params']).fetchall()]; c.close(); print(json.dumps(rows))",
    ],
    { input: payload, encoding: "utf8" }
  );
  if (py.status !== 0) {
    throw new Error(`SQLite 查询失败: ${py.stderr || py.stdout || "unknown error"}`);
  }
  return JSON.parse(py.stdout || "[]");
}
