# Shared by run.sh and seed.sh; the host needs bash and docker only.
cd "$(dirname "${BASH_SOURCE[0]}")"
export COMPOSE_PROGRESS=quiet

dc() { docker compose "$@"; }
# psql on the database $1, the SQL on stdin or in -c; prints bare values
sql() { local db=$1; shift; dc exec -T -e PGOPTIONS="${SQL_OPTIONS:-} -c client_min_messages=warning -c search_path=irisqo,public" postgres psql -U postgres -d "$db" -v ON_ERROR_STOP=1 -qAtX -F ' ' "$@"; }

size() { case $1 in S) echo 20000 ;; M) echo 200000 ;; L) echo 2000000 ;; *) echo "size: S (20k), M (200k) or L (2000k), not '$1'" >&2; return 1 ;; esac; }

# starts Postgres and the target, builds irisqo unless IRISQO_IMAGE names an image
stand_up() {
  [ -n "${IRISQO_IMAGE:-}" ] || dc build -q irisqo
  dc up -d --wait postgres target
}

# a new database $1 with the irisqo schema and nothing in it
migrated_db() {
  sql postgres -c "DROP DATABASE IF EXISTS $1 WITH (FORCE)" -c "CREATE DATABASE $1"
  dc run --rm -T -e IRISQO_DB_URL="postgres://postgres:bench@postgres/$1" -e RUST_LOG=error irisqo migrations run
}

# fill <database> <jobs> <live 0|1>; the foreign keys are off for speed: the stand's own superuser may do that
fill() { SQL_OPTIONS='-c session_replication_role=replica' sql "$1" -v n="$2" -v live="$3" < seed.sql; }
