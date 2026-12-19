#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate a first listing from the exact managed package checked by make."""

import hashlib
import json
import os
from pathlib import Path
import re
import sys
import tarfile
import tomllib

maintainer = os.environ.get("GITLAB_USERNAME", "")
if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,254}", maintainer):
    sys.exit("Set GITLAB_USERNAME to your own GitLab username (without @).")

bundle = Path(sys.argv[1])
with tarfile.open(bundle, "r:gz") as archive:
    manifest = tomllib.load(archive.extractfile("unraid-sensors/manifest.toml"))
version = manifest["version"]
target = "x86_64-musl"
if bundle.name != f"unraid-sensors-{version}-{target}.tar.gz":
    sys.exit("Bundle name does not match the manifest version and target.")

source = tomllib.loads(Path("Cargo.toml").read_text())["package"]["repository"]
url = f"{source}/releases/download/v{version}/{bundle.name}"
digest = hashlib.sha256(bundle.read_bytes()).hexdigest()
entry = f"""id = "unraid-sensors"
name = "Unraid Sensors"
description = {json.dumps(manifest["description"])}
author = "Conrad Juhl Andersen"
homepage = "{source}"
source = "{source}"
maintainers = ["{maintainer}"]

[[versions]]
version = "{version}"
min_daemon_version = "5.3.0"

[[versions.artifacts]]
target = "{target}"
url = "{url}"
sha256 = "{digest}"
"""
output = bundle.parent / "plugins" / "unraid-sensors.toml"
output.parent.mkdir(exist_ok=True)
output.write_text(entry, encoding="utf-8")
print(f"Wrote {output}")
