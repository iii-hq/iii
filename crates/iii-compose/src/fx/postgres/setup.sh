# The setup file of a test server that `server.sh` started, for `sh -c`. The check sets `dir`,
# `port`, `database` and `admin` as there, and before it:
#   key       a new random word
# The text of the file is in "$dir/setup.sql".
# Exit 3: not done. Exit 4: an error of the setup file.
export PATH="/usr/local/bin:$PATH"
cd "$dir" || exit 3
chown postgres setup.sql || exit 3
as() { gosu postgres "$@"; }
# psql takes no command of its own from the file: one runs a program here, and one logs in as
# another role.
as psql -h "$dir" -p "$port" -U postgres -d "$database" -X -q -v ON_ERROR_STOP=1 \
  -c "\\restrict $key" -f setup.sql > /dev/null 2> setup.log < /dev/null || {
  # psql names the file and the line: "psql:setup.sql:12: ERROR:  ..."
  head -c 4000 setup.log >&2
  exit 4
}
# A function of the file that runs with the rights of its owner makes no role later, and the
# worker can log in as "postgres". The file has no way to the database of this session.
as psql -h "$dir" -p "$port" -U "$admin" -d postgres -X -q -v ON_ERROR_STOP=1 >&2 << 'SQL' || exit 3
ALTER ROLE postgres NOCREATEROLE;
ALTER ROLE postgres RESET createrole_self_grant;
ALTER ROLE postgres RESET auto_explain.log_min_duration;
SQL
