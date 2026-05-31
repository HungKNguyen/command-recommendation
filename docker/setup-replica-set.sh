#!/bin/bash
# Initiate the single-node replica set (required for Search) and create the
# mongot user. Idempotent: safe to re-run.
set -e

HOST="mongod:27017"

echo "Waiting for mongod..."
until mongosh "mongodb://${HOST}/" --quiet --eval "db.adminCommand('ping')" >/dev/null 2>&1; do
  sleep 2
done

RS_STATUS=$(mongosh "mongodb://${HOST}/" --quiet --eval "
try { rs.status(); print('INITIALIZED'); }
catch (e) {
  if (e.code === 94 || e.message.includes('no replset config')) { print('NOT_INITIALIZED'); }
  else { print('ERROR: ' + e.message); }
}" | tail -1)

if [ "$RS_STATUS" = "NOT_INITIALIZED" ]; then
  echo "Initiating replica set rs0..."
  mongosh "mongodb://${HOST}/" --quiet --eval "
  rs.initiate({ _id: 'rs0', members: [ { _id: 0, host: 'mongod:27017' } ] });"
  for i in $(seq 1 30); do
    STATE=$(mongosh "mongodb://${HOST}/" --quiet --eval "try { print(rs.status().myState) } catch (e) { print('x') }" | tail -1)
    [ "$STATE" = "1" ] && { echo "Replica set PRIMARY"; break; }
    echo "waiting for PRIMARY ($i/30)"; sleep 2
  done
else
  echo "Replica set already initialized"
fi

echo "Ensuring mongotUser..."
mongosh "mongodb://${HOST}/" --quiet --eval "
const admin = db.getSiblingDB('admin');
try {
  admin.createUser({ user: 'mongotUser', pwd: 'mongotPassword',
    roles: [{ role: 'searchCoordinator', db: 'admin' }] });
  print('mongotUser created');
} catch (e) {
  if (e.code === 51003) { print('mongotUser already exists'); }
  else { print('Error: ' + e.message); }
}"

echo "Replica-set setup complete."
