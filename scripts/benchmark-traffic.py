"""Compare SQLite storage per added traffic counter. Python 3.14+ with compression.zstd.

Only synthetic resource IDs and hourly request counts enter these databases.
Run from the repository root with python3 scripts/benchmark-traffic.py.
"""
import argparse
from collections import Counter
from compression import zstd
from contextlib import closing
from pathlib import Path
import random
import sqlite3
import tempfile
from time import perf_counter
import uuid


def varint(value):
    result = bytearray()
    while value >= 128:
        result.append(128 | (value & 127))
        value >>= 7
    result.append(value)
    return bytes(result)


# A random byte selects a count for each resource each hour. These are synthetic
# distributions, not limits on counter values. All resources are hit every hour.
PROFILES = {
    "sweeps": lambda x: 1000 + (x < 8),  # 1 in 32 receives an extra request
    "mixed": lambda x: 1000 + x % 16,
    "variable": lambda x: 1024 + x,
    "one_byte": lambda x: 1 + x % 64,
}
# (hours per SQLite row, zstd level). Level None stores the packed bytes as-is.
LAYOUTS = {
    "raw_hour": (1, None),
    "raw_day": (24, None),
    "z3_hour": (1, 3),
    "z1_day": (24, 1),
    "z3_day": (24, 3),
    "z9_day": (24, 9),
    "z3_week": (168, 3),
}


def measure(db, count, hours, profile):
    db.execute("PRAGMA page_size=4096")
    db.execute("CREATE TABLE resource(id INTEGER PRIMARY KEY, uuid BLOB NOT NULL, action TEXT NOT NULL, UNIQUE(uuid,action))")
    ids = random.Random(42)
    db.executemany("INSERT INTO resource(uuid,action) VALUES (?, 'original')",
                   ((uuid.UUID(bytes=ids.randbytes(16), version=4).bytes,) for _ in range(count)))
    for name in LAYOUTS:
        db.execute(f"""CREATE TABLE {name} (
            period INTEGER PRIMARY KEY,
            resources INTEGER NOT NULL, compressed INTEGER NOT NULL, counts BLOB NOT NULL
        )""")
    encoded = [varint(profile(x)) for x in range(256)]
    seconds = Counter()
    epoch_hour = 490896  # 2026-01-01 00:00 UTC in hours since Unix epoch
    week = []
    for hour in range(hours):
        # The same random stream for each hour keeps the original resources'
        # counts unchanged when increasing the size of the catalog.
        # randbytes takes a prefix of full 32-bit PRNG words.
        values = random.Random(hour).randbytes(((count + 3) // 4) * 4)[:count]
        week.append(values)
        chunks = {}
        for name, (span, level) in LAYOUTS.items():
            if (hour + 1) % span and hour + 1 != hours:
                continue
            length = hour % span + 1
            if length not in chunks:
                # Store each resource's hours together, as in the Rust writer.
                block = bytearray(count * length)
                for slot, samples in enumerate(week[-length:]):
                    block[slot::length] = samples
                chunks[length] = b"".join(map(encoded.__getitem__, block))
            original = chunks[length]
            payload = original
            if level is not None:
                start = perf_counter()
                frame = zstd.compress(original, level=level)
                seconds[name] += perf_counter() - start
                if zstd.decompress(frame) != original:
                    raise ValueError("Zstandard round trip failed")
                if len(frame) < len(original):
                    payload = frame
            db.execute(f"INSERT INTO {name} VALUES (?,?,?,?)",
                       ((epoch_hour + hour + 1 - length) // span, count, payload is not original, payload))
        if (hour + 1) % 168 == 0:
            week.clear()
    db.commit()
    # Include B-tree pages, overflow and unused page space, plus the UUID map
    # and its unique index. Exclude transient journals and the shared schema.
    size = dict(db.execute("SELECT name, sum(pgsize) FROM dbstat GROUP BY name"))
    dictionary = size["resource"] + size["sqlite_autoindex_resource_1"]
    return {name: size[name] + dictionary for name in LAYOUTS}, seconds, dictionary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--resources", type=int, nargs=2, default=(1000, 10000))
    parser.add_argument("--days", type=int, default=365)
    args = parser.parse_args()
    small, large = args.resources
    if not 0 < small < large or args.days <= 0:
        parser.error("Use two increasing positive resource counts and a positive day count")
    print("SQLite", sqlite3.sqlite_version, "Zstd", zstd.zstd_version, args.days, "days", flush=True)
    for name, profile in PROFILES.items():
        results = []
        for count in (small, large):
            with tempfile.TemporaryDirectory() as tmp:
                with closing(sqlite3.connect(Path(tmp) / "traffic.db")) as db:
                    results.append(measure(db, count, args.days * 24, profile))
        (a, _, a_map), (b, seconds, b_map) = results
        print(f"{name}: added UUID map bytes/resource {(b_map - a_map) / (large - small):.1f}")
        print(f"layout        {small:>12} B  {large:>12} B     added B/resource    Compression ms (large)")
        for layout in LAYOUTS:
            print(f"{layout:12} {a[layout]:12} B  {b[layout]:12} B"
                  f"   {(b[layout] - a[layout]) / (large-small):18.2f}   {seconds[layout]*1000:12.2f}")
        print(flush=True)


if __name__ == "__main__":
    main()
