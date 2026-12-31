#!/bin/sh
# ClickHouse servers for the tests (src/db/clickhouse_driver/tests): the newest, and the oldest
# OttoSQL works with. Each answers in the clear and over TLS, with a certificate of our own.
#
#   scripts/clickhouse-test-env.sh up <folder>   makes the certificate in <folder> and starts both
#   scripts/clickhouse-test-env.sh env <folder>  prints the variables that name them to the tests
#   scripts/clickhouse-test-env.sh down          stops and removes both, with what's in them
#
# `task clickhouse-up`, `task clickhouse-test` and `task clickhouse-down` do all this, in
# target/clickhouse-test-certs.
set -eu

NEW=26.12
OLD=26.3

down() {
    docker rm -f -v dbsql-clickhouse dbsql-clickhouse26 >/dev/null 2>&1 || true
}

# start <name> <version> <port> <TLS port> <port of its own protocol>
start() {
    docker run -d --name "$1" --memory 3g --ulimit nofile=262144:262144 \
        -p "127.0.0.1:$3:8123" -p "127.0.0.1:$4:8443" -p "127.0.0.1:$5:9000" \
        -e CLICKHOUSE_USER=root -e CLICKHOUSE_PASSWORD=dbsql-test -e CLICKHOUSE_DB=dbsql_test \
        -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 \
        -v "$certs/server.crt:/etc/clickhouse-server/tls/server.crt:ro" \
        -v "$certs/server.key:/etc/clickhouse-server/tls/server.key:ro" \
        -v "$certs/https.xml:/etc/clickhouse-server/config.d/https.xml:ro" \
        "clickhouse/clickhouse-server:$2" >/dev/null
}

up() {
    mkdir -p "$1"
    # Without CDPATH, or a cd it finds the folder through prints the folder too.
    certs=$(CDPATH= cd -- "$1" && pwd)
    if [ ! -f "$certs/server.crt" ]; then
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
            -subj "/CN=OttoSQL's tests" -keyout "$certs/ca.key" -out "$certs/ca.crt" 2>/dev/null
        openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=localhost" \
            -keyout "$certs/server.key" -out "$certs/server.csr" 2>/dev/null
        printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n' >"$certs/server.ext"
        openssl x509 -req -in "$certs/server.csr" -CA "$certs/ca.crt" -CAkey "$certs/ca.key" \
            -CAcreateserial -days 3650 -extfile "$certs/server.ext" -out "$certs/server.crt" 2>/dev/null
        # The server reads it as a user of its own.
        chmod 644 "$certs/server.key"
    fi
    cat >"$certs/https.xml" <<'XML'
<clickhouse>
    <https_port>8443</https_port>
    <openSSL>
        <server>
            <certificateFile>/etc/clickhouse-server/tls/server.crt</certificateFile>
            <privateKeyFile>/etc/clickhouse-server/tls/server.key</privateKeyFile>
            <verificationMode>none</verificationMode>
        </server>
    </openSSL>
</clickhouse>
XML
    "$(dirname "$0")/fetch-images.sh" "clickhouse/clickhouse-server:$NEW" "clickhouse/clickhouse-server:$OLD"
    down
    start dbsql-clickhouse "$NEW" 8123 8443 9000
    start dbsql-clickhouse26 "$OLD" 8124 8444 9001

    # Ready when each answers, not just when each has started.
    tries=0
    until docker exec dbsql-clickhouse clickhouse-client --password dbsql-test -u root -q 'SELECT 1' >/dev/null 2>&1 &&
        docker exec dbsql-clickhouse26 clickhouse-client --password dbsql-test -u root -q 'SELECT 1' >/dev/null 2>&1; do
        tries=$((tries + 1))
        [ "$tries" -lt 120 ] || { echo "They didn't come up in time." >&2; exit 1; }
        sleep 1
    done
    cat <<READY
Ready: user root, password dbsql-test, database dbsql_test
  $NEW at 127.0.0.1:8123, or 8443 with TLS
  $OLD at 127.0.0.1:8124, or 8444 with TLS
For the tests:
READY
    env_lines "$certs" | sed 's/^/  /'
}

env_lines() {
    cat <<VARS
OTTOSQL_TEST_CLICKHOUSE=root:dbsql-test@127.0.0.1:8123/dbsql_test
OTTOSQL_TEST_CLICKHOUSE_OLDEST=root:dbsql-test@127.0.0.1:8124/dbsql_test
OTTOSQL_TEST_CLICKHOUSE_TLS=$1
VARS
}

case "${1:-}" in
    up) up "${2:?which folder for the certificate?}" ;;
    env) env_lines "${2:?which folder is the certificate in?}" ;;
    down) down ;;
    *) echo "usage: $0 up <folder> | env <folder> | down" >&2; exit 2 ;;
esac
