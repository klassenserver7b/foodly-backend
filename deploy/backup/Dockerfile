# One-shot backup job: pg_dump (same major version as the postgres service) + restic.
FROM postgres:15-alpine
RUN apk add --no-cache restic ca-certificates
COPY backup.sh /usr/local/bin/foodly-backup
RUN chmod 0755 /usr/local/bin/foodly-backup
ENTRYPOINT ["foodly-backup"]
