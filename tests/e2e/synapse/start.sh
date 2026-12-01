#!/bin/sh
# Entrypoint of the e2e Synapse: a fresh config, signing key and TLS
# certificate on every start, then run. Nothing is mounted from the host, so
# the container leaves no files behind.
#
# Runs in the host network, so that two of them can federate via localhost:
# clients on 127.0.0.1:$E2E_CLIENT_PORT, federation (TLS only, as Synapse
# insists) on 127.0.0.1:$E2E_FEDERATION_PORT.
set -eu

mkdir -p /data
/start.py generate
python3 /gen_cert.py /data/tls.crt /data/tls.key "${SYNAPSE_SERVER_NAME%:*}"
cat /overrides.yaml >>/data/homeserver.yaml
# Replaces the generated listener (YAML: the last key wins).
cat >>/data/homeserver.yaml <<EOT
tls_certificate_path: /data/tls.crt
tls_private_key_path: /data/tls.key
listeners:
  - port: ${E2E_CLIENT_PORT:-8008}
    type: http
    tls: false
    bind_addresses: ["127.0.0.1"]
    x_forwarded: true
    resources:
      - names: [client]
        compress: false
  - port: ${E2E_FEDERATION_PORT:-8448}
    type: http
    tls: true
    bind_addresses: ["127.0.0.1"]
    resources:
      - names: [federation]
        compress: false
EOT
exec /start.py
