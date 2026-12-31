#!/bin/sh
# PostgreSQL, MySQL and MariaDB servers for the tests, new each time, in Docker, each with a small
# made-up shop in it for the tests that read whatever's there (scripts/database-test-env/). Nothing
# else is touched: they have names and ports of their own. ClickHouse's, which need a certificate,
# come from scripts/clickhouse-test-env.sh.
#
#   scripts/database-test-env.sh up      starts them, new, and waits until each answers
#   scripts/database-test-env.sh env     prints the variables that name them to the tests
#   scripts/database-test-env.sh down    stops and removes them, with what's in them
#
# `task servers-up`, `task servers-test` and `task servers-down` do all this, and GitHub's Linux
# run does it too (.github/workflows/ci.yml).
set -eu

here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
shop=$here/database-test-env

PG=ottosql-test-pg PG_PORT=15432
MYSQL=ottosql-test-mysql MYSQL_PORT=13306
MARIADB=ottosql-test-mariadb MARIADB_PORT=13307

down() {
    docker rm -f -v "$PG" "$MYSQL" "$MARIADB" >/dev/null 2>&1 || true
}

# ready <name> <command that asks it something over the network>: each starts a private server
# first, to set itself up, which only answers inside.
ready() {
    name=$1
    shift
    tries=0
    until docker exec "$name" "$@" >/dev/null 2>&1; do
        tries=$((tries + 1))
        [ "$tries" -lt 120 ] || {
            echo "$name didn't come up in time. The last it said:" >&2
            docker logs --tail 20 "$name" >&2
            exit 1
        }
        sleep 1
    done
}

up() {
    "$here/fetch-images.sh" postgres:18 mysql:8.4 mariadb:11.8
    down
    docker run -d --name "$PG" -p "127.0.0.1:$PG_PORT:5432" \
        -e POSTGRES_PASSWORD=dbsql-test -e POSTGRES_DB=dbsql_test postgres:18 >/dev/null
    docker run -d --name "$MYSQL" -p "127.0.0.1:$MYSQL_PORT:3306" \
        -e MYSQL_ROOT_PASSWORD=dbsql-test -e MYSQL_DATABASE=dbsql_test mysql:8.4 >/dev/null
    docker run -d --name "$MARIADB" -p "127.0.0.1:$MARIADB_PORT:3306" \
        -e MARIADB_ROOT_PASSWORD=dbsql-test -e MARIADB_DATABASE=dbsql_test mariadb:11.8 >/dev/null
    ready "$PG" psql -h 127.0.0.1 -U postgres -d dbsql_test -c 'SELECT 1'
    ready "$MYSQL" mysql -h 127.0.0.1 -uroot -pdbsql-test dbsql_test -e 'SELECT 1'
    ready "$MARIADB" mariadb -h 127.0.0.1 -uroot -pdbsql-test dbsql_test -e 'SELECT 1'

    # PostgreSQL's in a database of its own: some of the tests that write look at all of theirs.
    docker exec "$PG" createdb -U postgres shop
    docker exec -i "$PG" psql -q -v ON_ERROR_STOP=1 -U postgres -d shop <"$shop/postgres.sql"
    docker exec -i -e MYSQL_PWD=dbsql-test "$MYSQL" \
        mysql --default-character-set=utf8mb4 -uroot dbsql_test <"$shop/mysql.sql"
    docker exec -i -e MYSQL_PWD=dbsql-test "$MARIADB" \
        mariadb --default-character-set=utf8mb4 -uroot dbsql_test <"$shop/mysql.sql"
}

# As NAME=value lines, which a shell's export and GitHub's $GITHUB_ENV both take. The tests that
# only read PostgreSQL have a variable of their own, as they may be run on a server with real data.
env_lines() {
    cat <<VARS
OTTOSQL_TEST_WRITE=1
OTTOSQL_TEST_PG=postgres:dbsql-test@127.0.0.1:$PG_PORT/shop
OTTOSQL_TEST_PG_WRITE=postgres:dbsql-test@127.0.0.1:$PG_PORT/dbsql_test
OTTOSQL_TEST_MYSQL=root:dbsql-test@127.0.0.1:$MYSQL_PORT/dbsql_test
OTTOSQL_TEST_MARIADB=root:dbsql-test@127.0.0.1:$MARIADB_PORT/dbsql_test
VARS
}

case "${1:-}" in
    up) up ;;
    env) env_lines ;;
    down) down ;;
    *) echo "usage: $0 up | env | down" >&2; exit 2 ;;
esac
