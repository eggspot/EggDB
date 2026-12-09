#!/usr/bin/env bash
set -euo pipefail

usage="usage: scripts/ldap/check.sh <eggdb binary> <work directory>

Checks EggDB's ldap rules (D185, D802) against a real OpenLDAP directory listening on LDAP_URL
(default ldap://127.0.0.1:1389), with the users alice and bob under LDAP_USERS_DN (default
ou=users,dc=example,dc=org), whose passwords are ALICE_PASSWORD and BOB_PASSWORD, and an admin
LDAP_ADMIN_DN with LDAP_ADMIN_PASSWORD for searches. It serves a new database over TLS
(--tls-self-signed, since an ldap rule takes the password in clear text) with a rule file that
signs alice in by a simple bind to her DN and bob by search-and-bind, then connects with psql:
each must log in with the directory's password, and fail with a wrong one.

When LDAP_CA names the PEM of the authority that signed the directory's certificate, it runs the
same logins again over StartTLS on LDAP_URL (starttls=1, D802), and over LDAPS on LDAPS_URL when
that is set (such as ldaps://localhost:1636); then over StartTLS with an authority of its own that
did not sign the directory's certificate, where no login may succeed. REQUIRE_LDAP_TLS=1 makes a
missing LDAP_CA a failure.

PSQL names the psql command (default psql)."

[ $# -eq 2 ] || { echo "$usage" >&2; exit 2; }
eggdb=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
work=$2
mkdir -p "$work"
work=$(cd "$work" && pwd)
psql=${PSQL:-psql}
ldap_url=${LDAP_URL:-ldap://127.0.0.1:1389}
users_dn=${LDAP_USERS_DN:-ou=users,dc=example,dc=org}
admin_dn=${LDAP_ADMIN_DN:-cn=admin,dc=example,dc=org}
: "${LDAP_ADMIN_PASSWORD:?LDAP_ADMIN_PASSWORD must name the password of the directory admin}"
: "${ALICE_PASSWORD:?ALICE_PASSWORD must name the directory password of alice}"
: "${BOB_PASSWORD:?BOB_PASSWORD must name the directory password of bob}"
password=ldap-check-server-password
server_pid=

fail() {
  echo "ldap check FAILED: $*" >&2
  [ -f "$work/serve.err" ] && sed 's/^/  serve: /' "$work/serve.err" >&2
  exit 1
}
trap '[ -n "$server_pid" ] && kill -TERM "$server_pid" 2> /dev/null || true' EXIT

printf '%s\n' "$password" > "$work/password.txt"
rm -f "$work/ldap.db"
"$eggdb" create "$work/ldap.db" > /dev/null || fail "eggdb create failed"
"$eggdb" sql "$work/ldap.db" -c "CREATE ROLE alice LOGIN; CREATE ROLE bob LOGIN" > "$work/roles.out" 2>&1 ||
  fail "CREATE ROLE: $(cat "$work/roles.out")"

start_server() {
  "$eggdb" serve "$work/ldap.db" --listen 127.0.0.1:0 --password-file "$work/password.txt" --database ldap \
    --tls-self-signed --auth-rules "$work/auth.rules" > "$work/serve.out" 2> "$work/serve.err" &
  server_pid=$!
  for _ in $(seq 1 100); do
    [ -s "$work/serve.out" ] && break
    sleep 0.1
  done
  port=$(sed -n 's/.*"port":\([0-9]*\).*/\1/p' "$work/serve.out" | head -n 1)
  [ -n "$port" ] || fail "eggdb serve printed no port: $(cat "$work/serve.out")"
}

stop_server() {
  if [ -n "$server_pid" ]; then
    kill -TERM "$server_pid" 2> /dev/null || true
    wait "$server_pid" 2> /dev/null || true
    server_pid=
  fi
}

login() {
  local user=$1 secret=$2
  PGPASSWORD=$secret "$psql" "host=127.0.0.1 port=$port dbname=ldap user=$user sslmode=require" -X -A -t \
    -c 'SELECT current_user' 2> "$work/$user.err"
}

secret_of() {
  case "$1" in
    alice) printf '%s' "$ALICE_PASSWORD" ;;
    *) printf '%s' "$BOB_PASSWORD" ;;
  esac
}

check_logins() {
  local label=$1 server=$2 options=$3
  cat > "$work/auth.rules" <<RULES
alice ldap server=$server prefix=cn= suffix=,$users_dn $options
bob ldap server=$server basedn=$users_dn search_attribute=cn bind_dn=$admin_dn bind_password=$LDAP_ADMIN_PASSWORD $options
RULES
  start_server
  for user in alice bob; do
    answer=$(login "$user" "$(secret_of "$user")") ||
      fail "$label: $user could not log in with the directory's password: $(cat "$work/$user.err")"
    [ "$answer" = "$user" ] || fail "$label: $user logged in as '$answer'"
    if login "$user" "not-the-password" > /dev/null; then
      fail "$label: $user logged in with a wrong password"
    fi
  done
  stop_server
}

check_refused() {
  local label=$1 server=$2 options=$3
  cat > "$work/auth.rules" <<RULES
alice ldap server=$server prefix=cn= suffix=,$users_dn $options
bob ldap server=$server basedn=$users_dn search_attribute=cn bind_dn=$admin_dn bind_password=$LDAP_ADMIN_PASSWORD $options
RULES
  start_server
  for user in alice bob; do
    if login "$user" "$(secret_of "$user")" > /dev/null; then
      fail "$label: $user logged in though the directory's certificate does not chain to the authority"
    fi
  done
  stop_server
}

checked="a simple bind and a search-and-bind"
check_logins "plain LDAP" "$ldap_url" ""
if [ -n "${LDAP_CA:-}" ]; then
  check_logins "StartTLS" "$ldap_url" "starttls=1 ca=$LDAP_CA"
  checked="$checked, over plain LDAP and StartTLS"
  if [ -n "${LDAPS_URL:-}" ]; then
    check_logins "LDAPS" "$LDAPS_URL" "ca=$LDAP_CA"
    checked="$checked and LDAPS"
  fi
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$work/other-ca.key" \
    -out "$work/other-ca.pem" -subj "/CN=not the directory's authority" -days 2 2> /dev/null ||
    fail "openssl could not make the other authority"
  check_refused "StartTLS with another authority" "$ldap_url" "starttls=1 ca=$work/other-ca.pem"
  checked="$checked, refusing a directory whose certificate another authority signed"
elif [ -n "${REQUIRE_LDAP_TLS:-}" ]; then
  fail "LDAP_CA names no authority, so StartTLS and LDAPS were not checked"
fi
echo "ldap check passed: $checked signed alice and bob in"
