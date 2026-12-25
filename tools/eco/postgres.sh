#!/usr/bin/env bash
# Starts a PostgreSQL in the container for the projects that test against one: only on the loopback
# interface and on a socket in /tmp. The server is the one of the image that README.md names.
# usage: postgres.sh, sourced by in_container.sh
export PGDATA=/work/pgdata PGUSER=postgres PGHOST=127.0.0.1
pg=/downloads/tools/pg
(
    export LD_LIBRARY_PATH=$pg/libs
    if [ ! -d "$PGDATA" ]; then
        "$pg/lib/postgresql/17/bin/initdb" -U postgres --auth-local=trust --auth-host=trust || exit 1
        # The roles of Postgrex's tests that log in with a password.
        {
            echo "host all postgrex_md5_pw 127.0.0.1/32 md5"
            echo "host all postgrex_cleartext_pw 127.0.0.1/32 password"
            echo "host all postgrex_scram_pw 127.0.0.1/32 scram-sha-256"
            cat "$PGDATA/pg_hba.conf"
        } > "$PGDATA/pg_hba.new" && mv "$PGDATA/pg_hba.new" "$PGDATA/pg_hba.conf"
    fi
    "$pg/lib/postgresql/17/bin/pg_ctl" -w -l /out/postgres.log start -o "-c listen_addresses=127.0.0.1 \
        -c unix_socket_directories=/tmp -c wal_level=logical -c fsync=off -c max_connections=300"
) > /out/pg_ctl.log 2>&1
