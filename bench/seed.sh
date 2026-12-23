#!/usr/bin/env bash
# Fills a database with jobs in every state, to look at the UI and the API with data:
#   seed.sh S|M|L     20 000, 200 000 or 2 000 000 jobs, then http://localhost:8103/ui
#   seed.sh down      removes the stand with its data
# The seeded jobs do not run (roles api,ui). SEED_ROLES=api,ui,worker,scheduler runs them against the stand's target.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
if [ "${1:-}" = down ]; then dc --profile seed --profile tools down -v; exit; fi
n=$(size "${1:-}")
stand_up
dc rm -sf ui
migrated_db seed
start=$SECONDS
fill seed "$n" 1
dc up -d ui
sql seed <<'SQL'
SELECT 'jobs', count(*) FROM jobs UNION ALL
SELECT 'scheduled', count(*) FROM scheduled UNION ALL
SELECT 'waiting', count(*) FROM waiting UNION ALL
SELECT 'enqueued', count(*) FROM enqueued UNION ALL
SELECT 'claimed', count(*) FROM claimed UNION ALL
(SELECT status, count(*) FROM processed GROUP BY status ORDER BY status) UNION ALL
SELECT 'batches', count(*) FROM batches UNION ALL
SELECT 'history', count(*) FROM history;
SELECT 'size', pg_size_pretty(pg_database_size(current_database()));
SQL
echo "filled in $((SECONDS - start)) s: http://localhost:${SEED_PORT:-8103}/ui"
