#!/bin/bash
# Ensure the `commands` collection and both Search indexes exist on the
# `command_rec` database. Retries until mongot is ready to manage indexes.
# Idempotent: skips indexes that already exist.
set -e

HOST="mongod:27017"
DB="command_rec"

echo "Waiting for replica-set PRIMARY..."
until mongosh "mongodb://${HOST}/" --quiet --eval "try { print(rs.status().myState) } catch (e) { print('x') }" | tail -1 | grep -q '^1$'; do
  sleep 2
done

echo "Ensuring '${DB}.commands' collection exists..."
mongosh "mongodb://${HOST}/${DB}" --quiet --eval "db.createCollection('commands')" >/dev/null 2>&1 || true

echo "Creating Search + Vector indexes (retrying until mongot is ready)..."
for i in $(seq 1 40); do
  if mongosh "mongodb://${HOST}/${DB}" --quiet --eval '
    const have = db.commands.getSearchIndexes().map(i => i.name);
    if (!have.includes("command_search")) {
      db.commands.createSearchIndex("command_search",
        { mappings: { dynamic: false, fields: { command: { type: "string" } } } });
      print("created command_search");
    } else { print("command_search exists"); }
    if (!have.includes("embedding_index")) {
      db.commands.createSearchIndex("embedding_index", "vectorSearch",
        { fields: [ { type: "vector", path: "embedding", numDimensions: 384, similarity: "cosine" } ] });
      print("created embedding_index");
    } else { print("embedding_index exists"); }
  ' 2>/dev/null; then
    echo "Search indexes ensured."
    mongosh "mongodb://${HOST}/${DB}" --quiet --eval '
      db.commands.getSearchIndexes().forEach(i => print(i.name + ": " + (i.status || i.queryable)))'
    exit 0
  fi
  echo "mongot not ready yet ($i/40)..."; sleep 3
done

echo "ERROR: could not create search indexes (mongot never became ready)." >&2
exit 1
