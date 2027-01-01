#!/usr/bin/env python3
"""Writes rt/zones.h: the rule that each time zone has today, for a machine without /usr/share/zoneinfo."""
import os
root, rules = '/usr/share/zoneinfo', {}
for folder, _, files in os.walk(root):
    for f in files:
        b, name = open(os.path.join(folder, f), 'rb').read(), os.path.relpath(os.path.join(folder, f), root)
        if b[:4] == b'TZif' and not name.startswith(('posix/', 'right/')) and name not in ('localtime', 'posixrules', 'Factory'):
            rules.setdefault(b.rstrip(b'\n').rsplit(b'\n', 1)[1].decode(), []).append(name)
with open(os.path.join(os.path.dirname(__file__), '../rt/zones.h'), 'w') as o:
    o.write('// By scripts/zones.py. A rule, and the zones that follow it today.\n')
    for rule, names in sorted(rules.items()):
        o.write('{"%s", "%s"},\n' % (rule, ' %s ' % ' '.join(sorted(names))))
