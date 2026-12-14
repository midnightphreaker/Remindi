import datetime as dt
import http.client
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time

binary = Path(sys.argv[1]).resolve(strict=True)
base = '127.0.0.1'
port = 8000
with socket.socket() as check:
    if check.connect_ex((base, port)) == 0:
        raise SystemExit('fixture port already in use; refusing to signal or probe it')


def launch(path):
    return subprocess.Popen([binary], env={
        'PATH': os.environ['PATH'], 'REMINDI_DB_PATH': str(path / 'remindi.db'),
        'REMINDI_BACKUP_DIR': str(path / 'backups'), 'REMINDI_WEBUI_ENABLE': 'false',
        'REMINDI_OWNER_ID': 'lifecycle-fixture', 'REMINDI_MCP_TOKEN': 'fixture-only-not-a-secret',
    })


def ready(process, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(f'process exited before readiness: {process.returncode}')
        conn = http.client.HTTPConnection(base, port, timeout=1)
        try:
            conn.request('GET', '/health/ready')
            reply = conn.getresponse()
            if reply.status == 200:
                return
        except OSError:
            pass
        finally:
            conn.close()
        time.sleep(0.05)
    raise AssertionError('readiness timed out')


def open_mcp():
    headers = {'Authorization': 'Bearer fixture-only-not-a-secret',
               'Accept': 'application/json, text/event-stream', 'Content-Type': 'application/json'}
    conn = http.client.HTTPConnection(base, port, timeout=3)
    conn.request('POST', '/mcp', json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'initialize',
        'params': {'protocolVersion': '2025-06-18', 'capabilities': {},
                   'clientInfo': {'name': 'shutdown-probe', 'version': '1'}}}), headers)
    reply = conn.getresponse()
    assert reply.status == 200, (reply.status, reply.read())
    headers['Mcp-Session-Id'] = reply.getheader('Mcp-Session-Id')
    assert headers['Mcp-Session-Id']
    reply.read()
    conn.request('POST', '/mcp', json.dumps({'jsonrpc': '2.0', 'method': 'notifications/initialized'}), headers)
    with conn.getresponse() as initialized:
        assert initialized.status == 202
        initialized.read()
    conn.request('GET', '/mcp', headers=headers)
    reply = conn.getresponse()
    assert reply.status == 200 and 'text/event-stream' in reply.getheader('Content-Type'), reply.status
    return conn, reply


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=5)


def graceful(path):
    process = launch(path)
    try:
        ready(process)
        conn, reply = open_mcp()
        try:
            start = time.monotonic()
            process.terminate()
            assert process.wait(timeout=5) == 0
            with sqlite3.connect(path / 'remindi.db') as db:
                assert db.execute('SELECT count(*) FROM scheduler_leases').fetchone() == (0,)
            print(f'PASS shutdown with open MCP SSE in {time.monotonic()-start:.2f}s, no lease left', flush=True)
        finally:
            reply.close()
            conn.close()
    finally:
        stop(process)


def stale_lease(path):
    process = launch(path)
    try:
        ready(process)
    finally:
        stop(process)
    with sqlite3.connect(path / 'remindi.db') as db:
        assert db.execute('SELECT count(*) FROM scheduler_leases').fetchone() == (1,)
        expiry = dt.datetime.now(dt.timezone.utc) + dt.timedelta(seconds=4)
        db.execute('UPDATE scheduler_leases SET expires_at = ?', (expiry.isoformat(timespec='milliseconds').replace('+00:00','Z'),))
        previous = db.execute('SELECT holder_id FROM scheduler_leases').fetchone()
    process = launch(path)
    try:
        ready(process)
        with sqlite3.connect(path / 'remindi.db') as db:
            assert dt.datetime.now(dt.timezone.utc) >= expiry, 'served before the existing lease expired'
            assert db.execute('SELECT holder_id FROM scheduler_leases').fetchone() != previous
        print('PASS process stayed up and took over after lease expiry', flush=True)
        process.terminate()
        assert process.wait(timeout=5) == 0
    finally:
        stop(process)


failures = []
for probe in (graceful, stale_lease):
    if len(sys.argv) > 2 and probe.__name__ != sys.argv[2]:
        continue
    with tempfile.TemporaryDirectory(prefix='remindi-lifecycle-') as data:
        try:
            probe(Path(data))
        except (AssertionError, subprocess.TimeoutExpired) as error:
            failures.append(probe.__name__)
            print(f'FAIL {probe.__name__}: {error!r}', flush=True)
raise SystemExit(bool(failures))
