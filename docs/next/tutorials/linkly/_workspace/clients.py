#!/usr/bin/env python3
"""Write clients-compose.yaml: the project's compose file with only the registry
workers that worker-clients calls.

    clients.py <project>

run.sh starts it to call fx::generate before the project's own workers start,
because their code imports the calls of these workers.
"""

import pathlib
import re
import sys

CALLED = {"state", "database", "queue"}
CONTAINER = re.compile(r"^  ([\w-]+):\s*$")


def main() -> int:
    project = pathlib.Path(sys.argv[1])
    out = []
    keep = True
    inside = False
    for line in (project / "worker-compose.yaml").read_text().splitlines():
        container = CONTAINER.match(line) if inside else None
        if container:
            keep = container.group(1) in CALLED
        if keep:
            out.append(line)
        if line.startswith("containers:"):
            inside = True
    (project / "clients-compose.yaml").write_text("\n".join(out) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
