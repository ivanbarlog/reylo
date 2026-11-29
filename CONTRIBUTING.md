# Contributing to Reylo

Reylo is the thinnest layer over SQL that lets a project import a `.sql` file and run it with complete type safety. This guide covers what Reylo is meant to be, which changes it takes, and how to report a bug or open a pull request. [AGENTS.md](./AGENTS.md) has the rest: where everything lives, setup, recipes for the usual changes, and the checks CI runs.

## What Reylo is

Each of these principles decides some proposals before any code is read.

- **SQL first.** Every type comes from the database: its declared types, its constraints, its catalog and the statement itself. The project file, `.reylo.yaml`, holds no schema information, so it never maps a table or a column to a type, overrides one, or annotates one. Where the schema can't say something, the answer is a declared type, a constraint or a cast in the statement.
- **Only what the database enforces.** A constraint the database doesn't enforce never reaches the types. A column's meaning by convention, such as Unix time in an integer or an enum kept in application code, is not typed.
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

Maintainers push changes to a contributor's branch rather than ask for them, and closing a pull request is as ordinary an outcome as merging one. A correct, green change that doesn't fit the principles above is closed, and the reason is given in a sentence.
