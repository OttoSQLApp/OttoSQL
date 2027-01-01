# What's new in OttoSQL

Each version's changes, the newest first. OttoSQL shows these under What's new, and each release on
GitHub carries its own.

## 0.5.1 (2027-01-01)

- Autocomplete offers what can come right after a table's name, such as WHERE, JOIN and ORDER BY. Press Tab to take the first. Enter is still a new line, so a short name you give the table stays as you typed it.
- Tables, and functions made in your database, are offered even when you start typing one before OttoSQL has finished reading the lists of them.

## 0.5.0 (2027-01-01)

- The first version: a database client for PostgreSQL, MySQL, MariaDB, SQLite, DuckDB and ClickHouse, on macOS, Windows and Linux.
- Ask Otto in plain words. It writes queries and filters, and explains or optimises SQL, using your own AI key or a model on your computer. It sees your schema, never your rows.
- Edit, add and delete rows, and change a table's structure. Each change waits until you've seen its SQL and pressed Commit.
- Browse tables of half a million rows without slowing down. Sort from a column's header, and filter with the Where bar.
- Write SQL in query tabs, with autocomplete from your schema, results for each statement, and a history of what ran.
- See which tables point at a table, and which it points at, in its Relations view.
- Import CSV and TSV files, with every row checked first. Export CSV, JSON, SQL and Markdown.
- Connect over TLS or SSH, or by pasting a connection URL. Passwords and AI keys are saved encrypted.
- OttoSQL looks for new versions once a day and updates itself. Settings → Updates turns that off.
