// A live check of Reylo on Aurora DSQL: the queries in ../queries are typed against the cluster
// DATABASE_URL names, then run with pg over a pool whose password is a fresh IAM token.
import assert from "node:assert/strict";
import { DsqlSigner } from "@aws-sdk/dsql-signer";
import pg from "pg";
import addBook from "../queries/add_book.sql";
import booksByAuthor from "../queries/books_by_author.sql";
import createAuthor from "../queries/create_author.sql";

const url = new URL(process.env.DATABASE_URL ?? "");
const hostname = url.hostname;
const region = hostname.split(".")[2];
const signer = new DsqlSigner({ hostname, region });

const pool = new pg.Pool({
  host: hostname,
  user: "admin",
  database: "postgres",
  ssl: true,
  // A token lasts 15 minutes, and a new connection signs a new one.
  password: () => signer.getDbConnectAdminAuthToken(),
});

const email = `ada-${Date.now()}@example.com`;
const author = await createAuthor.run(pool, { email, profile: { bio: "First programmer" } });
assert.equal(author.email, email);
assert.ok(!Number.isNaN(Date.parse(author.joined_at)));
await addBook.run(pool, { author_id: author.id, title: "Notes", price: "12.50", published: "1843-09-01" });
const books = await booksByAuthor.run(pool, { email });
assert.equal(books.length, 1);
assert.equal(books[0].title, "Notes");
assert.equal(books[0].price, "12.50");
assert.deepEqual(books[0].profile, { bio: "First programmer" });
await pool.query("delete from books where author_id = $1", [author.id]);
await pool.query("delete from authors where id = $1", [author.id]);
await pool.end();
console.log("ok: typed and ran 3 queries on Aurora DSQL");
