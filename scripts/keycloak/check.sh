#!/usr/bin/env bash
set -euo pipefail

usage="usage: scripts/keycloak/check.sh <eggdb binary> <work directory>

Checks EggDB's saml and jwt rules (D1188, D801) against a real Keycloak at KEYCLOAK_URL (default
http://localhost:8080) whose admin is KEYCLOAK_ADMIN with KEYCLOAK_ADMIN_PASSWORD. Through
Keycloak's admin API it makes a realm with the users erin and frank, a SAML client for EggDB that
signs its assertions, and an OpenID Connect client whose access tokens name EggDB as audience.
Then it serves a new database with --rest-listen on REST_PORT (default 18181) and a rule file
that signs erin in by SAML and frank by a Keycloak access token, and checks:
- erin's browser sign-in, driven with curl from /auth/saml/login through Keycloak's login form to
  /auth/saml/acs, gives a one-time ticket that logs psql in as erin, once only;
- the same SAML response with its NameID changed to mallory, with an unsigned assertion for
  mallory put before the signed one, and with the signed one moved into Extensions behind an
  unsigned one, is each refused;
- frank's access token logs psql in as frank, and the token with its user claim changed to
  mallory is refused.

PSQL names the psql command (default psql) and PYTHON a Python 3 (default python3)."

[ $# -eq 2 ] || { echo "$usage" >&2; exit 2; }
eggdb=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
work=$2
mkdir -p "$work"
work=$(cd "$work" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
psql=${PSQL:-psql}
python=${PYTHON:-python3}
keycloak=${KEYCLOAK_URL:-http://localhost:8080}
admin=${KEYCLOAK_ADMIN:-admin}
: "${KEYCLOAK_ADMIN_PASSWORD:?KEYCLOAK_ADMIN_PASSWORD must name the password of the Keycloak admin}"
rest_port=${REST_PORT:-18181}
realm=eggdb
realm_url="$keycloak/realms/$realm"
acs="http://127.0.0.1:$rest_port/auth/saml/acs"
erin_password=erin-keycloak-password
frank_password=frank-keycloak-password
password=keycloak-check-server-password
server_pid=

fail() {
  echo "keycloak check FAILED: $*" >&2
  [ -f "$work/serve.err" ] && sed 's/^/  serve: /' "$work/serve.err" >&2
  exit 1
}
trap '[ -n "$server_pid" ] && kill -TERM "$server_pid" 2> /dev/null || true' EXIT

pages() {
  "$python" -I "$here/pages.py" "$@"
}

for _ in $(seq 1 120); do
  curl -fs -o /dev/null "$keycloak/realms/master" && break
  sleep 1
done
curl -fs -o /dev/null "$keycloak/realms/master" || fail "Keycloak did not start at $keycloak"

admin_token=$(curl -fs -d grant_type=password -d client_id=admin-cli --data-urlencode "username=$admin" \
  --data-urlencode "password=$KEYCLOAK_ADMIN_PASSWORD" "$keycloak/realms/master/protocol/openid-connect/token" |
  pages json-field access_token) || fail "Keycloak gave its admin no token"

admin_post() {
  local path=$1 body=$2
  curl -fs -o "$work/admin.out" -w '%{http_code}' -H "Authorization: Bearer $admin_token" \
    -H 'Content-Type: application/json' -d "$body" "$keycloak/admin/realms$path" > "$work/admin.status" ||
    fail "POST $path answered $(cat "$work/admin.status" 2> /dev/null): $(cat "$work/admin.out" 2> /dev/null)"
}

admin_post "" "{\"realm\":\"$realm\",\"enabled\":true}"
for user in erin frank; do
  case "$user" in
    erin) secret=$erin_password ;;
    *) secret=$frank_password ;;
  esac
  admin_post "/$realm/users" "{\"username\":\"$user\",\"enabled\":true,\"email\":\"$user@example.org\",\"emailVerified\":true,\"firstName\":\"$user\",\"lastName\":\"Check\",\"credentials\":[{\"type\":\"password\",\"value\":\"$secret\",\"temporary\":false}]}"
done
admin_post "/$realm/clients" "{\"clientId\":\"eggdb\",\"protocol\":\"saml\",\"enabled\":true,\"redirectUris\":[\"$acs\"],\"attributes\":{\"saml.assertion.signature\":\"true\",\"saml.server.signature\":\"false\",\"saml.client.signature\":\"false\",\"saml.encrypt\":\"false\",\"saml.authnstatement\":\"true\",\"saml.signature.algorithm\":\"RSA_SHA256\",\"saml_signature_canonicalization_method\":\"http://www.w3.org/2001/10/xml-exc-c14n#\",\"saml_name_id_format\":\"username\",\"saml_force_name_id_format\":\"true\",\"saml_assertion_consumer_url_post\":\"$acs\"}}"
admin_post "/$realm/clients" "{\"clientId\":\"eggdb-cli\",\"protocol\":\"openid-connect\",\"enabled\":true,\"publicClient\":true,\"directAccessGrantsEnabled\":true,\"standardFlowEnabled\":false,\"protocolMappers\":[{\"name\":\"eggdb audience\",\"protocol\":\"openid-connect\",\"protocolMapper\":\"oidc-audience-mapper\",\"config\":{\"included.custom.audience\":\"eggdb\",\"access.token.claim\":\"true\",\"id.token.claim\":\"false\"}}]}"

curl -fs "$realm_url/protocol/saml/descriptor" | pages idp-certificate > "$work/idp.pem" ||
  fail "the realm's SAML descriptor holds no certificate"
curl -fs "$realm_url/protocol/openid-connect/certs" > "$work/keys.json" || fail "the realm's key set could not be read"

printf '%s\n' "$password" > "$work/password.txt"
rm -f "$work/keycloak.db"
"$eggdb" create "$work/keycloak.db" > /dev/null || fail "eggdb create failed"
"$eggdb" sql "$work/keycloak.db" -c "CREATE ROLE erin LOGIN; CREATE ROLE frank LOGIN; CREATE ROLE mallory LOGIN" \
  > "$work/roles.out" 2>&1 || fail "CREATE ROLE: $(cat "$work/roles.out")"
cat > "$work/auth.rules" <<RULES
erin saml idp_entity=$realm_url idp_sso=$realm_url/protocol/saml idp_certificate=$work/idp.pem sp_entity=eggdb acs=$acs
frank jwt jwks=$work/keys.json issuer=$realm_url audience=eggdb user_claim=preferred_username
mallory saml idp_entity=$realm_url idp_sso=$realm_url/protocol/saml idp_certificate=$work/idp.pem sp_entity=eggdb acs=$acs
RULES
"$eggdb" serve "$work/keycloak.db" --listen 127.0.0.1:0 --rest-listen "127.0.0.1:$rest_port" \
  --password-file "$work/password.txt" --database keycloak --tls-self-signed --auth-rules "$work/auth.rules" \
  > "$work/serve.out" 2> "$work/serve.err" &
server_pid=$!
for _ in $(seq 1 100); do
  [ -s "$work/serve.out" ] && (exec 3<> "/dev/tcp/127.0.0.1/$rest_port") 2> /dev/null && break
  sleep 0.1
done
port=$(sed -n 's/.*"port":\([0-9]*\).*/\1/p' "$work/serve.out" | head -n 1)
[ -n "$port" ] || fail "eggdb serve printed no port: $(cat "$work/serve.out")"

login() {
  local user=$1 secret=$2
  PGPASSWORD=$secret "$psql" "host=127.0.0.1 port=$port dbname=keycloak user=$user sslmode=require" -X -A -t \
    -c 'SELECT current_user' 2> "$work/$user-psql.err"
}

location=$(curl -s -o /dev/null -w '%{redirect_url}' "http://127.0.0.1:$rest_port/auth/saml/login")
case "$location" in
  "$realm_url/protocol/saml"*) ;;
  *) fail "/auth/saml/login sent the browser to '$location'" ;;
esac
rm -f "$work/cookies.txt"
curl -fs -c "$work/cookies.txt" -b "$work/cookies.txt" "$location" > "$work/login-page.html" ||
  fail "Keycloak did not show its login page"
action=$(pages form-action < "$work/login-page.html") || fail "Keycloak's login page has no form"
curl -fs -c "$work/cookies.txt" -b "$work/cookies.txt" --data-urlencode username=erin \
  --data-urlencode "password=$erin_password" --data-urlencode credentialId= "$action" > "$work/post-login.html" ||
  fail "Keycloak refused erin's password"
pages input-value SAMLResponse < "$work/post-login.html" > "$work/response.b64" ||
  fail "Keycloak answered erin's sign-in without a SAML response: $(head -c 400 "$work/post-login.html")"

acs_post() {
  curl -s -o "$work/acs.html" -w '%{http_code}' --data-urlencode "SAMLResponse=$(cat "$1")" --data-urlencode RelayState=eggdb "$acs"
}

status=$(acs_post "$work/response.b64")
[ "$status" = 200 ] || fail "the ACS answered HTTP $status to Keycloak's response: $(head -c 400 "$work/acs.html")"
ticket=$(pages ticket < "$work/acs.html") || fail "the ACS page shows no ticket"
answer=$(login erin "$ticket") || fail "psql could not log erin in with the SAML ticket: $(cat "$work/erin-psql.err")"
[ "$answer" = erin ] || fail "the SAML ticket logged in as '$answer'"
if login erin "$ticket" > /dev/null; then
  fail "the SAML ticket logged erin in a second time"
fi

for forgery in saml-rename saml-prepend saml-wrap; do
  pages "$forgery" mallory < "$work/response.b64" > "$work/$forgery.b64" || fail "$forgery could not be made"
  status=$(acs_post "$work/$forgery.b64")
  if [ "$status" = 200 ] || pages ticket < "$work/acs.html" > /dev/null 2>&1; then
    fail "the ACS accepted a forged response ($forgery): $(head -c 400 "$work/acs.html")"
  fi
done

token=$(curl -fs -d grant_type=password -d client_id=eggdb-cli -d scope=openid -d username=frank \
  --data-urlencode "password=$frank_password" "$realm_url/protocol/openid-connect/token" | pages json-field access_token) ||
  fail "Keycloak gave frank no access token"
answer=$(login frank "$token") || fail "psql could not log frank in with Keycloak's token: $(cat "$work/frank-psql.err")"
[ "$answer" = frank ] || fail "Keycloak's token logged in as '$answer'"
forged=$(printf '%s' "$token" | pages jwt-claim preferred_username mallory)
if login frank "$forged" > /dev/null || login mallory "$forged" > /dev/null; then
  fail "a token whose user claim was changed logged in"
fi

echo "keycloak check passed: erin signed in through Keycloak's SAML and psql took her one-time ticket once; three forged responses were refused; frank logged in with Keycloak's access token and a changed token was refused"
