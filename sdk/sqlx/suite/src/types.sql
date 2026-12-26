SELECT typname::text AS name FROM pg_type WHERE oid::int8 = $1
