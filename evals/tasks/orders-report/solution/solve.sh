#!/bin/sh
set -eu
python3 -I - <<'PY'
import csv
import json
from collections import Counter
from pathlib import Path

totals = Counter()
with open("orders.csv", newline="", encoding="utf-8") as stream:
    for order in csv.DictReader(stream):
        if order["status"] == "shipped":
            totals[order["destination"]] += int(order["units"])
Path("shipped.json").write_text(json.dumps(totals), encoding="utf-8")
PY
