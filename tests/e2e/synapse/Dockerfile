# The homeserver the e2e suite runs against. Pinned so a Synapse release
# never breaks CI unnoticed; Dependabot proposes updates.
FROM docker.io/matrixdotorg/synapse:v1.166.0

COPY overrides.yaml /overrides.yaml
COPY gen_cert.py start.sh /

ENV SYNAPSE_SERVER_NAME=localhost \
    SYNAPSE_REPORT_STATS=no

ENTRYPOINT ["/start.sh"]
