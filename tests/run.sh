#!/usr/bin/env bash
# Runs all tests, with a Postgres server that exists only while they run.
#
# Usage: tests/run.sh [VERSION] [ARGUMENTS FOR THE TEST PROGRAM]
#
# VERSION is a PostgreSQL version installed by Debian or Ubuntu packages, such as 16. Without it,
# the server that `pg_config` belongs to is used. PostGIS and openssl are also needed.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${1:-}" =~ ^[0-9]+$ ]]; then
    bin=/usr/lib/postgresql/$1/bin
    shift
else
    bin=$(pg_config --bindir)
fi
server=$PWD/target/test-server
tls=$PWD/target/test-tls

# Built first, so that a build error does not cost a server start.
cargo test --release --no-run

rm -rf "$server" "$tls"
mkdir -p "$tls"
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=jumbo test authority" \
    -keyout "$tls/ca.key" -out "$tls/ca.crt" 2>/dev/null
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=another authority" \
    -keyout "$tls/other.key" -out "$tls/other.crt" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" \
    -keyout "$tls/server.key" -out "$tls/server.csr" 2>/dev/null
openssl x509 -req -in "$tls/server.csr" -CA "$tls/ca.crt" -CAkey "$tls/ca.key" -CAcreateserial \
    -days 2 -out "$tls/server.crt" 2>/dev/null \
    -extfile <(printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n')
chmod 600 "$tls/server.key"

"$bin/initdb" -D "$server" -U jumbo -A scram-sha-256 --pwfile=<(echo jumbo) \
    -E UTF8 --locale=C >/dev/null
cat >>"$server/postgresql.conf" <<CONF
listen_addresses = '127.0.0.1'
port = 54329
unix_socket_directories = ''
fsync = off
ssl = on
ssl_cert_file = '$tls/server.crt'
ssl_key_file = '$tls/server.key'
CONF
"$bin/pg_ctl" -D "$server" -l "$server/log" -w start >/dev/null
trap '"$bin/pg_ctl" -D "$server" -m immediate stop >/dev/null' EXIT

PGPASSWORD=jumbo "$bin/psql" -qX -h 127.0.0.1 -p 54329 -U jumbo -d postgres \
    -c "CREATE DATABASE jumbo" -c "\c jumbo" -c "CREATE EXTENSION postgis"

echo "Testing with $("$bin/postgres" --version)"
cargo test --release
cargo test --release --test database -- "$@"
