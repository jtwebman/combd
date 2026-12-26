#!/bin/sh
# A Postgres on port 25434 with a certificate from a CA made here, in tls/,
# and what combd.dev.toml needs for it. ./tls.sh stop removes it.
set -e
cd "$(dirname "$0")"
docker rm -f combd-ledger-tls >/dev/null 2>&1 || true
[ "$1" = stop ] && exit
mkdir -p tls && cd tls
openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 30 -subj "/CN=ledger's own CA" -addext "keyUsage=critical,keyCertSign" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj "/CN=localhost" 2>/dev/null
printf 'subjectAltName=DNS:localhost\n' > ext
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -extfile ext -out server.pem 2>/dev/null
password=$(openssl rand -hex 12)
docker run -d --name combd-ledger-tls -p 127.0.0.1:25434:5432 -e POSTGRES_PASSWORD="$password" \
    -v "$PWD/server.pem:/in/server.pem:ro" -v "$PWD/server.key:/in/server.key:ro" --entrypoint sh postgres:16-alpine \
    -c 'install -d -o postgres /tls && install -o postgres -m 600 /in/* /tls/ && exec docker-entrypoint.sh postgres -c ssl=on -c ssl_cert_file=/tls/server.pem -c ssl_key_file=/tls/server.key' >/dev/null
cat <<END
[secrets]
pg-url = "postgres://postgres:$password@localhost:25434/postgres?sslmode=require"
pg-ca = """
$(cat ca.pem)
"""
END
