# Contributing to Reylo

Reylo is the thinnest layer over SQL that lets a project import a `.sql` file and run it with complete type safety. This guide covers what Reylo is meant to be, which changes it takes, and how to report a bug or open a pull request. [AGENTS.md](./AGENTS.md) has the rest: where everything lives, setup, recipes for the usual changes, and the checks CI runs.

## What Reylo is

Each of these principles decides some proposals before any code is read.

- **SQL first.** Every type comes from the database: its declared types, its constraints, its catalog and the statement itself. The project file, `.reylo.yaml`, holds no schema information, so it never maps a table or a column to a type, overrides one, or annotates one. Where the schema can't say something, the answer is a declared type, a constraint or a cast in the statement.
- **Only what the database enforces.** A constraint the database doesn't enforce never reaches the types. A column's meaning by convention, such as Unix time in an integer or an enum kept in application code, is not typed. SQLite enforces a declared type only in a STRICT table, so Reylo doesn't model the other kinds of value a table without STRICT lets in.
- **The database's word stands.** When the database states a fact (a declared type, NOT NULL, a key, the DISTINCT it applied, the type a server reports for a column), Reylo reports it as stated. It doesn't second-guess that fact through how a driver, JSON or JavaScript later reads the values. How each database writes values inside JSON is the database's own fact too, and Reylo reflects it exactly.
- **Reylo adds only its own syntax.** Named placeholders, `::type` casts on dialects without `::`, and `::rows(…)` and `::row(…)` are the whole of it, and each is expanded within its own text. Plain SQL goes to the database as written. Reylo never recognizes a pattern in plain SQL and rewrites it, and never rewrites SQL to suit a driver.
- **One name, whatever the count.** A field, a key or an export keeps one name whether it holds one thing or several. Only the shape of its value changes.

## Which changes Reylo takes

A change earns its place by what it does for queries real projects write, weighed against what users pay for it in size, speed and precision.

- **Real queries first.** A fix for SQL people write is welcome, and so is one for a pattern a common extension's catalog holds. A case that needs a schema built to trip a rule, extreme scale, or values nobody stores is declined, however correct and well tested the fix is.
- **Cheap edge cases are fine.** An edge case handled in a few lines, with no new concept, is worth taking.
- **Loose and right beats precise and complex.** Where the exact rule is complex, Reylo types what is always true: nullable, or any number of rows.
- **Inference reads, it doesn't simulate.** Reylo reads SQL the database holds (the statement, views, SQL function bodies, enforced CHECKs) with one rule per construct. It doesn't evaluate expressions in an interpreter of its own, work out what a trigger or a rule does to values, follow a written value into other columns, prepare fragments of a statement to probe the server, or let a word found by scanning the SQL text change what it does.
- **Unreasonable SQL gets an error.** Reylo refuses some shapes outright rather than carry the complexity of supporting them, as it refuses a parameter used more than once. The error says how to rewrite the statement.
- **Refusing beats guessing.** Where Reylo can't tell what's right, it refuses and says why. A case whose worst outcome is that refusal, or harm the next step undoes, doesn't call for a new mechanism, least of all new state stored in users' databases.
- **A database's own bug is the database's.** Reylo reports what the server states, and the dialect's page on [reylo.dev](https://reylo.dev/docs) lists the limit. A workaround is taken only when it's small and rewrites no SQL.
- **Unusual values pass through.** A value only a row holds, such as -0 or a year past 9999, comes back from `.run()` as the driver returned it. The types describe ordinary rows, and Reylo adds no check for such values to every app's bundle.
- **A crash is always a bug.** A crash, a stack overflow, running out of memory or an analysis that runs away is a bug however unlikely the input, and the fix is an error, never a crash.
- **Cost counts.** A new concept in the engine, package size, whether code tree-shakes, speed, and precision lost on ordinary queries all weigh against a change. The test suite and the soundness oracle may be as thorough as they need to be.

Open an issue and wait for a maintainer before writing a pull request that:

- adds a new concept to the engine, such as a module, an evaluator or a new kind of type
- makes Reylo ask the database anything more for a statement
- changes the public API
- changes the type descriptor format in [`spec/`](./spec)
- adds a key to the project file, or changes what one means
- widens what Reylo covers

## Reporting a bug

A report is judged by whether real projects hit it. Include:

- the statement, and the smallest schema it needs
- what Reylo infers or returns, and what the database returns
- the database and its version, and Reylo's version
- where the statement comes from: an application, a test, or a generator

A statement found by a generator is welcome when it's one people write.

## Opening a pull request

[AGENTS.md](./AGENTS.md) has the setup, the recipe for each kind of change and the commit format. A pull request carries one change, with its tests, and updates the docs and the agent skill in [`skills/`](./skills) where users would notice it.

A fix covers the rule the bug broke, not only the reported case:

- the same construct in each other dialect, and the sibling functions and code paths
- related bugs a search of the code and the open issues turns up
- the structural change that ends the bug's whole category, where it's sound and bounded: one source of truth in place of copies that drift, a type that refuses the wrong value, a test that covers the whole class

## How a contribution is decided

A maintainer decides each outside contribution. An outside pull request merges only once a maintainer has said yes to it, and a maintainer says whether a fix is wanted before one is written for an outside issue.

The first question is whether Reylo is better for carrying the change for good. Correct, tested and green isn't enough. A pull request is closed when:

- the problem isn't real on `main`, or no real query or project would hit it
- what it adds is out of proportion to what it buys, in size, speed or precision
- it makes a call that's a maintainer's: a new feature, a public API, a dependency, a project file key, the type descriptor format, behavior users would notice
- the bug is real but the approach is wrong, in which case a maintainer fixes it another way
- its claims don't hold when reproduced
- it changes CI, the workflows, the release or the build scripts beyond what the fix needs

Maintainers push changes to a contributor's branch rather than ask for them, and closing a pull request is as ordinary an outcome as merging one. The reason is given in a sentence. A change that landed and later turns out not to fit the principles above is reverted or simplified the same way, with its reason on its pull request or issue.
