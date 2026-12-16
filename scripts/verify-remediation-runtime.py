#!/usr/bin/env python3
"""Check a generated production app (start its image separately).

Usage: python3 scripts/verify-remediation-runtime.py http://127.0.0.1:PORT
Uses only read-only HTTP requests; does not mutate the application's database.
"""
import json
import sys
import urllib.error
import urllib.request

base = sys.argv[1].rstrip('/')
results = []
for path, expected in [('/health', 200), ('/register', 200),
                       ('/_introspect/mcp', 404), ('/__rush/dev/agent', 404),
                       ('/__rush/dev/reload', 404), ('/__rush/dev/meta', 404)]:
    try:
        response = urllib.request.urlopen(base + path, timeout=10)
    except urllib.error.HTTPError as error:
        response = error
    body = response.read().decode()
    assert response.status == expected, (path, response.status, body[:200])
    if path == '/register':
        cookie = response.headers.get('Set-Cookie', '')
        assert cookie.startswith('__Host-_rush_session='), 'production cookie name missing'
        assert all(value in cookie for value in ('Secure', 'HttpOnly', 'Path=/', 'SameSite=Lax'))
        assert '/__rush/dev/agent' not in body and '/__rush/dev/reload' not in body
        results.append('production cookie attributes and absent development scripts: PASS')
    results.append(f'{path}: {response.status}')
print(json.dumps(results, indent=2))
