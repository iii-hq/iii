# One test server in the Postgres VM, for `sh -c`. The check sets these before it:
#   dir       the folder of the server
#   port      its port on 127.0.0.1
#   database  the database of the fixture, and hba_database: the same in double quotes
#   admin     the superuser, of the check alone
#   reader    the role that reads the rows of the tables for the check
# Exit 3: the server did not start.
export PATH="/usr/local/bin:$PATH"
mkdir -p "$dir" && cd "$dir" || exit 3
# The loopback of the VM is down at its boot.
ip link set lo up 2> /dev/null
chown -R postgres "$dir" || exit 3
as() { gosu postgres "$@"; }
as initdb -D data -U "$admin" -E UTF8 --locale=C --locale-provider=builtin \
  --builtin-locale=C.UTF-8 --no-sync -A reject > initdb.log 2>&1 || {
  tail -n 5 initdb.log >&2
  exit 3
}
# The worker comes from 127.0.0.1 and gives the password that the setup file gave its
# role. The check comes from 127.0.0.2, and psql here by the socket.
cat > data/pg_hba.conf <<HBA
local all $admin,postgres peer map=here
host all $admin,$reader 127.0.0.2/32 trust
host $hba_database all 127.0.0.1/32 md5
HBA
printf 'here postgres %s\n' "$admin" postgres > data/pg_ident.conf
# auto_explain and pg_stat_statements are loaded for the server and not for a session: a
# login can give a setting of a library that comes later, and it stays. The ledger counts
# each plan: so a statement with parameters has a new one each time. A parallel worker does not
# write what the functions in it run: there is none.
cat >> data/postgresql.conf <<CONF
listen_addresses = '127.0.0.1'
port = $port
unix_socket_directories = '$dir'
max_connections = 80
superuser_reserved_connections = 10
shared_buffers = 32MB
max_wal_size = 256MB
wal_level = minimal
max_wal_senders = 0
fsync = off
synchronous_commit = off
full_page_writes = off
autovacuum = off
jit = off
max_worker_processes = 0
max_logical_replication_workers = 0
client_connection_check_interval = 2s
logging_collector = on
log_destination = 'jsonlog'
log_directory = '$dir/log'
log_filename = 'server.log'
log_rotation_age = 0
log_rotation_size = 0
log_checkpoints = off
log_min_messages = log
log_min_error_statement = panic
log_parameter_max_length = 0
log_parameter_max_length_on_error = 0
log_error_verbosity = verbose
shared_preload_libraries = 'auto_explain,pg_stat_statements'
compute_query_id = on
plan_cache_mode = force_custom_plan
pg_stat_statements.track = all
pg_stat_statements.track_utility = on
pg_stat_statements.track_planning = on
pg_stat_statements.save = off
auto_explain.log_min_duration = 0
auto_explain.log_analyze = on
auto_explain.log_timing = off
auto_explain.log_verbose = on
auto_explain.log_format = json
auto_explain.log_nested_statements = on
auto_explain.log_parameter_max_length = 0
CONF
as pg_ctl -D data -l start.log -w -t 60 start > /dev/null 2>&1 || {
  # Its last words are in the first lines of its own log.
  { tail -n 5 start.log; grep -o '"message":"[^"]*"' log/server.json | tail -n 5; } >&2
  exit 3
}
export PGOPTIONS='-c auto_explain.log_min_duration=-1'
# "postgres" runs the setup file (see setup.sh): it owns the database and is no superuser, as
# on a hosted server. A dump of a usual server names it.
#
# The reader is no superuser: what it reads can have code of the worker. A policy does
# not hide a row from it, its scans do not count, and it has no plan in the log.
as psql -h "$dir" -p "$port" -U "$admin" -d postgres -X -q -v ON_ERROR_STOP=1 -v admin="$admin" \
  -v reader="$reader" -v database="$database" >&2 << 'SQL' || exit 3
CREATE EXTENSION pg_stat_statements;
ALTER ROLE :"admin" SET event_triggers = off;
CREATE ROLE postgres LOGIN CREATEROLE;
ALTER ROLE postgres SET createrole_self_grant = 'set, inherit';
ALTER ROLE postgres SET auto_explain.log_min_duration = -1;
CREATE ROLE :"reader" LOGIN BYPASSRLS IN ROLE pg_read_all_data;
ALTER ROLE :"reader" SET event_triggers = off;
ALTER ROLE :"reader" SET default_transaction_read_only = on;
ALTER ROLE :"reader" SET search_path = pg_catalog, pg_temp;
ALTER ROLE :"reader" SET row_security = off;
ALTER ROLE :"reader" SET restrict_nonsystem_relation_kind = 'view, foreign-table';
ALTER ROLE :"reader" SET track_counts = off;
ALTER ROLE :"reader" SET auto_explain.log_min_duration = -1;
ALTER ROLE :"reader" SET pg_stat_statements.track = 'none';
ALTER ROLE :"reader" SET lock_timeout = '3s';
ALTER ROLE :"reader" SET statement_timeout = '30s';
CREATE DATABASE :"database" OWNER postgres;
\connect :"database"
GRANT USAGE ON SCHEMA pg_toast TO :"reader" WITH GRANT OPTION;
SQL
