// Third-party generators configured under `generators:` in `.reylo.yaml`, run by `reylo generate`
// over one-shot NDJSON JSON-RPC 2.0 on stdio, and the `reylo/generator` helper (`src/generator.ts`).
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable, Writable } from "node:stream";
import { pathToFileURL } from "node:url";
import { runGenerator, type GenerateParams } from "../src/generator.ts";
import { mysqlDatabase, mysqlLive, postgresDatabase, pgLive, sqlserverDatabase, sqlserverLive } from "./helpers.ts";

const CLI = join(import.meta.dirname, "..", "src", "cli.ts");
const GENERATOR_MOD = pathToFileURL(join(import.meta.dirname, "..", "src", "generator.ts")).href;
const ENV = { PATH: process.env.PATH, ...(process.env.REYLO_ENGINE_PATH ? { REYLO_ENGINE_PATH: process.env.REYLO_ENGINE_PATH } : {}) };

function reylo(cwd: string, args: string[], env: Record<string, string> = {}) {
  const r = spawnSync(process.execPath, [CLI, ...args], { cwd, encoding: "utf8", env: { ...ENV, ...env } });
  return { status: r.status, out: r.stdout, err: r.stderr };
}

/** A tiny TypeScript generator script using `defineGenerator` that writes the received payload to a JSON file. */
function writeDumpGenerator(root: string, relPath: string, outFile: string, extraBody = ""): string {
  const full = join(root, relPath);
  mkdirSync(join(full, ".."), { recursive: true });
  writeFileSync(
    full,
    `import { writeFileSync } from "node:fs";
import { defineGenerator } from ${JSON.stringify(GENERATOR_MOD)};

defineGenerator((params) => {
  console.log("generator log goes to stderr");
  writeFileSync(${JSON.stringify(outFile)}, JSON.stringify(params, null, 2));
  ${extraBody}
  return { files: [${JSON.stringify(outFile)}] };
});
`,
  );
  return relPath;
}

test("runGenerator handles generate, unknown methods, parse errors and handler throws", async () => {
  const lines = [
    JSON.stringify({ jsonrpc: "2.0", id: 1, method: "generate", params: { version: 1, reylo_version: "0.10.0", dialect: { name: "sqlite", version: "3.53.0" }, root: "/tmp", schema: { dialect: { name: "sqlite", version: "3.53.0" }, tables: [] }, queries: [] } }),
    JSON.stringify({ jsonrpc: "2.0", id: 2, method: "unknownMethod", params: {} }),
    "not json at all",
    "null",
    "123",
    "[]",
    JSON.stringify({ id: 3, method: "generate", params: { version: 1 } }),
    JSON.stringify({ jsonrpc: "2.0", id: 4, method: "generate", params: { version: 2 } }),
  ].join("\n") + "\n";

  const chunks: string[] = [];
  const output = new Writable({
    write(chunk, _enc, cb) {
      chunks.push(chunk.toString());
      cb();
    },
  });
  await runGenerator(
    (params) => {
      assert.equal(params.version, 1);
      return { files: ["out.ts"], warnings: ["note"] };
    },
    Readable.from([lines]),
    output,
  );
  const responses = chunks.join("").trim().split("\n").map((l) => JSON.parse(l) as Record<string, any>);
  assert.equal(responses.length, 8);
  assert.deepEqual(responses[0], { jsonrpc: "2.0", id: 1, result: { files: ["out.ts"], warnings: ["note"] } });
  assert.equal(responses[1]!.id, 2);
  assert.equal(responses[1]!.error.code, -32601);
  assert.equal(responses[2]!.id, null);
  assert.equal(responses[2]!.error.code, -32700);
  for (const idx of [3, 4, 5]) {
    assert.equal(responses[idx]!.id, null);
    assert.equal(responses[idx]!.error.code, -32600);
  }
  assert.equal(responses[6]!.id, 3);
  assert.equal(responses[6]!.error.code, -32600);
  assert.equal(responses[7]!.id, 4);
  assert.equal(responses[7]!.error.code, -32602);

  // Thrown errors become JSON-RPC -32000 responses.
  const errChunks: string[] = [];
  await runGenerator(
    () => {
      throw new Error("cannot write");
    },
    Readable.from([JSON.stringify({ jsonrpc: "2.0", id: 7, method: "generate", params: { version: 1 } }) + "\n"]),
    new Writable({
      write(chunk, _enc, cb) {
        errChunks.push(chunk.toString());
        cb();
      },
    }),
  );
  const errResp = JSON.parse(errChunks.join("").trim()) as { id: number; error: { code: number; message: string } };
  assert.deepEqual(errResp, { jsonrpc: "2.0", id: 7, error: { code: -32000, message: "cannot write" } });
});

test("reylo generate runs configured SQLite generators with schema, queries, options, scoping and error guards", () => {
  const root = mkdtempSync(join(tmpdir(), "reylo-gen-sqlite-"));
  writeFileSync(join(root, "package.json"), "{}");
  writeFileSync(join(root, ".env"), "DATABASE_URL=file:./app.db\n");

  const db = new DatabaseSync(join(root, "app.db"));
  db.exec(`
    create table __reylo_migrations (name text primary key);
    create table users (
      id integer primary key autoincrement,
      email text not null unique,
      name text not null default 'anon',
      bio text,
      age integer check (age >= 0),
      upper_name text generated always as (upper(name)) stored,
      constraint email_nonempty check (length(email) > 0)
    ) strict;
    create table desc_pk (
      id integer primary key desc not null,
      val text not null
    );
    create table posts (
      id integer primary key,
      user_id integer not null references users on delete cascade,
      title text not null,
      published integer not null default 0
    ) strict;
    create table tags (
      a integer not null,
      b integer not null,
      primary key (a, b)
    ) strict;
    create table kv (
      id integer primary key,
      val text not null
    ) without rowid;
    create table sqlite3_cache (
      k text primary key
    );
    create index posts_user_idx on posts (user_id);
    create index posts_published_idx on posts (title)
      where published = 1 and title != 'x where y';
    create view active_users as select id, email from users;
    create trigger posts_touch after insert on posts begin select 1; end;
  `);
  db.close();

  // Schema & migration files under reylo/ must be skipped during query discovery.
  mkdirSync(join(root, "reylo", "migrations"), { recursive: true });
  writeFileSync(join(root, "reylo", "schema.sql"), "create table a (id int); create table b (id int);\n");
  writeFileSync(join(root, "reylo", "migrations", "001_init.sql"), "create table a (id int); create table b (id int);\n");

  mkdirSync(join(root, "queries", "users"), { recursive: true });
  mkdirSync(join(root, "queries", "posts"), { recursive: true });
  writeFileSync(join(root, "queries", "users", "get_user.sql"), "-- Fetch one user.\nselect id, email, bio from users where id = :id\n");
  writeFileSync(join(root, "queries", "posts", "list_posts.sql"), "select id, title from posts where user_id = :user_id\n");

  writeDumpGenerator(root, "scripts/gen-a.ts", "out-a.json");
  writeDumpGenerator(root, "scripts/gen-b.ts", "out-b.json");

  writeFileSync(
    join(root, ".reylo.yaml"),
    `generators:
  gen-a: [${JSON.stringify(process.execPath)}, "scripts/gen-a.ts"]
  gen-b:
    command: [${JSON.stringify(process.execPath)}, "scripts/gen-b.ts"]
    options:
      banner: "generated"
      zodVersion: 4
`,
  );

  // 1. `reylo generate` runs every configured generator.
  const all = reylo(root, ["generate"]);
  assert.equal(all.status, 0, all.err + all.out);
  assert.match(all.out, /gen-a: wrote out-a\.json/);
  assert.match(all.out, /gen-b: wrote out-b\.json/);
  // console.log inside defineGenerator must go to stderr, never corrupting stdout JSON-RPC.
  assert.match(all.err, /generator log goes to stderr/);

  const payloadA = JSON.parse(readFileSync(join(root, "out-a.json"), "utf8")) as GenerateParams;
  const payloadB = JSON.parse(readFileSync(join(root, "out-b.json"), "utf8")) as GenerateParams;
  assert.equal(payloadA.version, 1);
  assert.equal(payloadA.dialect.name, "sqlite");
  assert.equal(payloadA.scoped, undefined);
  assert.equal(payloadA.options, undefined);
  assert.deepEqual(payloadB.options, { banner: "generated", zodVersion: 4 });

  // Schema checks: history table excluded, tables + view present, RTD types + PK/FK/unique/index/check/trigger.
  assert.deepEqual(
    payloadA.schema.tables.map((t) => [t.name, t.kind]),
    [
      ["active_users", "view"],
      ["desc_pk", "table"],
      ["kv", "table"],
      ["posts", "table"],
      ["sqlite3_cache", "table"],
      ["tags", "table"],
      ["users", "table"],
    ],
  );
  // Composite PK, WITHOUT ROWID, and INTEGER PRIMARY KEY DESC are NOT rowid aliases and must not report has_default.
  const descPk = payloadA.schema.tables.find((t) => t.name === "desc_pk")!;
  assert.equal(descPk.columns.find((c) => c.name === "id")?.has_default, undefined);
  const tags = payloadA.schema.tables.find((t) => t.name === "tags")!;
  assert.equal(tags.columns.find((c) => c.name === "a")?.has_default, undefined);
  const kv = payloadA.schema.tables.find((t) => t.name === "kv")!;
  assert.equal(kv.extras?.without_rowid, true);
  assert.equal(kv.columns.find((c) => c.name === "id")?.has_default, undefined);
  const users = payloadA.schema.tables.find((t) => t.name === "users")!;
  assert.deepEqual(users.checks, [
    { expression: "age >= 0" },
    { name: "email_nonempty", expression: "length(email) > 0" },
  ]);
  assert.equal(users.extras?.strict, true);
  assert.deepEqual(users.primary_key, { columns: ["id"] });
  assert.deepEqual(users.unique, [{ columns: ["email"] }]);
  const idCol = users.columns.find((c) => c.name === "id")!;
  assert.equal(idCol.type.kind, "integer");
  assert.equal(idCol.generated, "auto_increment");
  assert.equal(idCol.has_default, true);
  const bioCol = users.columns.find((c) => c.name === "bio")!;
  assert.equal(bioCol.nullable, true);
  const genCol = users.columns.find((c) => c.name === "upper_name")!;
  assert.equal(genCol.generated, "stored");
  assert.equal(genCol.readonly, true);

  const posts = payloadA.schema.tables.find((t) => t.name === "posts")!;
  assert.equal(posts.foreign_keys?.length, 1);
  assert.deepEqual(posts.foreign_keys![0], {
    columns: ["user_id"],
    references: { table: "users", columns: ["id"] },
    on_delete: "cascade",
    on_update: "no_action",
  });
  const partialIdx = posts.indexes?.find((i) => i.name === "posts_published_idx");
  assert.equal(partialIdx?.where, "published = 1 and title != 'x where y'");
  assert.equal(payloadA.schema.extras?.dialect, "sqlite");
  assert.equal(payloadA.schema.extras.triggers?.length, 1);

  // Query checks: sorted, reylo/ excluded, RTD StatementDescriptor intact.
  assert.deepEqual(
    payloadA.queries.map((q) => q.file),
    ["queries/posts/list_posts.sql", "queries/users/get_user.sql"],
  );
  const getUser = payloadA.queries.find((q) => q.file === "queries/users/get_user.sql")!;
  assert.equal(getUser.descriptor.result.cardinality, "at_most_one");
  assert.equal(getUser.descriptor.comment, "Fetch one user.");
  assert.equal(getUser.descriptor.params[0]!.name, "id");

  // 2. Scoped run for a single generator: `reylo generate gen-a 'queries/users/*.sql'`,
  //    and bare directory scoping across all generators: `reylo generate queries`.
  const scoped = reylo(root, ["generate", "gen-a", "queries/users/*.sql"]);
  assert.equal(scoped.status, 0, scoped.err + scoped.out);
  const scopedPayload = JSON.parse(readFileSync(join(root, "out-a.json"), "utf8")) as GenerateParams;
  assert.equal(scopedPayload.scoped, true);
  assert.deepEqual(
    scopedPayload.queries.map((q) => q.file),
    ["queries/users/get_user.sql"],
  );
  const dirScoped = reylo(root, ["generate", "queries"]);
  assert.equal(dirScoped.status, 0, dirScoped.err + dirScoped.out);
  const dirPayloadB = JSON.parse(readFileSync(join(root, "out-b.json"), "utf8")) as GenerateParams;
  assert.equal(dirPayloadB.scoped, true);
  assert.deepEqual(
    dirPayloadB.queries.map((q) => q.file),
    ["queries/posts/list_posts.sql", "queries/users/get_user.sql"],
  );

  // 3. Broken query aborts before invoking any generator.
  writeFileSync(join(root, "queries", "users", "broken.sql"), "select nope from users\n");
  const outBefore = readFileSync(join(root, "out-a.json"), "utf8");
  const broken = reylo(root, ["generate", "gen-a"]);
  assert.equal(broken.status, 1);
  assert.match(broken.err, /no such column: nope/);
  assert.equal(readFileSync(join(root, "out-a.json"), "utf8"), outBefore);
  unlinkSync(join(root, "queries", "users", "broken.sql"));

  // 4. Multi-statement query outside reylo/ also aborts an unscoped run without touching output.
  writeFileSync(join(root, "queries", "users", "multi.sql"), "select 1;\nselect 2;\n");
  const multi = reylo(root, ["generate"]);
  assert.equal(multi.status, 1);
  assert.equal(readFileSync(join(root, "out-a.json"), "utf8"), outBefore);
});

test("reylo generate supports schema-only projects with zero .sql files", () => {
  const root = mkdtempSync(join(tmpdir(), "reylo-gen-schema-only-"));
  writeFileSync(join(root, "package.json"), "{}");
  writeFileSync(join(root, ".env"), "DATABASE_URL=file:./app.db\n");
  const db = new DatabaseSync(join(root, "app.db"));
  db.exec("create table items (id integer primary key, label text not null) strict;");
  db.close();
  writeDumpGenerator(root, "gen.ts", "schema-only.json");
  writeFileSync(join(root, ".reylo.yaml"), `generators:\n  models: [${JSON.stringify(process.execPath)}, "gen.ts"]\n`);

  const run = reylo(root, ["generate"]);
  assert.equal(run.status, 0, run.err + run.out);
  assert.equal(existsSync(join(root, "schema-only.json")), true);
  const payload = JSON.parse(readFileSync(join(root, "schema-only.json"), "utf8")) as GenerateParams;
  assert.deepEqual(payload.queries, []);
  assert.equal(payload.schema.tables[0]!.name, "items");
});

test("Postgres: reylo generate exposes enums, domains, keys, FKs, partial indexes, policies and queries", { skip: pgLive }, async () => {
  const { url, drop } = await postgresDatabase(
    "reylo_gen",
    `
    create schema pgboss;
    create table pgboss.jobs (id bigint primary key);
    create type role as enum ('admin', 'member');
    create domain email_addr as varchar(255) check (value like '%@%');
    create table users (
      id bigint generated always as identity primary key,
      email email_addr not null unique,
      role role not null default 'member',
      age int check (age >= 0 and age <= 150),
      age_doubled int generated always as (age * 2) stored,
      constraint users_age_no_inherit check (age < 200) no inherit
    );
    comment on table users is 'Application users';
    comment on column users.email is 'Verified email';
    create table posts (
      id bigint generated by default as identity primary key,
      author_id bigint not null references users(id) on delete cascade,
      title text not null,
      published boolean not null default false
    );
    create index posts_published_idx on posts (author_id) where published;
    alter table posts enable row level security;
    create policy posts_read on posts for select using (published);
    `,
  );
  try {
    const root = mkdtempSync(join(tmpdir(), "reylo-gen-pg-"));
    writeFileSync(join(root, "package.json"), "{}");
    writeFileSync(join(root, ".reylo.yaml"), `direct_url: ${JSON.stringify(url)}\ngenerators:\n  dump: [${JSON.stringify(process.execPath)}, "gen.ts"]\n`);
    writeDumpGenerator(root, "gen.ts", "pg-out.json");
    mkdirSync(join(root, "queries"), { recursive: true });
    writeFileSync(join(root, "queries", "user_by_id.sql"), "select id, email, role, age from users where id = :id\n");

    const run = reylo(root, ["generate"]);
    assert.equal(run.status, 0, run.err + run.out);
    const payload = JSON.parse(readFileSync(join(root, "pg-out.json"), "utf8")) as GenerateParams;

    assert.equal(payload.dialect.name, "postgres");
    assert.equal(payload.schema.default_schema, "public");
    assert.deepEqual(
      payload.schema.tables.map((t) => `${t.schema}.${t.name}`),
      ["pgboss.jobs", "public.posts", "public.users"],
    );

    const users = payload.schema.tables.find((t) => t.name === "users")!;
    assert.equal(users.comment, "Application users");
    assert.equal(users.checks?.find((c) => c.name === "users_age_no_inherit")?.expression, "(age < 200)");
    assert.deepEqual(users.primary_key?.columns, ["id"]);
    assert.equal(users.unique?.length, 1);
    const idCol = users.columns.find((c) => c.name === "id")!;
    assert.equal(idCol.generated, "identity_always");
    assert.equal(idCol.readonly, true);
    assert.equal(idCol.type.kind, "integer");
    const emailCol = users.columns.find((c) => c.name === "email")!;
    assert.equal(emailCol.comment, "Verified email");
    assert.equal(emailCol.type.kind, "text");
    const roleCol = users.columns.find((c) => c.name === "role")!;
    assert.equal(roleCol.type.kind, "enum");
    const ageCol = users.columns.find((c) => c.name === "age")!;
    assert.equal(ageCol.type.kind, "integer");
    assert.equal((ageCol.type as { min?: string }).min, "0");
    assert.equal((ageCol.type as { max?: string }).max, "150");
    const genCol = users.columns.find((c) => c.name === "age_doubled")!;
    assert.equal(genCol.generated, "stored");
    assert.equal(genCol.readonly, true);

    const posts = payload.schema.tables.find((t) => t.name === "posts")!;
    assert.equal(posts.extras?.rls, true);
    assert.equal(posts.foreign_keys?.[0]?.on_delete, "cascade");
    assert.deepEqual(posts.foreign_keys?.[0]?.references, { schema: "public", table: "users", columns: ["id"] });
    const partial = posts.indexes?.find((i) => i.name === "posts_published_idx");
    assert.ok(partial?.where);

    assert.ok(payload.schema.types?.some((t) => t.name === "role" && t.kind === "enum" && t.type.kind === "enum"));
    assert.ok(payload.schema.types?.some((t) => t.name === "email_addr" && t.kind === "domain"));
    assert.equal(payload.schema.extras?.dialect, "postgres");
    assert.ok(payload.schema.extras.policies?.some((p) => p.name === "posts_read"));
    assert.equal(payload.queries.length, 1);
    assert.equal(payload.queries[0]!.descriptor.result.cardinality, "at_most_one");
  } finally {
    await drop();
  }
});

test("MySQL: reylo generate exposes auto_increment, enums, FKs, checks and queries", { skip: mysqlLive }, async () => {
  const { url, drop } = await mysqlDatabase(
    "reylo_gen",
    `
    create table users (
      id bigint unsigned auto_increment primary key,
      email varchar(255) not null unique,
      status enum('active', 'disabled') not null default 'active',
      active tinyint(1) not null default 1,
      secret_code varchar(64) not null default 'x' invisible
    );
    create table posts (
      id bigint unsigned auto_increment primary key,
      user_id bigint unsigned not null,
      title varchar(200) not null,
      score int not null default 0,
      constraint posts_score_chk check (score >= 0) not enforced,
      constraint posts_user_fk foreign key (user_id) references users(id) on delete cascade
    );
    create view active_users as select id, email from users where active = 1;
    `,
  );
  try {
    const root = mkdtempSync(join(tmpdir(), "reylo-gen-mysql-"));
    writeFileSync(join(root, "package.json"), "{}");
    writeFileSync(join(root, ".reylo.yaml"), `direct_url: ${JSON.stringify(url)}\ngenerators:\n  dump: [${JSON.stringify(process.execPath)}, "gen.ts"]\n`);
    writeDumpGenerator(root, "gen.ts", "mysql-out.json");
    mkdirSync(join(root, "queries"), { recursive: true });
    writeFileSync(join(root, "queries", "user.sql"), "select id, email, status from users where id = :id\n");

    const run = reylo(root, ["generate"]);
    assert.equal(run.status, 0, run.err + run.out);
    const payload = JSON.parse(readFileSync(join(root, "mysql-out.json"), "utf8")) as GenerateParams;

    assert.equal(payload.dialect.name, "mysql");
    const users = payload.schema.tables.find((t) => t.name === "users")!;
    assert.equal(users.columns.find((c) => c.name === "id")?.generated, "auto_increment");
    assert.equal(users.columns.find((c) => c.name === "status")?.type.kind, "enum");
    assert.equal(users.columns.find((c) => c.name === "secret_code")?.type.kind, "text");
    const posts = payload.schema.tables.find((t) => t.name === "posts")!;
    assert.equal(posts.foreign_keys?.[0]?.on_delete, "cascade");
    const scoreChk = posts.checks?.find((c) => c.name === "posts_score_chk");
    assert.equal(scoreChk?.not_valid, true);
    const activeView = payload.schema.tables.find((t) => t.name === "active_users")!;
    assert.equal(activeView.kind, "view");
    assert.equal(activeView.comment, undefined);
    assert.equal(payload.schema.extras?.dialect, "mysql");
    assert.equal(payload.queries.length, 1);
    assert.equal(payload.queries[0]!.descriptor.result.cardinality, "at_most_one");
  } finally {
    await drop();
  }
});

test("SQL Server: reylo generate marks identity and rowversion columns as defaulted and readonly", { skip: sqlserverLive }, async () => {
  const { url, drop } = await sqlserverDatabase(
    "reylo_gen",
    `
    create table items (
      id bigint identity(1,1) primary key,
      rv rowversion not null,
      label nvarchar(100) not null
    );
    `,
  );
  try {
    const root = mkdtempSync(join(tmpdir(), "reylo-gen-mssql-"));
    writeFileSync(join(root, "package.json"), "{}");
    writeFileSync(join(root, ".reylo.yaml"), `direct_url: ${JSON.stringify(url)}\ngenerators:\n  dump: [${JSON.stringify(process.execPath)}, "gen.ts"]\n`);
    writeDumpGenerator(root, "gen.ts", "mssql-out.json");
    mkdirSync(join(root, "queries"), { recursive: true });
    writeFileSync(join(root, "queries", "item.sql"), "select id, rv, label from items where id = :id\n");

    const run = reylo(root, ["generate"]);
    assert.equal(run.status, 0, run.err + run.out);
    const payload = JSON.parse(readFileSync(join(root, "mssql-out.json"), "utf8")) as GenerateParams;

    assert.equal(payload.dialect.name, "sqlserver");
    const items = payload.schema.tables.find((t) => t.name === "items")!;
    const idCol = items.columns.find((c) => c.name === "id")!;
    assert.equal(idCol.generated, "identity_always");
    assert.equal(idCol.has_default, true);
    assert.equal(idCol.readonly, true);
    const rvCol = items.columns.find((c) => c.name === "rv")!;
    assert.equal(rvCol.type.kind, "bytes");
    assert.equal(rvCol.has_default, true);
    assert.equal(rvCol.readonly, true);
    assert.equal(payload.queries.length, 1);
  } finally {
    await drop();
  }
});
