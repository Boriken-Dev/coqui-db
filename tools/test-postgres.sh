#!/usr/bin/env bash
# Throwaway PostgreSQL servers for coqui-sql's tests.
#
#   test-postgres.sh start     start both servers and wait until they accept connections
#   test-postgres.sh url       print the plain server's location
#   test-postgres.sh tls-url   print the TLS-only server's location
#   test-postgres.sh stop      remove both containers and the certificates
#
# `coqui-sql-pg` listens in plain text on 55432. `coqui-sql-pg-tls` listens on 55433 and takes
# TLS only; its certificate for `localhost` is signed by a throwaway CA made here with openssl.
# The container engine is $COQUI_SQL_ENGINE (podman by default; docker works).
set -euo pipefail

engine="${COQUI_SQL_ENGINE:-podman}"
image="docker.io/library/postgres:17"
plain="coqui-sql-pg"
tls_name="coqui-sql-pg-tls"
plain_port=55432
tls_port=55433
password="coqui"
tls_dir="${TMPDIR:-/tmp}/coqui-sql-pg-tls"

make_certificates() {
  mkdir -p "$tls_dir"
  openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=coqui-sql test CA" \
    -keyout "$tls_dir/ca.key" -out "$tls_dir/ca.pem" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" \
    -keyout "$tls_dir/server.key" -out "$tls_dir/server.csr" 2>/dev/null
  printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' >"$tls_dir/ext.cnf"
  openssl x509 -req -in "$tls_dir/server.csr" -CA "$tls_dir/ca.pem" -CAkey "$tls_dir/ca.key" \
    -CAcreateserial -days 1 -out "$tls_dir/server.pem" -extfile "$tls_dir/ext.cnf" 2>/dev/null
  printf 'local all all trust\nhostssl all all 0.0.0.0/0 scram-sha-256\nhostssl all all ::/0 scram-sha-256\n' >"$tls_dir/pg_hba.conf"
  chmod 644 "$tls_dir/server.key" "$tls_dir/server.pem" "$tls_dir/pg_hba.conf" "$tls_dir/ca.pem"
}

wait_ready() {
  local name="$1"
  for _ in $(seq 1 90); do
    if "$engine" exec "$name" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "$name did not become ready" >&2
  return 1
}

start() {
  stop
  make_certificates
  "$engine" run -d --name "$plain" -e POSTGRES_PASSWORD="$password" \
    -p "$plain_port:5432" "$image" -c max_connections=300 >/dev/null
  # The server reads its key as the postgres user, which must own it with mode 0600: the
  # container starts as root, so it installs its own copy of each file before the server runs.
  "$engine" run -d --name "$tls_name" -e POSTGRES_PASSWORD="$password" \
    -p "$tls_port:5432" -v "$tls_dir:/tls:ro" --entrypoint bash "$image" -c '
      set -e
      install -d -o postgres -g postgres -m 700 /var/lib/postgresql-tls
      install -o postgres -g postgres -m 600 /tls/server.key /var/lib/postgresql-tls/server.key
      install -o postgres -g postgres -m 644 /tls/server.pem /var/lib/postgresql-tls/server.pem
      install -o postgres -g postgres -m 644 /tls/pg_hba.conf /var/lib/postgresql-tls/pg_hba.conf
      exec docker-entrypoint.sh postgres -c ssl=on -c max_connections=300 \
        -c ssl_cert_file=/var/lib/postgresql-tls/server.pem \
        -c ssl_key_file=/var/lib/postgresql-tls/server.key \
        -c hba_file=/var/lib/postgresql-tls/pg_hba.conf' >/dev/null
  wait_ready "$plain"
  wait_ready "$tls_name"
  echo "plain: $(plain_url)"
  echo "tls:   $(tls_url)"
}

plain_url() {
  echo "postgres://postgres:$password@127.0.0.1:$plain_port/postgres?sslmode=disable"
}

tls_url() {
  echo "postgres://postgres:$password@localhost:$tls_port/postgres?sslrootcert=$tls_dir/ca.pem"
}

stop() {
  "$engine" rm -f "$plain" "$tls_name" >/dev/null 2>&1 || true
  if [ -n "$tls_dir" ] && [ -d "$tls_dir" ]; then
    rm -rf "${TMPDIR:-/tmp}/coqui-sql-pg-tls"
  fi
}

case "${1:-}" in
  start) start ;;
  url) plain_url ;;
  tls-url) tls_url ;;
  stop) stop ;;
  *)
    echo "usage: $0 {start|url|tls-url|stop}" >&2
    exit 2
    ;;
esac
