# DuckDB's licences

OttoSQL links DuckDB as its makers built it (`scripts/duckdb.sh`), so cargo-about sees only the
crates around it. The licence of DuckDB itself, and of each piece of other people's code inside that
library, is here, one text to a file. The first lines of a file, up to an empty one, say what it's the
licence of: `name | address`.

`VERSION` is the DuckDB they were gathered for. `scripts/notices.sh` stops when that isn't the one
`scripts/duckdb.sh` fetches. For a new version, with its source beside its libraries:

1. Go through `third_party/` for what's new, gone or under other terms. Only what's in the libraries
   counts: `strings` on them finds each one's namespace (`duckdb_zstd`, `duckdb_re2` and so on).
   Left out for 2.0.1, as they're in no library OttoSQL links: Brotli, LZ4, Parquet, Snappy and Thrift
   (the Parquet extension's), httplib, Catch and the IMDB schema.
2. Search `src/`, `extension/core_functions`, `extension/json` and `extension/icu` for `copyright`,
   `license`, `adapted from` and `taken from`: the ALP, Arrow, robin-hood-hashing, uint128_t, base64
   and PostgreSQL notices come from there.
3. Look at `extension/icu/README.md`. Since 2.0 there's no ICU inside, only Unicode's data.
4. Write the version in `VERSION`, and run `task notices`.
