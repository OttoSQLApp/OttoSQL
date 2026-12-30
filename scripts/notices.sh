#!/bin/sh
# Writes THIRD-PARTY-NOTICES.html, which the release builds ship beside the program: the licence
# of every crate the program is built from, found by cargo-about (its accepted licences and the
# systems it looks at are in scripts/notices/about.toml, the page in scripts/notices/notices.hbs),
# of DuckDB's ready-made library and what's inside it, which no crate names
# (scripts/notices/duckdb/*.txt), and of the fonts it bundles (assets/fonts/LICENSE-*.txt). A crate
# under a licence about.toml doesn't accept stops it, as does one whose licence can't be found, and
# as does a DuckDB whose licences weren't gathered yet (scripts/notices/duckdb/README.md).
#
#   scripts/notices.sh <file.html>        (or: task notices)
#
# Needs cargo-about 0.9 (cargo install --locked cargo-about --features cli): the one on PATH, or
# the one $CARGO_ABOUT names.
set -eu

[ $# -eq 1 ] || { echo "usage: $0 <file.html>" >&2; exit 2; }
out=$1
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
about=${CARGO_ABOUT:-cargo-about}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -1)

# DuckDB's licences are gathered by hand, for one version of it.
linked=$(sed -n 's/^VERSION=//p' "$root/scripts/duckdb.sh")
gathered=$(cat "$root/scripts/notices/duckdb/VERSION")
[ -n "$linked" ] && [ "$linked" = "$gathered" ] || {
  echo "scripts/duckdb.sh links DuckDB $linked, and the licences here are $gathered's:" >&2
  echo "gather them again as scripts/notices/duckdb/README.md says." >&2
  exit 1
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A text, as a page shows it.
escaped() { sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' "$@"; }

"$about" generate --locked --fail -m "$root/Cargo.toml" -c "$root/scripts/notices/about.toml" \
  -o "$work/crates.html" "$root/scripts/notices/notices.hbs"

# The fonts, each licence as it came with them, where the page marks their place.
for licence in "$root"/assets/fonts/LICENSE-*.txt; do
  key=$(basename "$licence" .txt | sed 's/^LICENSE-//')
  case $key in
    IBMPlex) name="IBM Plex Sans and IBM Plex Mono" ;;
    JetBrainsMono) name="JetBrains Mono" ;;
    *) name=$key ;;
  esac
  printf '<h3 id="font-%s">%s</h3>\n<pre>' "$key" "$name"
  escaped "$licence"
  printf '</pre>\n'
done > "$work/fonts.html"

# DuckDB first, then what's inside it. Each file starts with what it's the licence of, a line each
# (name | address) up to an empty one.
for licence in "$root/scripts/notices/duckdb/duckdb.txt" "$root"/scripts/notices/duckdb/*.txt; do
  [ "$licence" != "$root/scripts/notices/duckdb/duckdb.txt" ] || [ ! -s "$work/duckdb.html" ] || continue
  {
    printf '<ul class="used-by">\n'
    sed '/^$/,$d' "$licence" | escaped | sed 's/^\(.*\) | \(.*\)$/  <li><a href="\2">\1<\/a><\/li>/'
    printf '</ul>\n<pre>'
    sed '1,/^$/d' "$licence" | escaped
    printf '</pre>\n'
  } >> "$work/duckdb.html"
done

for place in FONTS DUCKDB; do
  [ "$(grep -c "^<!-- $place -->\$" "$work/crates.html")" = 1 ] \
    || { echo "scripts/notices/notices.hbs has no <!-- $place --> line" >&2; exit 1; }
done
mkdir -p "$(dirname -- "$out")"
awk -v fonts="$work/fonts.html" -v duckdb="$work/duckdb.html" '
  $0 == "<!-- FONTS -->" { while ((getline line < fonts) > 0) print line; next }
  $0 == "<!-- DUCKDB -->" { while ((getline line < duckdb) > 0) print line; next }
  { print }
' "$work/crates.html" | sed -e "s/@VERSION@/$version/g" -e "s/@DUCKDB@/${linked#v}/g" > "$out"
echo "Wrote $out: $(grep -c '<pre>' "$out") licence texts."
